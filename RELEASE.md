# Releasing Graft

Graft has four independent release trains:

- [`.github/workflows/cli-release.yml`](.github/workflows/cli-release.yml)
  publishes the `graft` CLI from annotated `vX.Y.Z` tags.
- [`.github/workflows/sdk-release.yml`](.github/workflows/sdk-release.yml) validates pull requests
  and publishes `@eidos.space/graft` from annotated `graft-sdk-vX.Y.Z` tags.
- [`.github/workflows/remote-release.yml`](.github/workflows/remote-release.yml) validates and
  publishes the framework-neutral, Hono, and Cloudflare Remote packages from annotated
  `graft-remote-vX.Y.Z` tags.

- [`.github/workflows/docker-release.yml`](.github/workflows/docker-release.yml) publishes
  the self-hosted server to GHCR and GitHub Release from `graft-docker-vX.Y.Z` tags.

Every release goes through a PR targeting `main`. All release tag types must
point to that PR's exact merge commit, reachable from `origin/main`. Never
release from a side branch or a dirty checkout. Keep annotated tags and never
move a distributed tag. The CLI, SDK and Remote publishers check the merged-PR
association before building. CLI and Remote also recheck recorded major
regressions before publication.

## Performance reports are independent of publishing

`benchmark.yml` records one CLI sample, and `e2ee-performance.yml` records one
round each for core sync, SDK sync and SQLite hydration. They run on PRs, not
again on merge or release tags. The previous release is not rebuilt. Manual
dispatch is available on a PR branch; use it for a failed measurement only,
not to select a faster result.

`performance-report.yml` reads the original run's artifacts and posts the
measurements and comparison as a PR comment. It executes only default-branch
code with write permissions; benchmark jobs have read-only tokens. Each release
train compares with the latest published release in its own tag namespace,
following its merge commit back to the previous PR's retained comment. Raw
samples, resource observations, workload definitions and reference budget
outcomes remain in the linked artifacts; machine-readable timing data remain
in PR comments for the next release.

When first installing the comment workflow, or if only posting failed, dispatch
`performance-report.yml` with the completed performance run ID. This consumes
the existing artifact and does not measure again.

SDK timings are observation-only. Retain the measurements and investigate
outliers independently of SDK publication. CLI and Remote consider only
comparable elapsed-time observations: same runner, architecture,
Rust toolchain and workload fingerprint, **at least 2× slower and at least
500 ms additional time**. Both conditions must hold. CLI, SDK and Remote
release decisions are recorded separately. An old absolute-budget overrun alone
does not block publication. One observation is not a statistical tail estimate
or a production latency SLA.

Without a compatible previous report, record a new baseline. Missing
measurements are explicitly unavailable, not a performance pass. Preserve the
first valid result per suite and PR head; an empty or faster rerun cannot clear
a known major regression for that head. Fix a major regression in a new commit
and measure that commit once. An API read error is not evidence that no report
exists; retry the failed metadata operation without rebuilding successful jobs.

Functional, security, compatibility, artifact and public-install checks remain
required. Do not rerun successful performance jobs, build extra signed/native
candidates or repeat the full source suite merely to chase a timing budget.
Use `.agents/skills/graft-release/SKILL.md` for release coordination.

## Prepare the release commit

For a core/CLI release, align `graft-native-crypto`, `graft`, `graft-sqlite`,
`graft-cli`, `graft-test` and `graft-tracing`, update the matching changelog
section, then merge the release PR. The SDK and Remote versions are independent.
The CLI preparation tool requires the current `origin/main` commit.

The latest tag merged into `origin/main` can be found with:

```sh
git fetch --tags origin
git tag --merged origin/main --sort=-v:refname | head -n 1
```

## Validate and publish

From a completely clean checkout of the current `origin/main`, validate the release without changing Git state:

```sh
just run release <VERSION>
```

When those checks pass, create and push the annotated release tag:

```sh
just run release --execute <VERSION>
```

`VERSION` must use `X.Y.Z` or `X.Y.Z-rc.N`. The script rejects dirty worktrees, untracked files, version mismatches, non-main commits, and existing tags.

Pushing the tag starts the release workflow. It builds all CLI targets, packages them, generates
`SHA256SUMS`, and only then creates or updates the GitHub release. A version containing a suffix
such as `-rc.1` is published as a prerelease.

## Prepare an SDK release

Keep these versions equal:

- `packages/graft-sdk/package.json`
- `crates/graft-sdk/Cargo.toml`
- `crates/graft-sdk-node/Cargo.toml`
- every `@eidos.space/graft-*` optional dependency in the root package

Add a matching `## Graft SDK X.Y.Z — YYYY-MM-DD` entry to
`packages/graft-sdk/CHANGELOG.md`. The release workflow extracts that exact section for the
GitHub release body.

The five optional dependencies are release-artifact metadata. Keep them out of the source root
package so `pnpm install --frozen-lockfile` does not resolve an unpublished version; after the five
native packages are assembled, `release:prepare` injects exact dependencies matching the root
version and `release:verify` checks all six manifests before publication.

The SDK version is independent from the CLI version. Before tagging, merge the SDK pull
request and wait for the full `Release Graft SDK` pull-request matrix. It builds every advertised
binary and tests it on Node.js 20 and 24.

From a clean checkout of the merged `origin/main` commit:

```sh
version=0.3.0
test "$(node -p "require('./packages/graft-sdk/package.json').version")" = "$version"
git tag -a "graft-sdk-v${version}" -m "Graft SDK v${version}"
git push origin "graft-sdk-v${version}"
```

