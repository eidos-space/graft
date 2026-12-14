# Changelog

## Unreleased

## Graft 0.16.3 — 2026-12-14

- Reopening a repository skips journal entries already persisted in each Fjall keyspace, preventing duplicate SQLite page blobs.
- Run `graft gc` once after upgrading to compact existing duplicate page blobs. Use `--dry-run` to preview unreachable records without compacting.
- Text and JSON output report repository size before and after GC and net space reclaimed, including savings when no logical pages were pruned.

## Graft 0.16.2 — 2026-12-07

- Status and staging reuse repository metadata and process ordinary files in batches.
- Staging recognizes a SQLite database that replaces a previously tracked ordinary file.
- SQLite row diffs preserve row identity when database maintenance moves records between pages.

## Graft 0.16.1 — 2026-10-19

### Fixed

- Republish complete SQLite history after a lazy clone by retrieving missing
  historical snapshot data from an eligible original source remote. Publishing
  to an empty destination no longer leaves old commits unreadable.
- Resolve keyspace IDs once per journal recovery pass, reducing repeated
  metadata lookups while retaining deleted and recreated keyspace behavior.

### Changed

- Group compact-folder, expand-folder, and collapse-folder controls in the
  explorer header menu. Bulk expansion still excludes database tables.
- Show read-only table status as a badge after the breadcrumb, reclaiming the
  separate toolbar row.
- Refresh bilingual CLI and SDK guides with SQLite comparison, incremental
  delta, row-conflict, and snapshot-restore recipes.

### Compatibility

- Repository, snapshot, and remote formats and public APIs are unchanged.

### 中文

- 惰性克隆后向新远端发布历史时，从原来源补齐缺失的 SQLite 旧快照数据，避免旧提交无法读取。
- 日志恢复复用 keyspace ID 映射，减少重复元数据查询，并保持删除后重建 keyspace 的恢复行为。
- 目录紧凑、展开和收起操作移到目录树顶部菜单；批量展开仍不包含数据库表。
- 只读状态改为面包屑后的 badge，移除独占一行的工具栏。
- 更新双语指南，补充 SQLite 比较、增量数据、行冲突和快照恢复示例；数据格式和公共 API 不变。

## Graft 0.16.0 — 2026-10-19

### Added

- `graft .` and `graft ui <folder>` open a local browser workspace for reviewing
  files, working changes, and commit history. The CLI embeds the complete React
  UI; prebuilt releases do not require Node.js or a separate web server.
- SQLite files expose tables as manually expanded explorer nodes. Glide Data
  Grid provides virtual rows and columns, version-checked page reads, row diffs,
  and full-text cell inspection. Text, including HTML and SVG, uses the source
  viewer; images, audio, video, and PDF have dedicated worktree previews.
- Text editing, branch creation and switching, and merge conflict resolution
  are available in the workspace. Text conflicts support current, incoming, or
  both per block; database conflicts support current or incoming per row or cell.
  Review drafts survive navigation and refresh. Completing a resolved merge
  creates its merge commit.
- Resizable left/right explorer panes, compact folders, scoped filtering, theme
  switching, and a keyboard shortcut reference keep review navigation compact.

### Fixed

- Repository inventory remains available after reopening an active merge.
- Row diffs expose declared primary-key columns and rowid aliases so viewers
  can show logical IDs without duplicating key columns.
- Saving protects pending writes and rejects externally changed files. Startup
  prints loading feedback immediately; stale sessions and failed reads provide
  recovery instructions.

### Compatibility

- Repository and snapshot formats are unchanged. Diff JSON adds `rowid_alias`
  and fills declared `primary_key_columns` for ordinary rowid tables without
  changing how rows are matched.
- The viewer binds to loopback and requires its per-process session token.
  Database browsing is read only; conflict resolution uses repository commands.
  Structural database conflicts still require the CLI. Text previews and full
  cell details are limited to 2 MB.
- Frontend assets are generated in CI and release builds. Local source builds
  must build `web-ui` before compiling the CLI; generated assets and design
  drafts are excluded from version control.

## Graft 0.15.5 — 2026-08-28

### Fixed

- `graft upgrade` now restores the executable permission on downloaded Unix binaries before
  validating them, and CLI release archives preserve that permission after GitHub artifact
  staging.
