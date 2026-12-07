#!/usr/bin/env node
import assert from "node:assert/strict"
import { execFileSync } from "node:child_process"
import fs from "node:fs/promises"
import fsSync from "node:fs"
import { createRequire } from "node:module"
import os from "node:os"
import path from "node:path"
import { performance } from "node:perf_hooks"
import { fileURLToPath } from "node:url"

import { collectLocBudget } from "./loc-budget.mjs"

const require = createRequire(import.meta.url)
const { DatabaseSync } = require("node:sqlite")

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..")
const { RepositorySession } = require(path.join(repoRoot, "packages", "graft-sdk"))

function round(ms) {
  return Math.round(ms * 100) / 100
}

function median(values) {
  assert(values.length > 0, "median requires at least one value")
  const sorted = [...values].sort((a, b) => a - b)
  const mid = Math.floor(sorted.length / 2)
  return sorted.length % 2 === 0
    ? round((sorted[mid - 1] + sorted[mid]) / 2)
    : round(sorted[mid])
}

async function timed(fn) {
  const start = performance.now()
  const value = await fn()
  return { ms: round(performance.now() - start), value }
}

async function sampleP50(count, fn) {
  const samples = []
  let lastValue
  for (let i = 0; i < count; i += 1) {
    const r = await timed(fn)
    samples.push(r.ms)
    lastValue = r.value
  }
  return { p50_ms: median(samples), samples, value: lastValue }
}

function commitId(commitResult) {
  const id =
    commitResult?.commit?.id ??
    commitResult?.head ??
    commitResult?.current_head ??
    commitResult?.commit_id ??
    commitResult?.id ??
    commitResult?.commit
  assert(typeof id === "string" && id.length > 0, `missing commit id in ${JSON.stringify(commitResult)}`)
  return id
}

function filePathFor(index) {
  const dir = Math.floor(index / 1_000).toString().padStart(4, "0")
  return path.join("files", dir, `item-${index.toString().padStart(6, "0")}.txt`)
}

async function createFiles(root, count, bytes) {
  const dirs = new Set()
  for (let i = 0; i < count; i += 1) {
    dirs.add(path.dirname(path.join(root, filePathFor(i))))
  }
  await Promise.all([...dirs].map((d) => fs.mkdir(d, { recursive: true })))
  let pending = []
  for (let i = 0; i < count; i += 1) {
    const p = path.join(root, filePathFor(i))
    pending.push(fs.writeFile(p, `${i}:`.padEnd(bytes, "x")))
    if (pending.length === 512) {
      await Promise.all(pending)
      pending = []
    }
  }
  await Promise.all(pending)
}

async function mutateFiles(root, paths, tag) {
  for (let i = 0; i < paths.length; i += 256) {
    await Promise.all(
      paths.slice(i, i + 256).map((rel, off) =>
        fs.appendFile(path.join(root, rel), `\n${tag}:${i + off}`)
      )
    )
  }
}

async function runPillarA(profile) {
  const fileCount = profile === "full" ? 50_000 : 10_000
  const fileBytes = 256
  const roundsSpec = profile === "full" ? [1, 100, 1_000] : [1, 100, 500]
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "graft-perf-pillar-a-"))
  try {
    process.stderr.write(`[Pillar A] Creating ${fileCount.toLocaleString()} files...\n`)
    await createFiles(root, fileCount, fileBytes)
    const session = await RepositorySession.open(root)
    try {
      const init = await timed(() => session.init())
      const stageInitial = await timed(() => session.addAll())
      const commitInitial = await timed(() => session.commit("initial files"))
      const cleanHot = await sampleP50(5, () => session.statusIncremental())
      assert.equal(cleanHot.value.status.dirty, false)

      const rounds = {}
      for (const n of roundsSpec) {
        const paths = Array.from({ length: n }, (_, i) => filePathFor(i))
        await mutateFiles(root, paths, `round-${n}`)
        const statusDirty = await timed(() => session.statusIncremental())
        assert.equal(statusDirty.value.status.dirty, true)
        const diffPaths = await timed(() =>
          session.diffPaths({ paths: paths.slice(0, 100), limit: 100 })
        )
        const stagePaths = await timed(() => session.stagePaths({ paths }))
        const commit = await timed(() => session.commit(`mutate ${n} files`))
        rounds[`changed_${n}`] = {
          status_dirty_ms: statusDirty.ms,
          diff_paths_ms: diffPaths.ms,
          stage_paths_ms: stagePaths.ms,
          commit_ms: commit.ms,
        }
      }

      // Restore 100 dirty paths
      const restoreTarget = Array.from({ length: 100 }, (_, i) => filePathFor(i))
      await mutateFiles(root, restoreTarget, "restore-test")
      const restorePaths100 = await timed(() =>
        session.restorePaths({ paths: restoreTarget })
      )

      const history50 = await sampleP50(5, () => session.historySummaries({ limit: 50 }))
      await session.close()

      const reopened = await RepositorySession.open(root)
      try {
        const reopenStatus = await timed(() => reopened.statusIncremental())
        assert.equal(reopenStatus.value.status.dirty, false)
        return {
          file_count: fileCount,
          init_ms: init.ms,
          stage_initial_ms: stageInitial.ms,
          commit_initial_ms: commitInitial.ms,
          clean_status_hot_p50_ms: cleanHot.p50_ms,
          reopen_status_ms: reopenStatus.ms,
          history_summaries_50_p50_ms: history50.p50_ms,
          restore_paths_100_ms: restorePaths100.ms,
          rounds,
        }
      } finally {
        await reopened.close().catch(() => undefined)
      }
    } finally {
      await session.close().catch(() => undefined)
    }
  } finally {
    await fs.rm(root, { recursive: true, force: true })
  }
}