The tag workflow:

1. verifies the annotated tag, `main` ancestry, lockfile, and package/crate versions;
2. builds macOS arm64/x64, Linux glibc arm64/x64, and Windows x64 addons;
3. tests every binary on Node.js 20 and 24;
4. generates one constrained optional npm package per platform and proves the artifact set is
   complete;
5. publishes platform packages before the `@eidos.space/graft` root package;
6. creates a GitHub SDK release from the matching SDK changelog section and attaches every addon
   plus `SHA256SUMS`;
7. installs the public root package on all supported platforms, opens a real repository session,
   and verifies the up-to-date merge plan/apply path.

### First npm publish

npm trusted publishing can only be configured after each new package name exists. Bootstrap the
first release with one short-lived granular npm token that can create public packages in the
`@eidos.space` scope. Store it as the `NPM_TOKEN` secret in the GitHub `npm` environment; never put
it in repository files or logs. Delete the secret after the first successful release.

The initial release creates these names:

```text
@eidos.space/graft
@eidos.space/graft-darwin-arm64
@eidos.space/graft-darwin-x64
@eidos.space/graft-linux-arm64-gnu
@eidos.space/graft-linux-x64-gnu
@eidos.space/graft-win32-x64-msvc
```

After the first release, configure each package's npm trusted publisher with:

```text
organization: eidos-space
repository: graft
workflow: sdk-release.yml
environment: npm
allowed action: npm publish
```

All six SDK package names already exist. Stable SDK releases use only this OIDC trusted publisher;
the workflow does not read or set `NPM_TOKEN`.

The release job has only `contents: write` and `id-token: write`; subsequent publishes use
short-lived npm OIDC credentials and automatic provenance. Configure the GitHub `npm` environment
with required reviewers if release approval is desired. The workflow pins npm 11.16.0 because
trusted publishing requires npm 11.5.1 or newer and Node.js 22.14.0 or newer.

### Partial SDK release recovery

npm versions are immutable and multi-package publication is not atomic. If the workflow stops:

1. do not rebuild or move the tag;
2. inventory the root and all five platform names at the same version;
3. re-run the failed workflow with the unchanged tag and artifacts;
4. the release script skips versions already visible on npm and publishes only missing packages;
5. never publish different bytes under a platform/version that already exists.

New package names can return a successful publish response before their packument is visible from
the registry read path. The release script polls for up to ten minutes after every publish and logs
progress once per minute. Do not retry while that visibility check is active: an early retry can
receive `E403` because the immutable version already exists even though `npm view` still returns
`E404`.

The root package is always published last, after all platform packages are visible. If the root
exists while a platform package is missing, publish that unchanged platform artifact immediately
or deprecate the incomplete root version.

## Prepare a Remote package release

Keep these versions equal:

- `packages/graft-remote/package.json`
- `packages/graft-remote-hono/package.json`
- `packages/graft-remote-cloudflare/package.json`

Add a matching `## Graft Remote X.Y.Z — YYYY-MM-DD` section to
`packages/graft-remote/CHANGELOG.md`. Before publication, the tag workflow requires
that committed section to contain release notes, and uses it as the GitHub release
body. A heading or comparison link alone is not a release description. Preview it
with `node scripts/remote-release.mjs notes X.Y.Z`.

The Remote release is independent from the CLI/SQLite and resident SDK versions. From a clean
checkout of the merged `origin/main` commit:

```sh
version=0.1.0
node scripts/remote-release.mjs validate "$version"
git tag -a "graft-remote-v${version}" -m "Graft Remote v${version}"
git push origin "graft-remote-v${version}"
```

The workflow builds and tests all three packages, creates deterministic tarballs, verifies their
contents and SHA-256 checksums, publishes core before the Hono and Cloudflare adapters, and then
tests public installs on Node.js 20/24 and in a Wrangler dry-run bundle. It also creates a GitHub
release without replacing the repository's latest CLI/SQLite release.

The first Remote release uses the same short-lived `NPM_TOKEN` bootstrap described above. After
the package names exist, configure each package's npm trusted publisher with:

```text
organization: eidos-space
repository: graft
workflow: remote-release.yml
environment: npm
allowed action: npm publish
```

Then delete `NPM_TOKEN` from the GitHub `npm` environment. If a Remote release stops partway, do
not move or recreate the tag. Re-run the unchanged workflow: it verifies the same release archives,
skips versions already visible on npm, and publishes only missing packages.

## Docker server release (independent train)

The Docker server uses `services/graft-remote-docker/VERSION` and annotated
`graft-docker-vX.Y.Z` tags, with `.github/workflows/docker-release.yml`. These tags
do not match the CLI, SDK or Remote publisher patterns. Prepare a release PR to
`main`, run the native AMD64/ARM64 container checks, and wait for the coordinated
Remote/SDK/Lite acceptance before tagging its exact merge commit.

The publisher requires the formal Remote and SDK versions in `REMOTE_VERSION`
and `SDK_VERSION` to be public. Each native runner tests the built image using the
public SDK before pushing its architecture digest to GHCR. The manifest combines
those tested digests; GitHub Release includes digest-pinned Compose, source commit,
image metadata and checksums. GHCR must allow anonymous pulls (the initial package
may need its visibility configured). Never substitute a cross-build for execution
or a development native override for a published SDK.

For partial publication, preserve version/commit/digests. Already-published
architecture images are reused only when their source commit matches. Existing
manifests may be reused only with exactly matching child digests. Do not move tags
or overwrite a manifest to repair a release; resolve the failing visibility/test
or artifact step against the same candidate, or release a new version.