- The shell installer now resolves the latest stable CLI tag from both compact and pretty-printed
  GitHub release metadata.

### Compatibility

- Repository, snapshot, remote, CLI JSON, and SDK session formats are unchanged.

## Graft 0.15.4 — 2026-08-28

### Added

- Repository configuration now supports Git-style `user.name` and `user.email` keys through
  `graft config`. New commits, annotated tags, and reflogs use the configured identity.

### Changed

- `graft log` now prints the canonical author stored in each commit instead of substituting a
  hard-coded Graft identity.

### Compatibility

- Repository and snapshot formats are unchanged. Repositories without an explicit user identity
  retain the deterministic `Graft <graft@example.invalid>` fallback.

## Graft 0.15.3 — 2026-08-27

### Added

- `graft upgrade` downloads, verifies, and installs the latest stable CLI release for the current
  platform.

### Changed

- `graft log` now uses Git-style commit blocks and opens a pager for interactive terminals, keeping
  the newest commit visible first while allowing keyboard navigation.

### Fixed

- SQLite worktree comparisons now ignore the schema cookie rewritten by online backup, preventing
  clean databases committed on macOS from appearing modified after a Windows clone.

### Compatibility

- Repository and snapshot formats are unchanged. Disposable SQLite page-index and worktree-probe
  caches are rebuilt under version 5 so previously cached false modifications cannot survive the
  upgrade.

## Graft 0.15.2 — 2026-08-26

### Changed

- `graft log` now reads atomic refs and immutable repository objects without opening runtime
  storage, so it remains available while an embedded SDK session owns the repository lock.
- `graft status` now revalidates and renders an exact status snapshot published by the repository
  owner before opening runtime storage. Stale or missing snapshots still fall back to the
  authoritative status path instead of reporting optimistic results.

### Compatibility

- Repository, object, snapshot, and status-cache formats are unchanged. Index updates now use
  atomic replacement so concurrent readers observe a complete old or new index.

## Graft 0.15.1 — 2026-08-25

### Fixed

- `GRAFTD01` creation and application now preserve the exact bytes and SHA-256 identity of
  immutable WAL-mode SQLite snapshots instead of passing them through SQLite online backup.

## Graft 0.15.0 — 2026-08-25

### Added

- `graft delta create`, `graft delta inspect`, and `graft delta apply` expose the repository-
  independent `GRAFTD01` SQLite page-delta format. Deltas embed exact byte lengths and SHA-256
  identities for both sides, stream page-by-page, and never overwrite existing outputs.

### Compatibility

- `GRAFTD01` is a new opt-in transport format. Repository objects, snapshots, refs, remotes, and
  existing CLI commands are unchanged.

## Graft 0.14.0 — 2026-08-22

### Added

- `graft diff --no-index <from.sqlite> <to.sqlite>` compares two physical SQLite files without a
  repository. Optional `--rows` and `--json` modes expose logical schema/table/row changes from
  consistent online snapshots that include committed WAL frames.

### Changed

- Object-pack indexes now advertise an optional, integrity-neutral commit ancestry hint. Fetch
  selects every pack from the requested head to an already-local ancestor and downloads that set
  through one bounded read bundle instead of paying one authenticated round trip per push. Existing
  indexes without ancestry use a 128-pack/48 MiB bounded batch and retain exact lazy discovery above
  that limit.
- HTTP Remotes support an additive, bounded `read-bundle` operation for immutable objects. Pack
  indexes and snapshot commits are fetched in sorted batches, requests above the 256-object server
  limit are split automatically, and older services fall back to bounded individual reads.
- Remote pack indexes now use a disposable persistent cache. The Remote listing remains
  authoritative, while missing or corrupt cache entries are fetched once and repaired without
  changing repository truth.
- Snapshot hydration collects missing commits across every log range before writing one local
  batch, instead of walking each range through its own Remote request loop.
- On Windows, an indexed clean SQLite worktree can seed the first private merge candidate through
  the kernel file-copy path instead of reconstructing every page from Graft storage. The private
  copy is verified against Ours' exact content-addressed page index; a missing index, changed
  worktree, or copy mismatch retains authoritative snapshot materialization.