function createSqliteDb(dbPath, rows, payloadBytes, mode) {
  const db = new DatabaseSync(dbPath)
  try {
    db.exec(
      `PRAGMA journal_mode=${mode === "wal" ? "WAL" : "DELETE"}; ` +
        "PRAGMA synchronous=OFF; " +
        "PRAGMA wal_autocheckpoint=0; " +
        "CREATE TABLE records (id INTEGER PRIMARY KEY, value TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 0)"
    )
    const insert = db.prepare("INSERT INTO records (id, value) VALUES (?, ?)")
    const prefix = "x".repeat(Math.max(1, payloadBytes - 16))
    db.exec("BEGIN")
    for (let i = 1; i <= rows; i += 1) {
      insert.run(i, `${prefix}${i.toString(16).padStart(16, "0")}`)
    }
    db.exec("COMMIT")
    if (mode === "wal") {
      db.exec("PRAGMA wal_checkpoint(TRUNCATE)")
    }
  } finally {
    db.close()
  }
}

function updateSqliteRows(db, totalRows, count, round) {
  const update = db.prepare(
    "UPDATE records SET revision = ?, value = value || ? WHERE id = ?"
  )
  const stride = Math.max(1, Math.floor(totalRows / count))
  db.exec("BEGIN")
  for (let i = 0; i < count; i += 1) {
    update.run(round + 1, `:${round}`, Math.min(totalRows, i * stride + 1))
  }
  db.exec("COMMIT")
}

