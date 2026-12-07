#!/usr/bin/env node
import { execFileSync } from "node:child_process"
import fs from "node:fs"
import path from "node:path"
import { fileURLToPath, pathToFileURL } from "node:url"

const CORE_CRATES = [
  "graft",
  "graft-sqlite",
  "graft-sdk",
  "graft-sdk-node",
  "graft-cli",
]

const TARGET_PROD_LOC = 41_800

function walkRustFiles(dir, out = []) {
  if (!fs.existsSync(dir)) return out
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      walkRustFiles(full, out)
    } else if (entry.isFile() && entry.name.endsWith(".rs")) {
      out.push(full)
    }
  }
  return out
}

function splitLines(content) {
  if (content.length === 0) return []
  return content.replace(/\r?\n$/, "").split(/\r?\n/)
}

function classifyLines(crateRelPosix, content) {
  const lines = splitLines(content)
  const total = lines.length
  const parts = crateRelPosix.split("/")
  const base = parts[parts.length - 1]
  if (
    parts[0] === "tests" ||
    parts[0] === "benches" ||
    parts[0] === "examples" ||
    base === "tests.rs" ||
    base.endsWith("_tests.rs")
  ) {
    return { prod: 0, test: total }
  }
  for (let i = 0; i < total; i += 1) {
    if (lines[i].trim().startsWith("#[cfg(test)]")) {
      return { prod: i, test: total - i }
    }
  }
  return { prod: total, test: 0 }
}

function classifyCluster(repoRelPosix) {
  if (
    repoRelPosix === "crates/graft-sqlite/src/pragma.rs" ||
    repoRelPosix.startsWith("crates/graft-sqlite/src/pragma/")
  ) {
    return "pragma_layer"
  }
  if (
    repoRelPosix.startsWith("crates/graft-sdk/") ||
    repoRelPosix.startsWith("crates/graft-sdk-node/") ||
    repoRelPosix === "crates/graft-sqlite/src/repo_service.rs"
  ) {
    return "sdk_napi_service"
  }
  if (repoRelPosix.startsWith("crates/graft-sqlite/")) {
    return "sqlite_engine"
  }
  if (repoRelPosix.startsWith("crates/graft-cli/")) {
    return "cli_frontend"
  }
  if (repoRelPosix.startsWith("crates/graft/src/")) {
    const sub = repoRelPosix.slice("crates/graft/src/".length)
    if (
      sub.startsWith("e2ee/") ||
      sub === "remote.rs" ||
      sub.startsWith("remote/") ||
      sub === "remote_wasm.rs" ||
      sub === "repo/remote_objects.rs" ||
      sub === "repo/sync.rs" ||
      sub === "repo/migration.rs" ||
      (sub.startsWith("repo/e2ee_") && sub.endsWith(".rs"))
    ) {
      return "e2ee_remote_sync"
    }
  }
  if (repoRelPosix.startsWith("crates/graft/")) {
    return "core_graft"
  }
  throw new Error(`Unclassified file: ${repoRelPosix}`)
}

function gitRevision(repoRoot) {
  try {
    return execFileSync("git", ["rev-parse", "--short", "HEAD"], {
      cwd: repoRoot,
      encoding: "utf8",
    }).trim()
  } catch {
    return "unknown"
  }
}

export function collectLocBudget(repoRoot) {
  const crates = {}
  const clusters = {
    pragma_layer: 0,
    sqlite_engine: 0,
    sdk_napi_service: 0,
    cli_frontend: 0,
    e2ee_remote_sync: 0,
    core_graft: 0,
  }
  let totalProd = 0
  let totalTest = 0

  for (const crate of CORE_CRATES) {
    const crateDir = path.join(repoRoot, "crates", crate)
    let crateProd = 0
    let crateTest = 0
    for (const file of walkRustFiles(crateDir)) {
      const crateRel = path.relative(crateDir, file).split(path.sep).join("/")
      const repoRel = path.relative(repoRoot, file).split(path.sep).join("/")
      const content = fs.readFileSync(file, "utf8")
      const { prod, test } = classifyLines(crateRel, content)
      crateProd += prod
      crateTest += test
      if (prod > 0) {
        const cluster = classifyCluster(repoRel)
        clusters[cluster] += prod
      }
    }
    crates[crate] = { prod: crateProd, test: crateTest, total: crateProd + crateTest }
    totalProd += crateProd
    totalTest += crateTest
  }

  const clusterSum = Object.values(clusters).reduce((a, b) => a + b, 0)
  if (clusterSum !== totalProd) {
    throw new Error(`Cluster sum ${clusterSum} !== totalProd ${totalProd}`)
  }

  return {
    schema: "graft-loc-budget-v1",
    generated_at: new Date().toISOString(),
    git_revision: gitRevision(repoRoot),
    target_prod: TARGET_PROD_LOC,
    total_prod: totalProd,
    total_test: totalTest,
    crates,
    clusters,
  }
}