- SQLite merge planning now overlaps a verified private Ours candidate and its complete
  `integrity_check` with the independent Base-to-Ours/Base-to-Theirs row analysis. Rejected plans
  cancel the validation worker and remove its private file; missing exact page indexes retain the
  ordinary post-plan path rather than speculating with a full snapshot materialization.
- Local storage commits record their content hash while the complete changed segment is already in
  memory. Legacy local commits are hashed once and backfilled in place without rebuilding their
  page-version index, preventing later sparse merge imports from rereading an old full-database
  checkpoint merely to reconstruct repository snapshot identity.
- Three-way SQLite planning shares one cached dense page-origin manifest for Base, Ours, and Theirs.
  Base is no longer rebuilt for both candidate derivation and both row-diff readers, and direct
  vector lookup replaces balanced-tree lookup for every decoded page.
- SQLite row merge now reuses proven segment page sets across immutable snapshots, targets
  `WITHOUT ROWID` analysis to changed B-tree pages, and installs an already validated merge
  candidate directly instead of serializing the database again during completion.
- Candidate construction performs a complete integrity proof once for an exact immutable Ours
  state before mutation, then relies on SQLite's transactional constraint/index maintenance,
  touched-cell checks, and a complete post-apply foreign-key check instead of cold-scanning every
  inherited page again.
- macOS can seed the first private merge candidate from an indexed clean Ours worktree through an
  APFS copy-on-write clone. The clone is verified against Ours before mutation; clone failure,
  missing proof data, and other platforms retain authoritative snapshot materialization.
- Transactional SQLite merge replay now captures committed WAL page numbers and, after a successful
  checkpoint and validation, imports only pages that differ from Ours. Missing, malformed, or
  partial WAL data safely falls back to an authoritative full candidate import.
- Exact-token SDK merge continuation commits an already installed, clean SQLite candidate without
  rewriting it or immediately rescanning the complete worktree; its exact `worktree_paths` result
  is empty when no file was physically changed. Validated file fingerprints survive that
  ref/index-only commit, so the next status refresh is metadata-only and still invalidates on an
  external write.
- Clone upload bundles now declare their exact encoded byte length so clients can report total
  download size, percentage, and estimated time remaining while streaming a repository.
- Remote backends may return object metadata with list results to avoid per-object metadata reads
  when calculating an upload bundle's total size; existing path-only backends remain supported.
- Renamed the Rust CLI package and crate directory from `graft-tool` to `graft-cli`. The installed
  executable remains `graft`.
- Repository commands now retain repository-scoped session state directly instead of reusing a
  live SQLite VFS file handle.

### Fixed

- Node SDK `applyMerge()` can now report snapshot hydration bytes, allowing hosts to fetch a Remote
  ref once and then apply the guarded fetched plan without invoking `pull()` and fetching the ref a
  second time.
- Transfer progress now coalesces short request bodies into 100 ms aggregate updates and flushes
  one final value per direction, preventing large SQLite pushes from flooding host callback queues
  after the Remote ref is already published.

### Removed

- Removed the dynamic/static SQLite extension, custom Graft VFS, debug Volume PRAGMAs, vendored
  `sqlite-plugin`, and their extension-only SQL and Antithesis test infrastructure.
- Removed SQLite extension release artifacts and installation documentation. Applications should
  use ordinary SQLite worktree files through the CLI or a resident Node.js/Electron SDK session.

### Compatibility

- Pack-index `commits` ancestry is an optional additive field in format version 1. Older clients
  ignore it; newer clients treat it only as a prefetch hint and still validate every object ID.
- `read-bundle` is an additive Remote capability. New clients transparently use individual GETs
  when a service returns protocol-aware 404, 405, or 413 responses; existing clients continue to
  use the unchanged raw-object endpoints.
- Merge, repository, snapshot, and Remote formats are unchanged. Continue remains conservatively
  classified as worktree-materializing before a call even though its validated fast path may
  return an empty exact path set afterward.
- New clients prefer the `X-Graft-Bundle-Total-Bytes` response header and fall back to
  `Content-Length` for older servers. Existing clients can ignore the additive header.
- Repository objects, snapshots, remotes, CLI commands, the `graft` executable name, and the SDK
  repository model are unchanged. Applications that load `libgraft_ext` or open databases with
  `vfs=graft` must migrate to physical SQLite worktree files.