async function runPillarBMode(profile, mode) {
  const rows = profile === "full" ? 1_000_000 : 100_000
  const payloadBytes = profile === "full" ? 384 : 256
  const roundsSpec = [1, 100]
  const root = await fs.mkdtemp(path.join(os.tmpdir(), `graft-perf-pillar-b-${mode}-`))
  let liveDb = null
  try {
    const dbPath = path.join(root, "space.eidos")
    process.stderr.write(
      `[Pillar B / ${mode}] Creating ${rows.toLocaleString()}-row SQLite DB...\n`
    )
    createSqliteDb(dbPath, rows, payloadBytes, mode)
    const databaseBytes = (await fs.stat(dbPath)).size

    const session = await RepositorySession.open(root)
    try {
      await session.init()
      const stageInitial = await timed(() => session.addAll())
      const commitInitial = await timed(() => session.commit(`initial ${mode}`))
      let priorCommit = commitId(commitInitial.value)

      const cleanHot = await sampleP50(5, () => session.statusIncremental())
      assert.equal(cleanHot.value.status.dirty, false)

      if (mode === "wal") {
        // Keep connection open with wal_autocheckpoint=0 so updates remain uncheckpointed in -wal
        liveDb = new DatabaseSync(dbPath)
        liveDb.exec("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
      }

      const rounds = {}
      for (let idx = 0; idx < roundsSpec.length; idx += 1) {
        const changed = roundsSpec[idx]
        if (mode === "wal") {
          updateSqliteRows(liveDb, rows, changed, idx)
        } else {
          const db = new DatabaseSync(dbPath)
          try {
            updateSqliteRows(db, rows, changed, idx)
          } finally {
            db.close()
          }
        }

        let walBytes = 0
        if (mode === "wal") {
          const walStat = await fs.stat(`${dbPath}-wal`)
          walBytes = walStat.size
          assert(walBytes > 0, "expected non-empty -wal file during active WAL benchmark")
        }

        const statusDirty = await timed(() => session.statusIncremental())
        assert.equal(statusDirty.value.status.dirty, true)

        const workingSummary = await timed(() =>
          session.diffSqlitePaths({ paths: ["space.eidos"], mode: "summary" })
        )
        const workingRows = await timed(() =>
          session.diffSqlitePaths({
            paths: ["space.eidos"],
            mode: "rows",
            table: "records",
            rowLimit: 100,
          })
        )
        const stage = await timed(() => session.stagePaths({ paths: ["space.eidos"] }))
        const commit = await timed(() => session.commit(`update ${changed} rows`))
        const nextCommit = commitId(commit.value)
        const historicalSummary = await timed(() =>
          session.diffSqlitePaths({
            paths: ["space.eidos"],
            from: priorCommit,
            to: nextCommit,
            mode: "summary",
          })
        )

        rounds[`changed_${changed}`] = {
          wal_bytes: walBytes,
          status_dirty_ms: statusDirty.ms,
          working_summary_ms: workingSummary.ms,
          working_rows_100_ms: workingRows.ms,
          stage_ms: stage.ms,
          commit_ms: commit.ms,
          historical_summary_ms: historicalSummary.ms,
        }
        priorCommit = nextCommit
      }

      return {
        rows,
        database_bytes: databaseBytes,
        stage_initial_ms: stageInitial.ms,
        commit_initial_ms: commitInitial.ms,
        clean_status_hot_p50_ms: cleanHot.p50_ms,
        rounds,
      }
    } finally {
      await session.close().catch(() => undefined)
    }
  } finally {
    if (liveDb) {
      try {
        liveDb.close()
      } catch {
        // ignore cleanup error
      }
    }
    await fs.rm(root, { recursive: true, force: true })
  }
}

async function runPillarC(profile) {
  // 1. CLI end-to-end via graft-bench
  const benchBin = path.join(repoRoot, "target", "release", "graft-bench")
  const graftBin = path.join(repoRoot, "target", "release", "graft")
  assert(fsSync.existsSync(benchBin), `missing ${benchBin}; build graft-bench first`)
  assert(fsSync.existsSync(graftBin), `missing ${graftBin}; build graft-cli first`)

  const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "graft-perf-pillar-c-"))
  try {
    const benchOut = path.join(tmpDir, "graft-bench.json")
    const benchProfile = profile === "full" ? "ci" : "smoke"
    process.stderr.write(`[Pillar C] Running graft-bench (${benchProfile}, 3 samples)...\n`)
    execFileSync(
      benchBin,
      [
        "run",
        "--graft-bin",
        graftBin,
        "--profile",
        benchProfile,
        "--samples",
        "3",
        "--warmups",
        "1",
        "--output",
        benchOut,
      ],
      { cwd: repoRoot, stdio: ["ignore", "pipe", "inherit"] }
    )
    const benchReport = JSON.parse(await fs.readFile(benchOut, "utf8"))
    const cliMetrics = {}
    for (const m of benchReport.metrics ?? []) {
      if (m.group === "speed" && m.unit === "milliseconds") {
        cliMetrics[`${m.name}_ms`] = round(m.median)
      }
    }

    // 2. Resident SDK micro-latency (100 files + 1k-row SQLite DB, 20 iterations p50)
    process.stderr.write("[Pillar C] Running resident SDK micro-latency loop (20x)...\n")
    const microRoot = path.join(tmpDir, "micro-repo")
    await fs.mkdir(microRoot, { recursive: true })
    await createFiles(microRoot, 100, 256)
    createSqliteDb(path.join(microRoot, "app.db"), 1_000, 64, "delete")

    const session = await RepositorySession.open(microRoot)
    try {
      await session.init()
      await session.addAll()
      const c = await session.commit("micro initial")
      const head = commitId(c)
      const sampleFile = filePathFor(0)
      const checkPaths = Array.from({ length: 50 }, (_, i) => filePathFor(i))

      const status = await sampleP50(20, () => session.status())
      const statusInc = await sampleP50(20, () => session.statusIncremental())
      const repoMeta = await sampleP50(20, () => session.repositoryMetadata())
      const hist = await sampleP50(20, () => session.historySummaries({ limit: 50 }))
      const readContent = await sampleP50(20, () =>
        session.readPathContent({ revision: head, path: sampleFile, maxBytes: 4096 })
      )
      const ignored50 = await sampleP50(20, () =>
        session.isIgnoredPaths({ paths: checkPaths })
      )
      const inventory = await sampleP50(20, () => session.inventory({ limit: 100 }))

      return {
        cli_graft_bench: {
          profile: benchProfile,
          ...cliMetrics,
        },
        sdk_micro_p50: {
          status_p50_ms: status.p50_ms,
          status_incremental_p50_ms: statusInc.p50_ms,
          repository_metadata_p50_ms: repoMeta.p50_ms,
          history_summaries_p50_ms: hist.p50_ms,
          read_path_content_p50_ms: readContent.p50_ms,
          is_ignored_paths_50_p50_ms: ignored50.p50_ms,
          inventory_p50_ms: inventory.p50_ms,
        },
      }
    } finally {
      await session.close().catch(() => undefined)
    }
  } finally {
    await fs.rm(tmpDir, { recursive: true, force: true })
  }
}