function formatSigned(n) {
  return n > 0 ? `+${n}` : `${n}`
}

function printSummary(report) {
  console.log("=== Graft Core Rust LOC Budget ===")
  console.log(
    `Revision: ${report.git_revision} | Prod LOC: ${report.total_prod.toLocaleString()} / Target <= ${report.target_prod.toLocaleString()} | Test LOC: ${report.total_test.toLocaleString()}`
  )
  console.log("\nBy Crate:")
  for (const [name, stats] of Object.entries(report.crates)) {
    console.log(
      `  ${name.padEnd(18)} prod=${String(stats.prod).padStart(6)}  test=${String(stats.test).padStart(6)}  total=${String(stats.total).padStart(6)}`
    )
  }
  console.log("\nBy Cluster (Prod LOC):")
  for (const [name, count] of Object.entries(report.clusters)) {
    console.log(`  ${name.padEnd(20)} ${String(count).padStart(6)}`)
  }
}

function printComparison(baseline, current) {
  console.log("=== LOC Budget Comparison ===")
  const totalDelta = current.total_prod - baseline.total_prod
  const totalPct = baseline.total_prod > 0 ? (totalDelta / baseline.total_prod) * 100 : 0
  console.log(
    `Total Prod LOC: ${baseline.total_prod} -> ${current.total_prod} (${formatSigned(totalDelta)}, ${totalPct.toFixed(1)}%) | Target <= ${current.target_prod}`
  )
  console.log("\nBy Crate (Prod LOC):")
  for (const crate of CORE_CRATES) {
    const b = baseline.crates?.[crate]?.prod ?? 0
    const c = current.crates?.[crate]?.prod ?? 0
    const d = c - b
    const pct = b > 0 ? (d / b) * 100 : 0
    console.log(
      `  ${crate.padEnd(18)} ${String(b).padStart(6)} -> ${String(c).padStart(6)} (${formatSigned(d).padStart(7)}, ${pct.toFixed(1).padStart(6)}%)`
    )
  }
  console.log("\nBy Cluster (Prod LOC):")
  for (const cluster of Object.keys(current.clusters)) {
    const b = baseline.clusters?.[cluster] ?? 0
    const c = current.clusters?.[cluster] ?? 0
    const d = c - b
    const pct = b > 0 ? (d / b) * 100 : 0
    console.log(
      `  ${cluster.padEnd(20)} ${String(b).padStart(6)} -> ${String(c).padStart(6)} (${formatSigned(d).padStart(7)}, ${pct.toFixed(1).padStart(6)}%)`
    )
  }
}

function main() {
  const args = process.argv.slice(2)
  let jsonOut = null
  let comparePath = null
  for (let i = 0; i < args.length; i += 1) {
    if (args[i] === "--json") {
      jsonOut = args[++i]
    } else if (args[i] === "--compare") {
      comparePath = args[++i]
    } else {
      throw new Error(`Unknown argument: ${args[i]}`)
    }
  }

  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..")
  const report = collectLocBudget(repoRoot)

  if (jsonOut) {
    const outPath = path.resolve(repoRoot, jsonOut)
    fs.mkdirSync(path.dirname(outPath), { recursive: true })
    fs.writeFileSync(outPath, `${JSON.stringify(report, null, 2)}\n`)
  }

  if (comparePath) {
    const baseline = JSON.parse(fs.readFileSync(path.resolve(repoRoot, comparePath), "utf8"))
    printComparison(baseline, report)
  } else {
    printSummary(report)
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main()
}