## Graft 0.13.0 — 2026-08-11

### Added

- Added a durable merge workflow across the core repository service, Rust SDK, Node.js contract,
  and WebAssembly runtime: callers can fetch, plan, apply, inspect, continue, or abort an
  up-to-date, fast-forward, or three-way merge without reconstructing repository state.
- Merge conflicts expose stable path details and base/ours/theirs/result content, with text edits,
  whole-path ours/theirs choices, and per-row SQLite ours/theirs resolutions guarded by immutable
  plan and merge tokens.
- The Playground now includes repeatable common-ancestor branch fixtures, durable conflict recovery
  after reload, stale-token demonstrations, and real WASM coverage for the complete merge lifecycle.
- Added versioned English and Chinese specifications for repositories, snapshots, diffs, merge,
  remote sync, SQLite integration, runtime adapters, and physical worktree materialization.

### Changed

- Merge status is reconstructed from durable repository refs and index stages, so interrupted or
  reopened sessions retain both sides and a clear continue-or-abort recovery path.
- Playground commit history now keeps changed files inside expandable commits and opens one
  full-width, Eidos-style diff inspector only when a path is selected.
- Documentation now defines stage and commit as non-materializing operations and distinguishes
  physical worktree replacement from snapshot hydration, row-diff compatibility materialization,
  and export.

### Fixed

- Snapshot preparation validates hydration markers and fetches the exact missing LSN range instead
  of trusting incomplete local state, repairing holes without re-fetching already available data.
- Merge application rejects stale plans, changed HEADs, concurrent writers, and invalid resolution
  tokens without silently overwriting either side of a conflict.

### Compatibility

- Repository and Remote object formats are unchanged. Active merge recovery adds only ordinary
  repository refs and index stages; clients that do not use the new workflow can continue reading
  existing repositories.
- Operations that may replace SQLite worktree files still require applications to close long-lived
  database handles first and reopen them after success, failure recovery, continue, or abort.
- The independently versioned `@eidos.space/graft` npm package is not published by the `v0.13.0`
  core tag; its merge API will ship through a separate SDK release.

## Graft SDK 0.3.8 — 2026-08-10

### Added

- Diverged upstream status now exposes the exact Local head, Remote-tracking head, and common
  ancestor through Rust serialization and the npm TypeScript contract.

### Fixed

- Incremental Pull starts snapshot hydration with a fresh HTTP connection pool after fetching the
  repository graph, preventing a stale pooled HTTP/1 connection from stalling the first storage
  request until the 30-second transport timeout.
- Abort signals now interrupt in-flight snapshot hydration and prepared snapshot Push work, return
  the stable SDK cancelled error, and leave retry/reopen recovery available to the host application.

### Compatibility

- Repository and Remote protocol formats are unchanged. Existing consumers can ignore the optional
  `common_ancestor` field; hosts that close SQLite handles around Pull should pass an AbortSignal and
  still validate and reopen their handles when a cancelled materialization settles.

## Graft 0.12.0 — 2026-08-10

### Added

- Commit history now records aggregate path-change counts and exposes bounded changed-path
  summaries without hydrating every tracked SQLite database or artifact.
- Repository status and diffs preserve path identity across moves, including first-class rename
  information for SQLite databases and exact-content artifacts.
- HTTP Remotes support streamed clone bundles and resumable multipart uploads for large immutable
  objects.

### Changed

- Large-repository status, history, explicit-path diffs, ignore checks, and SQLite row diffs use
  persistent classification caches and bounded page-aware algorithms.
- Physical SQLite files retain their worktree identity across checkpoints, while sparse and
  WITHOUT ROWID table diffs avoid scanning unrelated rows.
- The documentation site now serves the canonical installer directly from
  https://graft.eidos.space/install.sh.

### Fixed

- Large Remote pushes reconcile ambiguous publication outcomes, tolerate proxy-safe existence
  probes, and resume completed multipart upload parts after interruption.
- SQLite page indexing normalizes volatile header counters and tracks overflow and freelist page
  ownership without changing authoritative repository data.
- The installer now selects stable vX.Y.Z CLI releases instead of mistaking independent SDK or
  Remote releases for CLI versions.

### Compatibility