function flattenMsMetrics(obj, prefix = "", out = {}) {
  if (!obj || typeof obj !== "object") return out
  for (const [k, v] of Object.entries(obj)) {
    const key = prefix ? `${prefix}.${k}` : k
    if (typeof v === "number" && k.endsWith("_ms")) {
      out[key] = v
    } else if (v && typeof v === "object" && !Array.isArray(v)) {
      flattenMsMetrics(v, key, out)
    }
  }
  return out
}

function printCompare(baselinePath, candidatePath) {
  const base = JSON.parse(fsSync.readFileSync(path.resolve(repoRoot, baselinePath), "utf8"))
  const cand = JSON.parse(fsSync.readFileSync(path.resolve(repoRoot, candidatePath), "utf8"))

  console.log("| Metric | Baseline | Candidate | Delta | Speedup |")
  console.log("| --- | ---: | ---: | ---: | ---: |")

  if (base.loc?.total_prod != null && cand.loc?.total_prod != null) {
    const b = base.loc.total_prod
    const c = cand.loc.total_prod
    const d = c - b
    const pct = b > 0 ? ((d / b) * 100).toFixed(1) : "0.0"
    console.log(
      `| loc.total_prod | ${b} | ${c} | ${d > 0 ? `+${d}` : d} (${pct}%) | - |`
    )
  }

  const baseMetrics = flattenMsMetrics(base)
  const candMetrics = flattenMsMetrics(cand)
  const keys = [...new Set([...Object.keys(baseMetrics), ...Object.keys(candMetrics)])]
  for (const k of keys) {
    const b = baseMetrics[k]
    const c = candMetrics[k]
    if (b == null || c == null) continue
    const d = round(c - b)
    const speedup = c > 0 ? `${(b / c).toFixed(2)}x` : "inf"
    console.log(
      `| ${k} | ${b.toFixed(2)} ms | ${c.toFixed(2)} ms | ${d > 0 ? `+${d.toFixed(2)}` : d.toFixed(2)} ms | ${speedup} |`
    )
  }
}

function printSummary(report) {
  console.log(`\n=== Graft Unified Perf Suite (${report.profile}) ===`)
  console.log(
    `Revision: ${report.loc.git_revision} | Prod LOC: ${report.loc.total_prod} / <= ${report.loc.target_prod}`
  )
  const flat = flattenMsMetrics({
    pillar_a: report.pillar_a,
    pillar_b: report.pillar_b,
    pillar_c: report.pillar_c,
  })
  for (const [k, v] of Object.entries(flat)) {
    console.log(`  ${k.padEnd(54)} ${v.toFixed(2).padStart(10)} ms`)
  }
}

async function main() {
  const args = process.argv.slice(2)
  let profile = "default"
  let outPath = "target/benchmark/perf-current.json"
  let comparePair = null

  for (let i = 0; i < args.length; i += 1) {
    if (args[i] === "--profile") {
      profile = args[++i]
      if (profile !== "default" && profile !== "full") {
        throw new Error(`Invalid --profile: ${profile} (expected default|full)`)
      }
    } else if (args[i] === "--out") {
      outPath = args[++i]
    } else if (args[i] === "--compare") {
      comparePair = [args[++i], args[++i]]
    } else {
      throw new Error(`Unknown argument: ${args[i]}`)
    }
  }

  if (comparePair) {
    printCompare(comparePair[0], comparePair[1])
    return
  }

  const started = performance.now()
  const loc = collectLocBudget(repoRoot)
  const pillarA = await runPillarA(profile)
  const pillarBWal = await runPillarBMode(profile, "wal")
  const pillarBDelete = await runPillarBMode(profile, "delete")
  const pillarC = await runPillarC(profile)

  const report = {
    schema: "graft-perf-suite-v1",
    generated_at: new Date().toISOString(),
    profile,
    total_wall_ms: round(performance.now() - started),
    environment: {
      platform: process.platform,
      arch: process.arch,
      node: process.version,
      cpu: os.cpus()[0]?.model ?? "unknown",
      cpu_count: os.cpus().length,
      memory_bytes: os.totalmem(),
    },
    loc,
    pillar_a: pillarA,
    pillar_b: {
      wal: pillarBWal,
      delete: pillarBDelete,
    },
    pillar_c: pillarC,
  }

  const resolvedOut = path.resolve(repoRoot, outPath)
  await fs.mkdir(path.dirname(resolvedOut), { recursive: true })
  await fs.writeFile(resolvedOut, `${JSON.stringify(report, null, 2)}\n`)
  printSummary(report)
  console.log(`\nWrote ${resolvedOut}`)
}

await main()