- Commit objects written by v0.12.0 may contain the path-changes header. Older CLIs, including
  v0.11.0, reject those objects; upgrade every CLI that opens a repository before writing commits
  with v0.12.0. Existing objects created by older releases remain readable.
- Derived SQLite caches are replaceable and may be removed or rebuilt without affecting snapshots,
  commits, or restore behavior.

## Graft SDK 0.3.7 — 2026-08-04

### Added

- Added `recordPathMove`, an index-only SDK operation that records completed file or directory
  moves without re-reading artifact payloads or re-importing SQLite databases.
- Added first-class `renamed` changes with `previous_path` across status, staged and historical
  diffs, changed-path pages, bounded SQLite output, Node bindings, and TypeScript declarations.

### Changed

- SQLite path moves are paired by stable Volume identity, so moving an Eidos File and then editing
  it remains one rename with ordinary row changes instead of degrading into delete plus add.
- Exact artifact moves are paired by content object identity, directory moves expand tracked
  descendants atomically, and path-filtered history recognizes a rename from either its old or new
  path without hydrating unrelated SQLite contents.
- `diffSqlitePaths` can fall back to staged state and overlay staged move identity onto current
  worktree rows, keeping applications summary-first and free from rename reconstruction logic.

### Compatibility

- Existing commit objects and three-field path-change counts remain unchanged; renames contribute
  to the existing modified count while exposing their richer per-path representation.
- Existing SDK operations remain available. Recording a move is non-materializing and preserves
  the worktree as the application's authoritative local state.

## Graft SDK 0.3.6 — 2026-08-03

### Added

- Added checksummed, content-addressed SQLite page-ownership indexes that map changed overflow and
  freelist pages back to their logical tables without scanning unrelated million-row tables.
- Added regression coverage for overflow allocation and release, repeated checkpoints in one
  resident session, and repeated edits to the same SQLite pages.

### Changed

- Worktree probes now combine current `dbstat` ownership, baseline ownership, and validated
  freelist traversal to keep changed-table classification exact across page reuse.
- Page ownership remains replaceable derived cache data alongside page hashes and worktree probes;
  it can be deleted or rebuilt without changing snapshots, commits, or restore semantics.

### Fixed

- Changing a small `eidos__views` layout value no longer falls back to scanning unrelated large
  tables when SQLite allocates overflow pages from the freelist.
- Checkpointing an ordinary physical SQLite file no longer turns its staged snapshot into a live
  Volume binding, so edits made immediately after a checkpoint remain visible to status and the
  next checkpoint.

## Graft SDK 0.3.5 — 2026-08-02

### Added

- Added checksummed, content-addressed SQLite page indexes and worktree probes for large database
  files, with conservative fallback when fingerprints are racy or cache data is unavailable.
- Added stable physical SQLite readers, prepared stage state, and snapshot hydration proofs that
  stay outside the authoritative repository database write set.
- Added reproducible ordinary-file, Git-like, synthetic SQLite, and real Eidos benchmark suites
  with checked-in baseline/candidate raw results and a full performance report.

### Changed

- Checkpoint summaries now choose a changed-page-aware rowid algorithm or a bounded primary-key
  algorithm based on SQLite table layout instead of applying one scan strategy to every table.
- Staging retains the exact canonical SQLite snapshot and changed-table candidates for commit,
  avoiding a second read of the live application database.
- Status refresh preserves proven local classification across Remote projection changes and
  refreshes ahead/behind metadata independently.
- SQLite page indexes use the same content semantics as the Graft VFS across raw and online-backup
  snapshots, ignoring only SQLite's volatile page-1 counters and invalidating older cache schemas.

### Performance

- On the checked 460,689,408-byte Eidos fixture, dirty status fell from 5.40 seconds to 19.7 ms,
  selected metadata rows from 10.06 seconds to 1.69 ms, and a metadata-only checkpoint commit from
  21.30 seconds to 1.69 ms; peak RSS fell from 3.88 GiB to 672.7 MiB.
- A paired 5.6 MiB Git-like repository workload remained within benchmark noise for ordinary
  stage, commit, row diff, checkout, and filesystem Remote push, with unchanged storage bytes.

### Compatibility

- SQLite files smaller than 16 MiB bypass the persistent page index because an authoritative scan
  is cheaper at that scale. Derived caches are optional and may be deleted without affecting
  repository correctness.
- `stagePaths` remains API-compatible but still performs per-path core work; large explicit path
  batches remain a documented performance limit.

## Graft Remote 0.2.1 — 2026-08-02

### Added

- Added resumable multipart upload negotiation for large immutable Remote objects and Cloudflare
  R2 multipart storage support.
- Added retry-safe part upload, completion reconciliation, protocol tests, and fallback for Remotes
  that do not advertise multipart capabilities.

### Changed

- Large segment publication can resume completed parts instead of restarting the entire object
  after a timeout or interrupted request.

## Graft SDK 0.3.4 — 2026-08-01

### Added

- Added `diffSqlitePaths`, a bounded SQLite diff surface with a payload-free table summary mode
  and an independently paged row-detail mode for one explicitly selected table.
- Added opaque row cursors, cooperative cancellation, and aggregate/file telemetry for rows
  scanned, rows returned, truncation, and the active streaming or compatibility path.

### Changed

- Rowid tables now merge changes in stable rowid order one SQLite leaf page at a time and stop after
  one page plus a lookahead row instead of materializing every changed row.
- Empty-to-populated summary comparisons count leaf cells without decoding row payloads, keeping
  million-row history expansion responses small enough for Electron IPC and renderer consumption.
- Native-page-size Eidos `STRICT WITHOUT ROWID` tables now stream in primary-key order instead of
  copying both SQLite snapshots and materializing complete tables before applying the row limit.

### Performance

- On the checked 437,227,520-byte Eidos fixture, the all-table summary completed in about 1.8
  seconds with a 1,405-byte response; the first 100-row page for the million-row table completed in
  about 1.1 seconds with a 55,927-byte response after scanning 101 changed rows.

### Compatibility

- `diffPaths({ rows: true })` retains its existing full-row behavior. New large-diff consumers
  should use `diffSqlitePaths` summary-first paging.
- Custom-collation or descending `WITHOUT ROWID` primary keys and non-native SQLite page sizes
  return bounded payloads through the reported `materialized_compat` path, whose snapshot memory
  can still scale with database size.

## Graft SDK 0.3.3 — 2026-07-31

### Added

- Added an optional table filter to explicit-path SQLite row diffs, including safe telemetry that
  identifies the requested table and how many tables were scanned.
- Added logical row diffs for SQLite files introduced by an initial checkpoint or added/deleted
  between checkpoints.

### Changed

- Table-detail requests now scan only the selected SQLite table instead of every table in the
  database while preserving file and table summary metadata.
- Large Remote pushes now use phase-specific transfer timeouts, reconcile ambiguous publication
  outcomes, and expose stable SDK error codes for safe retry handling.

### Fixed

- Push retries no longer restart already completed immutable object uploads when the final
  publication response times out.
- Row-detail consumers can request one changed table without paying the cost of unrelated large
  tables in the same Eidos File.

## Graft SDK 0.3.0 — 2026-07-30

### Added

- Added persistent, generation-based incremental status with safe cache telemetry and crash-safe
  reuse across repository sessions and utility-process restarts.
- Added lightweight `repositoryMetadata` and credential-free `listRemotes` APIs that inspect no
  worktree paths.
- Added paged `historySummaries`, lazy `commitChangedPaths`, explicit-path `diffPaths`, bounded
  `isIgnoredPaths`/inventory queries, batch `stagePaths`/`restorePaths`, and index-only
  `untrackPaths`.
- Added cancellable `readPathContent({ revision, path, maxBytes })` for bounded, hash-validated
  artifact reads without exposing repository object storage.

### Changed

- Working and historical explicit-path diffs now hydrate only requested tree entries and blobs;
  history summary lists no longer load full trees or artifacts.
- Long-running status, diff, history, stage, restore, inventory, tree, and SQLite page loops now
  cooperate with `AbortSignal` without poisoning the retained session.
- SDK publication now uses npm OIDC Trusted Publishing and validates public installs on Node.js 20
  and 24 across all five advertised native targets.

### Fixed

- `commit` now advances from the staged canonical snapshot without replacing worktree SQLite files,
  preserving open application handles and inode identity.
- Concurrent file/directory, rename, unlink/recreate, and symlink changes now retry or return the
  structured `GRAFT_SDK_REPOSITORY_STALE` error instead of leaking raw filesystem errors.
- UTF-8 text classification now validates code points crossing the 8192-byte sniff boundary;
  incompatible persisted classifications are rejected through a snapshot schema bump.

### Performance

- On the checked-in 46,665-path macOS arm64 fixture, a validated persisted reopen is approximately
  291 ms, resident hot status approximately 101 ms, one-path diff approximately 19 ms, and 50-entry
  history summary approximately 10 ms.

### Compatibility

- Existing APIs remain available. `restore`, `restorePaths`, `pull`, and `cloneRepository` are the
  only operations that materialize worktree files; `commit`, stage, metadata, history, diff, and
  ignore APIs are non-materializing.
- Existing checkpoints are immutable. Corrected UTF-8 classification applies to newly staged
  snapshots and future diffs.

## Graft 0.11.0 — 2026-07-30

### Added

- HTTP Remotes can now negotiate `receive-pack` and `receive-bundle` so an
  incremental push publishes immutable objects and the ref update in two
  protocol requests instead of checking and uploading every object separately.
- `@eidos.space/graft-remote`, `@eidos.space/graft-remote-hono`, and
  `@eidos.space/graft-remote-cloudflare` provide reusable protocol, routing,
  and R2/Durable Object layers for compatible hosted Remotes.
- Push tracing reports safe phase timings, request counts, transferred bytes,
  correlation IDs, and `Server-Timing` data without exposing credentials,
  repository URLs, row contents, or local paths.

### Changed

- `@eidos.space/graft` 0.2.0 uses the bundled push protocols from resident
  repository sessions while preserving the public session API and fallback
  compatibility with existing HTTP Remotes.
- Snapshot and external-file objects are bundled deterministically, uploaded
  with bounded streaming, and published through the existing compare-and-swap
  ref boundary.

### Performance

- A one-row incremental SQLite push to the staging HTTP Remote now needs two
  data-plane requests rather than six, with measured resident-session median
  latency reduced from 5.23 seconds to 3.16 seconds.
- Reusing one HTTP connection for ref discovery and bundle publication removes
  duplicate DNS, TCP, TLS, and authentication setup within a push.

### Compatibility

- Clients automatically fall back to the public object-by-object protocol when
  a Remote does not advertise bundled receive capabilities.
- Non-fast-forward protection, force behavior, atomic ref publication, retry
  after partial upload, clone/fetch/pull, and logical SQLite row diffs retain
  their existing behavior.

## Graft 0.10.0 — 2026-07-29

### Added

- You can now reuse root and nested `.gitignore` files to keep generated or
  local-only worktree paths out of Graft with Git-compatible matching rules.

### Changed

- `.graftignore` now uses the same matching syntax as `.gitignore` and takes
  precedence when both files define rules in the same directory.
- You can stage changes to already tracked paths normally even when a later
  ignore rule matches them; ignored untracked paths still require
  `graft add --force`.

## Graft 0.9.0 — 2026-07-28

### Added

- Applications can now retain one in-process Graft repository session instead
  of starting a CLI process for every operation.
- The new `@eidos.space/graft` 0.1.0 package exposes the repository session as
  an ABI-stable Node-API 8 class for Node.js and Electron.
- SDK consumers can explicitly inject and rotate HTTP bearer credentials in
  memory without writing tokens to repository config, URLs, logs, or errors.
- The SDK covers repository initialization, status, add-all, commit, diff,
  history, restore, remote configuration, push, fetch, pull, and clone.

### Changed

- `RepositoryCommandService` is now a public, reusable control-plane boundary;
  the CLI keeps its existing one-command behavior while embedded sessions reuse
  the same runtime.
- Repository operations are serialized within one session, while different
  repositories can run concurrently.
- SDK release automation builds and tests native packages for macOS arm64/x64,
  Linux glibc arm64/x64, and Windows x64 before publishing the root npm package.

### Compatibility

- `restore`, `pull`, and clone materialize tracked worktree files. Applications
  must close affected SQLite handles before those calls and reopen them after
  completion.
- The SDK uses explicit in-memory credentials; the CLI retains its existing
  environment-variable credential compatibility path.
