//! Repository command execution for CLI and embedding use cases.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use graft::{
    remote::{RemoteConfig, RemoteCredentialErr, RemoteCredentials},
    repo::{
        CommitFileState, CommitObject, RepoCommitChangedPathsPage, RepoHistorySummaryPage,
        RepoStatus, Repository, UserConfig,
    },
    setup::{GraftConfig, setup_graft_lazy, setup_graft_temporary_lazy},
};

use crate::{
    error::ErrCtx,
    page_delta::{parse_sha256_hex, sha256_hex_bytes, write_delta_from_readers},
    pragma::{
        GraftCommand,
        output_types::{LsFilesSpec, StatusSpec},
        parse::{
            parse_remote_config_uri, parse_row_identity, parse_upstream_ref,
            split_remote_branch_or_refspec,
        },
        repo_checkout::{
            export_repo_path, restore_repo_paths_batch, write_repo_file_state_to_new_path,
        },
        repo_conflicts::{
            normalize_repo_sqlite_merge_inputs, prepare_repo_semantic_merge_seed,
            resolve_repo_cell_conflict, stage_repo_external_sqlite_result,
            stage_repo_worktree_sqlite_result,
        },
        repo_core::repo_for_file,
        repo_diff::{repo_status_for_file, run_repo_diff_paths_batch},
        repo_staging::run_repo_add_paths_batch,
        spec::{
            BranchListMode, DiffMode, JsonConfigListMode, JsonLogMode, JsonLogSpec, JsonTagsMode,
            LargeFileFetchSpec, LargeFilePruneSpec, LargeFileStatusSpec, RepoAddSpec,
            RepoAuditSpec, RepoCheckoutSpec, RepoCloneSpec, RepoDiffSpec, RepoDiffTarget,
            RepoExportSpec, RepoInitSpec, RepoRemoveSpec, RepoResolveCellSpec, RepoResolveRowSpec,
            RepoResolveSpec, RepoRestoreSpec, RepoRowPageSpec, RepoTextContentSpec, ResolveSide,
            StorageGcSpec,
        },
        sqlite_worktree::{
            physical_sqlite_file_matches_state, prepare_cached_physical_sqlite_file_state,
        },
    },
    session::{RepoRuntimeRegistry, RepositorySessionContext},
};

/// Cloning may materialize every remote path; never merge that checkout into
/// existing user files. Hosts can use this read-only check before publication.
pub fn validate_clone_destination(worktree: &Path) -> Result<(), ErrCtx> {
    match std::fs::symlink_metadata(worktree) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(metadata) if !metadata.is_dir() => Err(ErrCtx::InvalidCommand(
            "clone destination must be an empty directory or an absent path".into(),
        )),
        Ok(_) => {
            if let Some(entry) = std::fs::read_dir(worktree)?.next() {
                entry?;
                return Err(ErrCtx::InvalidCommand(
                    "clone destination must be an empty directory or an absent path".into(),
                ));
            }
            Ok(())
        }
    }
}

/// A parsed, type-checked repository control-plane command.
///
/// Parsing is kept at the adapter boundary. Once constructed, command execution carries a typed
/// command through the service layer.
pub struct RepositoryCommand {
    command: GraftCommand,
    json: bool,
}

/// A side from the three-way index selected by an SDK conflict resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepositoryResolveSide {
    Ours,
    Theirs,
}

impl From<RepositoryResolveSide> for ResolveSide {
    fn from(side: RepositoryResolveSide) -> Self {
        match side {
            RepositoryResolveSide::Ours => Self::Ours,
            RepositoryResolveSide::Theirs => Self::Theirs,
        }
    }
}

fn parse_json_row_identity(
    identity: &serde_json::Value,
) -> Result<crate::row_level_diff::RowIdentity, ErrCtx> {
    let encoded = serde_json::to_string(identity)
        .map_err(|e| ErrCtx::InvalidCommand(e.to_string().into()))?;
    parse_row_identity(&encoded)
}

#[cfg(all(feature = "e2ee", not(target_arch = "wasm32")))]
fn encryption_err(err: graft::e2ee::EncryptionError) -> ErrCtx {
    graft::repo::RepoErr::from(graft::remote::RemoteErr::from(err)).into()
}

/// A stable `SQLite` row identity accepted by the repository merge driver.
#[derive(Debug, Clone, PartialEq)]
pub struct RepositoryResolveRow {
    pub table: String,
    pub identity: serde_json::Value,
}

pub use crate::pragma::spec::DiffMode as RepositoryDiffMode;

/// Typed diff options for embedders (eliminating PRAGMA string construction/parsing).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepositoryDiffOptions {
    pub mode: Option<RepositoryDiffMode>,
    pub staged: bool,
    pub root: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub path: Option<String>,
    pub table: Option<String>,
    pub row_limit: Option<usize>,
    pub row_after: Option<String>,
}

/// Typed conflict resolution input for embedders.
#[derive(Debug, Clone, PartialEq)]
pub struct RepositoryResolveOptions {
    pub side: RepositoryResolveSide,
    pub path: Option<PathBuf>,
    pub row: Option<RepositoryResolveRow>,
}

/// Typed whole-table row-conflict selection for embedders.
#[derive(Debug, Clone, PartialEq)]
pub struct RepositoryResolveTableOptions {
    pub side: RepositoryResolveSide,
    pub path: PathBuf,
    pub table: String,
}

/// Typed field-level row-conflict selection for embedders.
#[derive(Debug, Clone, PartialEq)]
pub struct RepositoryResolveCellOptions {
    pub side: RepositoryResolveSide,
    pub path: PathBuf,
    pub table: String,
    pub identity: serde_json::Value,
    pub column: String,
}

/// Immutable `SQLite` capture produced without changing refs, index, or worktree files.
#[derive(Debug, Clone)]
pub struct RepositorySqliteCapture {
    pub state: CommitFileState,
    pub content_fingerprint: String,
    pub sha256: String,
    pub bytes: u64,
    pub changed_pages: usize,
    pub page_hash_cache_hit: bool,
    pub delta: Option<RepositorySqliteDelta>,
}

/// Portable fixed-page delta between two immutable `SQLite` captures.
#[derive(Debug, Clone)]
pub struct RepositorySqliteDelta {
    pub output: PathBuf,
    pub bytes: u64,
    pub changed_pages: usize,
    pub base_content_fingerprint: String,
    pub base_sha256: String,
    pub target_sha256: String,
}

fn write_sqlite_page_delta(
    runtime: &graft::rt::runtime::Runtime,
    base: &CommitFileState,
    target: &CommitFileState,
    output: &Path,
    base_sha256: [u8; 32],
    target_sha256: [u8; 32],
) -> Result<RepositorySqliteDelta, ErrCtx> {
    let base_snapshot = base.snapshot.to_snapshot();
    let target_snapshot = target.snapshot.to_snapshot();
    let base_reader = runtime.snapshot_reader(base_snapshot.clone());
    let target_reader = runtime.snapshot_reader(target_snapshot);
    let candidates = base_reader
        .changed_page_candidates(&target_reader)?
        .into_iter()
        .collect();
    let metadata = write_delta_from_readers(
        &base_reader,
        &target_reader,
        output,
        base_sha256,
        target_sha256,
        Some(candidates),
    )?;
    Ok(RepositorySqliteDelta {
        output: output.to_path_buf(),
        bytes: metadata.delta_bytes,
        changed_pages: metadata.changed_pages as usize,
        base_content_fingerprint: format!(
            "graft-sqlite-v1:{}",
            runtime.snapshot_checksum(&base_snapshot)?
        ),
        base_sha256: metadata.base_sha256,
        target_sha256: metadata.target_sha256,
    })
}

/// The worktree effect of one structured conflict resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryResolveOutcome {
    pub path: String,
    pub materialized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositorySemanticMergeSeed {
    pub applied_sql: bool,
    pub managed_conflicts: usize,
}

/// The effective, versioned merge policy observed by an embedded repository session.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RepositoryMergePolicy {
    pub version: u32,
    pub token: String,
    pub active_merge: bool,
    pub policy: graft::repo::MergeConfig,
}

macro_rules! simple_cmds {
    ($(
        $(#[$meta:meta])*
        $vis:vis fn $fn_name:ident($($arg:ident : $ty:ty),* $(,)?) => $variant:ident $({ $($field:ident $(: $val:expr)?),* })?;
    )*) => {
        $(
            $(#[$meta])*
            $vis fn $fn_name($($arg: $ty),*) -> Self {
                Self::new(GraftCommand::$variant $({ $($field $(: $val)?),* })?)
            }
        )*
    };
}

impl RepositoryCommand {
    fn new(command: GraftCommand) -> Self {
        Self { command, json: true }
    }

    pub fn with_json(mut self, json: bool) -> Self {
        self.json = json;
        self
    }

    pub(crate) fn eval_with(
        self,
        runtime: &graft::rt::runtime::Runtime,
        file: &mut RepositorySessionContext,
    ) -> Result<Option<String>, ErrCtx> {
        self.command.eval(self.json, runtime, file)
    }

    simple_cmds! {
        pub fn remote_add_with_config(name: String, config: RemoteConfig) => RemoteAdd { name, config };
        pub fn merge(revision: impl Into<String>) => Merge { rev: revision.into() };
        pub fn init() => RepoInit { spec: RepoInitSpec { worktree: None } };
        pub fn status(kind: Option<graft::repo::RepoTrackedPathKind>) => Status { spec: StatusSpec { kind } };
        pub fn remove_cli(cached: bool, path: Option<PathBuf>) => Remove { spec: RepoRemoveSpec { path, cached } };
        pub fn commit(message: impl Into<String>) => Commit { message: message.into() };
        pub fn log(limit: Option<usize>, after: Option<String>) => Log { spec: JsonLogSpec { mode: JsonLogMode::WithStatus, limit, after } };
        pub fn export(source: Option<String>, output: PathBuf, path: Option<PathBuf>) => Export { spec: RepoExportSpec { source, path, output } };
        pub fn reset(rev: String, mode: graft::repo::ResetMode) => Reset { rev, mode };
        pub fn show(target: String) => Show { target };
        pub fn branch_create(name: String, start_point: Option<String>) => BranchCreate { name, start_point };
        pub fn branch_delete(name: String, force: bool) => BranchDelete { name, force };
        pub fn branch_rename(old: Option<String>, new: String, force: bool) => BranchRename { old, new, force };
        pub fn branch_unset_upstream(branch: Option<String>) => BranchUnsetUpstream { branch };
        pub fn branch_upstream(branch: Option<String>, remote: impl Into<String>, remote_branch: impl Into<String>) => BranchUpstream { branch, remote: remote.into(), remote_branch: remote_branch.into() };
        pub fn tag_create(name: String, target: Option<String>, message: Option<String>) => TagCreate { name, target, message };
        pub fn tag_delete(name: String) => TagDelete { name };
        pub fn switch_branch(name: String, force: bool) => SwitchBranch { name, force };
        pub fn switch_create(name: String, start_point: Option<String>, force: bool) => SwitchCreate { name, start_point, force };
        pub fn remotes() => Remotes;
        pub fn remote_remove(name: impl Into<String>) => RemoteRemove { name: name.into() };
        pub fn remote_rename(old: String, new: String) => RemoteRename { old, new };
        pub fn remote_get_url(name: String) => RemoteGetUrl { name };
        pub fn remote_prune(name: String) => RemotePrune { name };
        pub fn ls_remote(name: String) => LsRemote { name };
        pub fn audit(repair: bool, remote: Option<String>) => RepoAudit { spec: RepoAuditSpec { repair, remote } };
        pub fn gc(dry_run: bool) => StorageGc { spec: StorageGcSpec { dry_run } };
        pub fn ls_files(stage: bool, details: bool, others: bool, kind: Option<graft::repo::RepoTrackedPathKind>) => LsFiles { spec: LsFilesSpec { stage, details, others, kind } };
        pub fn payload_fetch(remote: Option<String>, rev: Option<String>) => LargeFileFetch { spec: LargeFileFetchSpec { remote, rev }, operation: "payload_fetch" };
        pub fn payload_status(rev: Option<String>) => LargeFileStatus { spec: LargeFileStatusSpec { rev }, operation: "payload_status" };
        pub fn payload_prune(dry_run: bool) => LargeFilePrune { spec: LargeFilePruneSpec { dry_run }, operation: "payload_prune" };
        pub fn config_get(key: String) => ConfigGet { key };
        pub fn config_set(key: String, value: String) => ConfigSet { key, value };
        pub fn config_unset(key: String) => ConfigUnset { key };
        pub fn conflicts() => Conflicts;
        pub fn unresolve(path: PathBuf) => UnresolveConflict { path };
        pub fn record_merge_path_resolution(path: PathBuf, resolution: &'static str) => RecordMergePathResolution { path, resolution };
        pub fn merge_continue(message: impl Into<String>) => MergeContinue { message: message.into(), validate_worktree: true };
        pub fn merge_continue_validated(message: impl Into<String>) => MergeContinue { message: message.into(), validate_worktree: false };
        pub fn merge_abort() => MergeAbort;
    }

    pub fn clone_with_config(config: RemoteConfig, branch: Option<String>) -> Self {
        Self::clone_with_named_config("origin".into(), config, branch)
    }

    pub fn clone_with_named_config(
        remote_name: String,
        config: RemoteConfig,
        branch: Option<String>,
    ) -> Self {
        Self::new(GraftCommand::RepoClone {
            spec: RepoCloneSpec {
                remote_name,
                config,
                branch,
                worktree: None,
            },
        })
    }

    pub fn status_json() -> Self {
        Self::status(None)
    }

    pub fn add_all() -> Self {
        Self::add_cli(true, false, None, None)
    }

    pub fn add_cli(
        all: bool,
        force: bool,
        kind: Option<graft::repo::RepoTrackedPathKind>,
        path: Option<PathBuf>,
    ) -> Self {
        Self::new(GraftCommand::Add {
            spec: RepoAddSpec {
                path,
                force,
                all,
                kind,
                with_status: false,
                expected_head: None,
            },
        })
    }

    pub fn remove_cached(path: PathBuf) -> Self {
        Self::remove_cli(true, Some(path))
    }

    pub fn restore(
        source: Option<String>,
        expected_head: Option<String>,
        require_clean: bool,
        path: PathBuf,
    ) -> Self {
        Self::restore_cli(
            source,
            expected_head,
            require_clean,
            false,
            false,
            None,
            Some(path),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn restore_cli(
        source: Option<String>,
        expected_head: Option<String>,
        require_clean: bool,
        staged: bool,
        all: bool,
        kind: Option<graft::repo::RepoTrackedPathKind>,
        path: Option<PathBuf>,
    ) -> Self {
        Self::new(GraftCommand::Restore {
            spec: RepoRestoreSpec {
                source,
                expected_head,
                require_clean,
                staged,
                all,
                kind,
                path,
            },
        })
    }

    pub fn checkout(rev: String, force: bool, path: Option<String>) -> Self {
        let spec = match path {
            Some(path) => RepoCheckoutSpec::Path { rev, path },
            None => RepoCheckoutSpec::Detach { rev, force },
        };
        Self::new(GraftCommand::RepoCheckout { spec })
    }

    pub fn branch_list(remote: bool, all: bool) -> Self {
        let mode = if all {
            BranchListMode::All
        } else if remote {
            BranchListMode::Remote
        } else {
            BranchListMode::Local
        };
        Self::new(GraftCommand::Branch { mode })
    }

    pub fn branch_upstream_ref(branch: Option<String>, upstream: &str) -> Result<Self, ErrCtx> {
        let (remote, remote_branch) = parse_upstream_ref(upstream)?;
        Ok(Self::branch_upstream(branch, remote, remote_branch))
    }

    pub fn tags(with_status: bool) -> Self {
        Self::new(GraftCommand::Tags {
            mode: if with_status {
                JsonTagsMode::WithStatus
            } else {
                JsonTagsMode::LegacyArray
            },
        })
    }

    pub fn config_list(with_status: bool) -> Self {
        Self::new(GraftCommand::ConfigList {
            mode: if with_status {
                JsonConfigListMode::WithStatus
            } else {
                JsonConfigListMode::LegacyArray
            },
        })
    }

    pub fn remote_add_url(name: impl Into<String>, url: &str) -> Result<Self, ErrCtx> {
        Ok(Self::remote_add_with_config(
            name.into(),
            parse_remote_config_uri(url.trim())?,
        ))
    }

    pub fn remote_set_url(name: impl Into<String>, url: &str) -> Result<Self, ErrCtx> {
        Ok(Self::new(GraftCommand::RemoteSetUrl {
            name: name.into(),
            config: parse_remote_config_uri(url.trim())?,
        }))
    }

    pub fn push(remote: Option<String>, branch: Option<String>) -> Self {
        Self::push_cli(remote, branch, false, false)
    }

    pub fn push_cli(
        remote: Option<String>,
        branch: Option<String>,
        all: bool,
        force: bool,
    ) -> Self {
        let (remote, branch, refspec) = split_remote_branch_or_refspec(remote, branch, all);
        Self::new(GraftCommand::Push { remote, branch, refspec, all, force })
    }

    pub fn fetch(remote: Option<String>, branch: Option<String>) -> Self {
        Self::fetch_cli(remote, branch, false)
    }

    pub fn fetch_cli(remote: Option<String>, branch: Option<String>, all: bool) -> Self {
        let (remote, branch, refspec) = split_remote_branch_or_refspec(remote, branch, all);
        Self::new(GraftCommand::Fetch { remote, branch, refspec, all })
    }

    pub fn pull(remote: Option<String>, branch: Option<String>) -> Self {
        Self::pull_cli(remote, branch, false)
    }

    pub fn pull_cli(remote: Option<String>, branch: Option<String>, all: bool) -> Self {
        let (remote, branch, refspec) = split_remote_branch_or_refspec(remote, branch, all);
        Self::new(GraftCommand::Pull { remote, branch, refspec, all })
    }

    pub fn clone_url(url: &str, branch: Option<String>) -> Result<Self, ErrCtx> {
        if branch.as_deref().is_some_and(str::is_empty) {
            return Err(ErrCtx::InvalidCommand(
                "branch name must not be empty".into(),
            ));
        }
        Ok(Self::clone_with_config(
            parse_remote_config_uri(url.trim())?,
            branch,
        ))
    }

    pub fn diff(options: RepositoryDiffOptions) -> Result<Self, ErrCtx> {
        Self::diff_with_kind_and_content(options, None, None)
    }

    pub fn diff_with_kind_and_content(
        options: RepositoryDiffOptions,
        kind: Option<graft::repo::RepoTrackedPathKind>,
        content_max_bytes: Option<u64>,
    ) -> Result<Self, ErrCtx> {
        let mode = options.mode.unwrap_or(DiffMode::Default);
        if options.table.is_some() && mode != DiffMode::Rows {
            return Err(ErrCtx::InvalidCommand(
                "diff --table requires --rows".into(),
            ));
        }
        if options.staged
            && (options.root.is_some() || options.from.is_some() || options.to.is_some())
        {
            return Err(ErrCtx::InvalidCommand(
                "staged diff cannot be combined with root/from/to revisions".into(),
            ));
        }
        if options.root.is_some() && (options.from.is_some() || options.to.is_some()) {
            return Err(ErrCtx::InvalidCommand(
                "root diff cannot be combined with from/to revisions".into(),
            ));
        }
        if options.from.is_none() && options.to.is_some() {
            return Err(ErrCtx::InvalidCommand(
                "diff `to` requires a `from` revision".into(),
            ));
        }
        let target = if options.staged {
            RepoDiffTarget::Staged { path: options.path }
        } else if let Some(to) = options.root {
            RepoDiffTarget::Root { to, path: options.path }
        } else if let Some(from) = options.from {
            match options.to {
                Some(to) => RepoDiffTarget::Revisions { from, to, path: options.path },
                None => RepoDiffTarget::RevisionToWorktree { rev: from, path: options.path },
            }
        } else {
            RepoDiffTarget::Worktree { path: options.path }
        };
        let row_page = options
            .row_limit
            .map(|limit| RepoRowPageSpec { limit, after: options.row_after });
        let content = content_max_bytes.map(|bytes| RepoTextContentSpec {
            max_bytes: graft::core::byte_unit::ByteUnit::from(bytes),
        });
        Ok(Self::new(GraftCommand::RepoDiff {
            spec: RepoDiffSpec {
                mode,
                kind,
                target,
                content,
                table: options.table,
                row_page,
            },
        }))
    }

    pub fn resolve(options: RepositoryResolveOptions) -> Result<Self, ErrCtx> {
        let side = options.side.into();
        let row = options
            .row
            .map(|row| {
                Ok::<RepoResolveRowSpec, ErrCtx>(RepoResolveRowSpec {
                    table: row.table,
                    identity: parse_json_row_identity(&row.identity)?,
                })
            })
            .transpose()?;
        Ok(Self::new(GraftCommand::Resolve {
            spec: RepoResolveSpec { side, path: options.path, row },
        }))
    }

    pub fn resolve_cli(
        ours: bool,
        theirs: bool,
        manual: bool,
        row: Option<(&str, &str)>,
        path: Option<PathBuf>,
    ) -> Result<Self, ErrCtx> {
        let side = match (ours, theirs, manual) {
            (true, false, false) => ResolveSide::Ours,
            (false, true, false) => ResolveSide::Theirs,
            (false, false, true) => ResolveSide::Manual,
            _ => {
                return Err(ErrCtx::InvalidCommand(
                    "resolve requires exactly one of --ours, --theirs, or --manual".into(),
                ));
            }
        };
        let row = row
            .map(|(table, identity)| {
                Ok::<RepoResolveRowSpec, ErrCtx>(RepoResolveRowSpec {
                    table: table.to_string(),
                    identity: parse_row_identity(identity)?,
                })
            })
            .transpose()?;
        Ok(Self::new(GraftCommand::Resolve {
            spec: RepoResolveSpec { side, path, row },
        }))
    }

    pub fn resolve_table(options: RepositoryResolveTableOptions) -> Self {
        Self::new(GraftCommand::ResolveTableConflict {
            path: options.path,
            table: options.table,
            side: options.side.into(),
        })
    }
}

/// Executes one repository command against the repository containing `target`.
///
/// The command is evaluated directly against a repository-scoped Graft runtime. `target` may be a
/// worktree database path or the repository's `.graft` directory for commands that operate on the
/// whole worktree.
pub fn execute_repository_command(
    target: &Path,
    command: RepositoryCommand,
) -> Result<Option<String>, ErrCtx> {
    let mut service = RepositoryCommandService::open(target)?;
    if let GraftCommand::StorageGc { spec } = &command.command {
        #[cfg(any(unix, windows))]
        let _mutation = service.mutation_guard()?;
        let report = crate::pragma::run_repo_storage_gc(&mut service.file, spec.dry_run)?;
        // Fjall retains obsolete blob files until the last runtime handle drops.
        // Keep the repository mutation guard through the final measurement.
        drop(service);
        return report.finish(command.json).map(Some);
    }
    service.execute(command)
}

/// Executes a repository command that is proven to read only atomic refs and immutable objects.
///
/// Unlike [`execute_repository_command`], this path does not construct a repository runtime or
/// open Fjall storage. It is therefore safe to use while another process owns the repository
/// storage lock. The command itself enforces the metadata-only allowlist.
pub fn execute_repository_metadata_command(
    target: &Path,
    command: RepositoryCommand,
) -> Result<Option<String>, ErrCtx> {
    let repo = discover_target_repository(target)
        .ok_or_else(|| ErrCtx::Repo(graft::repo::RepoErr::NotFound(target.to_path_buf())))?;
    command.command.eval_metadata(command.json, &repo)
}

/// Formats a previously proven exact status without opening the repository runtime.
///
/// The caller is responsible for validating that `status` still matches repository metadata,
/// index, ignore inputs, and worktree fingerprints. This boundary retains the canonical command
/// filtering and human/JSON output shapes while avoiding a second Fjall owner.
pub fn execute_repository_persisted_status_command(
    target: &Path,
    command: RepositoryCommand,
    status: RepoStatus,
) -> Result<Option<String>, ErrCtx> {
    let repo = discover_target_repository(target)
        .ok_or_else(|| ErrCtx::Repo(graft::repo::RepoErr::NotFound(target.to_path_buf())))?;
    command
        .command
        .eval_persisted_status(command.json, &repo, status)
}

/// A long-lived repository command service.
///
/// Opening retains the repository-scoped runtime and its local storage lock until this value is
/// dropped. Callers must serialize [`Self::execute`] within one service; separate services for
/// separate repositories may execute concurrently.
pub struct RepositoryCommandService {
    file: RepositorySessionContext,
    credentials: RemoteCredentials,
}

impl RepositoryCommandService {
    /// Opens a service with the legacy CLI environment credential policy.
    pub fn open(target: &Path) -> Result<Self, ErrCtx> {
        Self::open_with_credentials(target, RemoteCredentials::environment())
    }

    /// Opens a service with an explicit credential policy supplied by an embedder.
    pub fn open_with_credentials(
        target: &Path,
        credentials: RemoteCredentials,
    ) -> Result<Self, ErrCtx> {
        Self::open_with_credentials_and_identity(target, credentials, None)
    }

    /// Opens a service with explicit credentials and an in-memory user identity override.
    pub fn open_with_credentials_and_identity(
        target: &Path,
        credentials: RemoteCredentials,
        user_identity: Option<UserConfig>,
    ) -> Result<Self, ErrCtx> {
        if let Some(user_identity) = &user_identity {
            user_identity.validate()?;
        }
        let repo = discover_target_repository(target).map(|repo| {
            repo.with_remote_credentials(credentials.clone())
                .with_user_identity(user_identity.clone())
        });
        #[cfg(any(unix, windows))]
        let _mutation = repo.as_ref().map(Repository::mutation_guard).transpose()?;
        let (runtime, runtimes) = match &repo {
            Some(repo) => {
                let runtime = setup_graft_lazy(GraftConfig {
                    remote: RemoteConfig::Memory,
                    data_dir: repo.store_dir(),
                    autosync: None,
                })?;
                let runtimes = Arc::new(RepoRuntimeRegistry::new_with_repo(
                    runtime.clone(),
                    repo.graft_dir().to_path_buf(),
                ));
                (runtime, runtimes)
            }
            None => {
                let base_runtime = setup_graft_temporary_lazy(RemoteConfig::Memory, None)?;
                let runtimes = Arc::new(RepoRuntimeRegistry::new(base_runtime.clone()));
                (base_runtime, runtimes)
            }
        };
        let session_path = repo.as_ref().map_or_else(
            || target.to_path_buf(),
            |repo| repo.graft_dir().to_path_buf(),
        );
        let repository_database = repo
            .as_ref()
            .filter(|repo| target != repo.graft_dir() && !target.is_dir())
            .map(|_| target.to_path_buf());
        let mut file = RepositorySessionContext::new(
            runtime,
            session_path.to_string_lossy().into_owned(),
            repository_database,
            repo,
            runtimes,
            user_identity,
        )?;
        file.set_remote_credentials(credentials.clone());
        Ok(Self { file, credentials })
    }

    /// Executes one parsed repository command against the retained runtime.
    pub fn execute(&mut self, command: RepositoryCommand) -> Result<Option<String>, ErrCtx> {
        #[cfg(any(unix, windows))]
        let _mutation = self.mutation_guard()?;
        let runtime = self.file.runtime().clone();
        command.command.eval(command.json, &runtime, &mut self.file)
    }

    /// Computes JSON diffs for a batch of normalized repository-relative paths in one pass.
    pub fn diff_paths_batch(
        &mut self,
        paths: &[String],
        options: &RepositoryDiffOptions,
    ) -> Result<Vec<(String, serde_json::Value)>, ErrCtx> {
        #[cfg(any(unix, windows))]
        let _mutation = self.mutation_guard()?;
        let runtime = self.file.runtime().clone();
        run_repo_diff_paths_batch(&runtime, &mut self.file, paths, options)
    }

    /// Stages a batch of normalized repository-relative paths in one repository transaction.
    pub fn stage_paths_batch(
        &mut self,
        paths: &[String],
        expected_head: Option<&str>,
        force: bool,
    ) -> Result<Vec<(String, serde_json::Value)>, ErrCtx> {
        #[cfg(any(unix, windows))]
        let _mutation = self.mutation_guard()?;
        let runtime = self.file.runtime().clone();
        run_repo_add_paths_batch(&runtime, &mut self.file, paths, expected_head, force)
    }

    /// Restores a batch of normalized repository-relative paths in one repository operation.
    pub fn restore_paths_batch(
        &mut self,
        paths: &[String],
        source: Option<&str>,
        expected_head: Option<&str>,
        require_clean: bool,
    ) -> Result<Vec<(String, serde_json::Value)>, ErrCtx> {
        #[cfg(any(unix, windows))]
        let _mutation = self.mutation_guard()?;
        let runtime = self.file.runtime().clone();
        restore_repo_paths_batch(
            &runtime,
            &mut self.file,
            paths,
            source,
            expected_head,
            require_clean,
        )
    }

    /// Native operation gate shared by typed commands and embedded SDK methods.
    /// An absent repository has no committed history to fence; initialization
    /// claims its metadata directory before its first persistent mutation.
    #[cfg(any(unix, windows))]
    pub fn mutation_guard(&self) -> Result<Option<graft::repo::RepositoryMutationGuard>, ErrCtx> {
        self.file
            .repo
            .as_ref()
            .map(Repository::mutation_guard)
            .transpose()
            .map_err(Into::into)
    }

    /// Returns the repository retained by this service, discovering it after `init` when needed.
    pub fn repository(&mut self) -> Result<Repository, ErrCtx> {
        repo_for_file(&mut self.file)
    }

    /// Publish a pinned initialization source using the retained snapshot runtime.
    #[cfg(all(feature = "e2ee", not(target_arch = "wasm32")))]
    pub fn push_initialization_intent(
        &mut self,
        remote: &str,
        intent: &graft::e2ee::InitializationIntent,
    ) -> Result<graft::repo::PushOutcome, ErrCtx> {
        #[cfg(any(unix, windows))]
        let _mutation = self.mutation_guard()?;
        let repo = self.repository()?;
        if repo.branch_target(intent.branch())?.as_deref() != Some(intent.commit()) {
            return Err(encryption_err(
                graft::e2ee::EncryptionError::StaleObservation,
            ));
        }
        let observed = repo.observe_remote_branch_head(remote, intent.branch())?;
        if repo.branch_target(intent.branch())?.as_deref() != Some(intent.commit())
            || observed.head().is_some_and(|head| head != intent.commit())
        {
            return Err(encryption_err(
                graft::e2ee::EncryptionError::StaleObservation,
            ));
        }
        let runtime = self.file.runtime().clone();
        let store = Arc::new(observed.remote_store().clone().for_initialization(intent));
        let snapshots = crate::pragma::repo_snapshot::prepare_repo_branch_snapshot_push(
            &runtime,
            &repo,
            remote,
            intent.branch(),
            observed.head(),
            store,
        )?;
        Ok(
            repo.push_initialization_intent_with_observed_head_and_snapshots(
                remote, intent, observed, snapshots,
            )?,
        )
    }

    /// Verify local migration file payloads and actual storage pages. Never hydrate
    /// from a remote or replace physical databases; cached hashes are insufficient.
    #[cfg(all(feature = "e2ee", not(target_arch = "wasm32")))]
    pub fn verify_migration_source_dependencies(
        &mut self,
        plan: &graft::repo::MigrationSourcePlan,
        budget: graft::repo::MigrationVerificationBudget,
    ) -> Result<graft::repo::MigrationDependencyVerification, ErrCtx> {
        #[cfg(any(unix, windows))]
        let _mutation = self.mutation_guard()?;
        use graft::core::lsn::LSNRangeExt;
        let repo = self.repository()?;
        let payload_bytes =
            repo.verify_migration_file_dependencies(plan, budget.max_payload_bytes)?;
        let runtime = self.file.runtime().clone();
        let mut expected = std::collections::BTreeMap::new();
        for snapshot in plan.snapshots().values() {
            graft::repo::cancellation_checkpoint()?;
            if let Some(head) = snapshot.ranges.first() {
                let commit = runtime.get_commit(&head.log, head.end)?.ok_or_else(|| {
                    ErrCtx::InvalidCommand(
                        "migration snapshot references missing local head commit".into(),
                    )
                })?;
                if commit.page_count() != snapshot.page_count {
                    return Err(ErrCtx::InvalidCommand(
                        "migration snapshot page count disagrees with local storage".into(),
                    ));
                }
            } else if !snapshot.page_count.is_empty() {
                return Err(ErrCtx::InvalidCommand(
                    "migration snapshot has pages without storage ranges".into(),
                ));
            }
            for range in &snapshot.ranges {
                let mut commits = range.commits.iter();
                for lsn in (range.start..=range.end).iter() {
                    graft::repo::cancellation_checkpoint()?;
                    let commit = commits
                        .next()
                        .filter(|commit| commit.lsn == lsn)
                        .ok_or_else(|| {
                            ErrCtx::InvalidCommand(
                                "migration snapshot lacks exact storage commit identities".into(),
                            )
                        })?;
                    let key = (range.log.clone(), lsn);
                    if let Some(previous) = expected.get(&key) {
                        if previous != &commit.commit_hash {
                            return Err(ErrCtx::InvalidCommand(
                                "migration snapshots disagree on storage commit identity".into(),
                            ));
                        }
                    } else {
                        if expected.len() >= budget.max_storage_commits {
                            return Err(encryption_err(graft::e2ee::EncryptionError::TooLarge));
                        }
                        expected.insert(key, commit.commit_hash.clone());
                    }
                }
                if commits.next().is_some() {
                    return Err(ErrCtx::InvalidCommand(
                        "migration snapshot has extra storage commit identities".into(),
                    ));
                }
            }
        }
        let mut pages = 0u64;
        for ((log, lsn), hash) in &expected {
            graft::repo::cancellation_checkpoint()?;
            let commit = runtime.get_commit(log, *lsn)?.ok_or_else(|| {
                ErrCtx::InvalidCommand(
                    "migration snapshot references missing local storage commit".into(),
                )
            })?;
            pages = pages
                .checked_add(
                    commit
                        .segment_idx()
                        .map_or(0, |index| u64::from(index.page_count().to_u32())),
                )
                .filter(|pages| *pages <= budget.max_storage_pages)
                .ok_or_else(|| encryption_err(graft::e2ee::EncryptionError::TooLarge))?;
            if runtime.recompute_commit_hash(log, *lsn)?.as_ref() != Some(hash) {
                return Err(ErrCtx::InvalidCommand(
                    "migration storage content does not match its authoritative identity".into(),
                ));
            }
        }
        repo.validate_migration_source_plan(plan)?;
        Ok(graft::repo::MigrationDependencyVerification {
            payloads: plan.external_payloads().len(),
            payload_bytes,
            snapshots: plan.snapshots().len(),
            storage_commits: expected.len(),
            storage_pages: pages,
        })
    }

    /// Publish all frozen historical storage commits in bounded page batches.
    /// Does not publish repository refs/objects/files or advance migration stages.
    #[cfg(all(feature = "e2ee", any(unix, windows)))]
    pub fn publish_migration_storage_dependencies(
        &mut self,
        plan: &graft::repo::MigrationSourcePlan,
        remote: Arc<graft::remote::Remote>,
        budget: graft::repo::MigrationVerificationBudget,
        max_batch_pages: u64,
    ) -> Result<graft::repo::MigrationDependencyVerification, ErrCtx> {
        #[cfg(any(unix, windows))]
        let _mutation = self.mutation_guard()?;
        remote.with_encrypted_operation(|| {
            if max_batch_pages == 0 {
                return Err(encryption_err(graft::e2ee::EncryptionError::TooLarge));
            }
            let verified = self.verify_migration_source_dependencies(plan, budget)?;
            let repo = self.repository()?;
            let runtime = self.file.runtime().clone();
            let mut commits = std::collections::BTreeMap::new();
            for snapshot in plan.snapshots().values() {
                for range in &snapshot.ranges {
                    for commit in &range.commits {
                        graft::repo::cancellation_checkpoint()?;
                        commits.insert((range.log.clone(), commit.lsn), commit.commit_hash.clone());
                    }
                }
            }
            // Preflight every individual commit before any remote negotiation.
            let mut batches = Vec::new();
            let mut batch = Vec::new();
            let mut pages = 0u64;
            for ((log, lsn), hash) in commits {
                graft::repo::cancellation_checkpoint()?;
                let commit = runtime.get_commit(&log, lsn)?.ok_or_else(|| {
                    ErrCtx::InvalidCommand("migration storage commit disappeared".into())
                })?;
                let count = commit
                    .segment_idx()
                    .map_or(0, |index| u64::from(index.page_count().to_u32()));
                if count > max_batch_pages {
                    return Err(encryption_err(graft::e2ee::EncryptionError::TooLarge));
                }
                if !batch.is_empty() && (batch.len() == 512 || count > max_batch_pages - pages) {
                    batches.push(std::mem::take(&mut batch));
                    pages = 0;
                }
                pages += count;
                batch.push((
                    graft::snapshot::Snapshot::new(log, lsn..=lsn, commit.page_count()),
                    hash,
                ));
            }
            if !batch.is_empty() {
                batches.push(batch);
            }
            repo.validate_migration_source_plan(plan)?;
            for batch in batches {
                for (snapshot, hash) in &batch {
                    graft::repo::cancellation_checkpoint()?;
                    let (log, lsn) = snapshot.head().ok_or_else(|| {
                        ErrCtx::InvalidCommand("migration storage batch is empty".into())
                    })?;
                    if runtime.recompute_commit_hash(log, lsn)?.as_ref() != Some(hash) {
                        return Err(ErrCtx::InvalidCommand(
                            "migration storage changed before publication".into(),
                        ));
                    }
                }
                runtime.snapshots_push_to(
                    batch.into_iter().map(|(snapshot, _)| snapshot).collect(),
                    remote.clone(),
                )?;
            }
            repo.validate_migration_source_plan(plan)?;
            Ok(verified)
        })
    }

    /// Publish all frozen dependencies without publishing refs or changing stages.
    #[cfg(all(feature = "e2ee", any(unix, windows)))]
    pub fn publish_migration_dependencies(
        &mut self,
        plan: &graft::repo::MigrationSourcePlan,
        remote: Arc<graft::remote::Remote>,
        budget: graft::repo::MigrationPublicationBudget,
    ) -> Result<graft::repo::MigrationDependencyPublication, ErrCtx> {
        #[cfg(any(unix, windows))]
        let _mutation = self.mutation_guard()?;
        remote.with_encrypted_operation(|| {
            if budget.max_pack_bytes == 0 || budget.max_storage_batch_pages == 0 {
                return Err(encryption_err(graft::e2ee::EncryptionError::TooLarge));
            }
            let verified = self.publish_migration_storage_dependencies(
                plan,
                remote.clone(),
                budget.verification,
                budget.max_storage_batch_pages,
            )?;
            let repo = self.repository()?;
            let payload_bytes = repo.publish_migration_file_dependencies(
                plan,
                &remote,
                budget.verification.max_payload_bytes,
            )?;
            if payload_bytes != verified.payload_bytes {
                return Err(ErrCtx::InvalidCommand(
                    "migration payload inventory changed".into(),
                ));
            }
            let repository_objects =
                repo.publish_migration_repository_objects(plan, &remote, budget.max_pack_bytes)?;
            repo.validate_migration_source_plan(plan)?;
            Ok(graft::repo::MigrationDependencyPublication { repository_objects, verified })
        })
    }

    /// Fetch a branch and hydrate its target snapshots before worktree application.
    /// Plan external files and `SQLite` segments together before downloading either.
    pub fn fetch_for_checkout(
        &mut self,
        remote: &str,
        branch: &str,
    ) -> Result<graft::repo::FetchOutcome, ErrCtx> {
        #[cfg(any(unix, windows))]
        let _mutation = self.mutation_guard()?;
        let repo = self.repository()?;
        let runtime = self.file.runtime().clone();
        let prepared = repo.prepare_fetch(remote, branch)?;
        let plan = repo.plan_revision_checkout(prepared.head())?;
        let current_files = repo.index_files().unwrap_or_default();
        let store = prepared.remote();
        let snapshots = plan
            .files
            .values()
            .map(|state| state.snapshot.to_snapshot())
            .collect::<Vec<_>>();
        let downloads = runtime.prepare_snapshot_download(&snapshots, store.clone())?;
        prepared.plan_download(&downloads.requests())?;
        runtime.execute_snapshot_download(downloads, store.clone())?;
        for (key, state) in &plan.files {
            if current_files.get(key) == Some(state)
                && runtime.snapshot_hydration_cached(&state.snapshot.to_snapshot())?
            {
                continue;
            }
            crate::pragma::repo_snapshot::hydrate_repo_file_state(
                &runtime,
                state,
                Some(store.clone()),
            )?;
        }
        Ok(prepared.finish()?)
    }

    fn with_repo_runtime<T>(
        &mut self,
        op: impl FnOnce(
            &graft::rt::runtime::Runtime,
            &mut RepositorySessionContext,
            &Repository,
        ) -> Result<T, ErrCtx>,
    ) -> Result<T, ErrCtx> {
        #[cfg(any(unix, windows))]
        let _mutation = self.mutation_guard()?;
        let runtime = self.file.runtime().clone();
        let repo = repo_for_file(&mut self.file)?;
        op(&runtime, &mut self.file, &repo)
    }

    /// Computes the repository status while retaining the service runtime.
    pub fn status(&mut self) -> Result<RepoStatus, ErrCtx> {
        self.with_repo_runtime(|rt, file, repo| repo_status_for_file(rt, file, repo))
    }

    /// Returns the effective policy, using the frozen snapshot while a merge is active.
    pub fn merge_policy(&mut self) -> Result<RepositoryMergePolicy, ErrCtx> {
        let repo = self.repository()?;
        if let Some((policy, token, version)) =
            crate::pragma::repo_conflicts::active_merge_policy(&repo)?
        {
            return Ok(RepositoryMergePolicy {
                version,
                token,
                active_merge: true,
                policy,
            });
        }
        let policy = repo.config()?.merge.effective();
        policy.validate()?;
        Ok(RepositoryMergePolicy {
            version: graft::repo::MERGE_POLICY_VERSION,
            token: policy.policy_token(),
            active_merge: false,
            policy,
        })
    }

    /// Applies one ours/theirs selection to a structured `SQLite` cell conflict.
    pub fn resolve_cell(
        &mut self,
        options: RepositoryResolveCellOptions,
    ) -> Result<RepositoryResolveOutcome, ErrCtx> {
        let side = options.side.into();
        let identity = parse_json_row_identity(&options.identity)?;
        let spec = RepoResolveCellSpec {
            table: options.table,
            identity,
            column: options.column,
        };
        let (path, materialized) = self.with_repo_runtime(|rt, file, repo| {
            resolve_repo_cell_conflict(rt, file, repo, &options.path, side, &spec)
        })?;
        Ok(RepositoryResolveOutcome { path, materialized })
    }

    /// Validates and stages the current physical `SQLite` file as the resolved merge result.
    pub fn stage_worktree_sqlite_result(&mut self, path: &Path) -> Result<String, ErrCtx> {
        self.with_repo_runtime(|rt, _, repo| stage_repo_worktree_sqlite_result(rt, repo, path))
    }

    /// Exports one immutable revision path to a standalone physical `SQLite` file.
    pub fn export_revision_sqlite_path(
        &mut self,
        revision: &str,
        path: &Path,
        output: &Path,
    ) -> Result<String, ErrCtx> {
        self.with_repo_runtime(|rt, file, repo| {
            export_repo_path(
                rt,
                file,
                repo,
                &RepoExportSpec {
                    source: Some(revision.to_string()),
                    path: Some(repo.worktree().join(path)),
                    output: output.to_path_buf(),
                },
            )
        })
    }

    /// Captures one physical `SQLite` worktree file into `Graft` storage and exports that exact
    /// immutable image. Supplying a prior capture allows unchanged pages to remain shared.
    pub fn capture_worktree_sqlite(
        &mut self,
        path: &Path,
        output: &Path,
        base: Option<&CommitFileState>,
        base_sha256: Option<&str>,
        delta_output: Option<&Path>,
    ) -> Result<RepositorySqliteCapture, ErrCtx> {
        self.with_repo_runtime(|runtime, _, repo| {
            let physical_path = repo.worktree().join(path);
            let key = repo.file_key(&physical_path)?;
            let (state, prepared) = prepare_cached_physical_sqlite_file_state(
                runtime,
                repo,
                &format!("sdk-capture:{key}"),
                &physical_path,
                base,
            )?;
            let target_sha256 = write_repo_file_state_to_new_path(runtime, &state, output)?;
            let sha256 = sha256_hex_bytes(&target_sha256);
            let content_fingerprint = format!(
                "graft-sqlite-v1:{}",
                runtime.snapshot_checksum(&state.snapshot.to_snapshot())?
            );
            let bytes = std::fs::metadata(output)?.len();
            let delta = match (base, delta_output) {
                (Some(base), Some(delta_output)) => {
                    (|| -> Result<RepositorySqliteDelta, ErrCtx> {
                        let base_hex = base_sha256.ok_or_else(|| {
                            ErrCtx::InvalidCommand(
                                "SQLite delta capture requires the base snapshot SHA-256".into(),
                            )
                        })?;
                        write_sqlite_page_delta(
                            runtime,
                            base,
                            &state,
                            delta_output,
                            parse_sha256_hex(base_hex)?,
                            target_sha256,
                        )
                    })()
                    .map(Some)
                    .inspect_err(|_| {
                        let _ = std::fs::remove_file(output);
                    })?
                }
                _ => None,
            };
            Ok(RepositorySqliteCapture {
                state,
                content_fingerprint,
                sha256,
                bytes,
                changed_pages: prepared.changed_page_count(),
                page_hash_cache_hit: prepared.page_hash_cache_hit(),
                delta,
            })
        })
    }

    /// Validates a provider-owned candidate, materializes it, and stages it as one merge result.
    pub fn stage_external_sqlite_result(
        &mut self,
        path: &Path,
        candidate_path: &Path,
    ) -> Result<String, ErrCtx> {
        self.with_repo_runtime(|rt, _, repo| {
            stage_repo_external_sqlite_result(rt, repo, path, candidate_path)
        })
    }

    /// Builds an Ours-derived private candidate containing every safe non-provider row change.
    pub fn normalize_merge_sqlite_inputs(
        &mut self,
        path: &Path,
        inputs: [&Path; 3],
    ) -> Result<String, ErrCtx> {
        self.with_repo_runtime(|rt, file, repo| {
            normalize_repo_sqlite_merge_inputs(rt, file, repo, path, inputs)
        })
    }

    pub fn merge_schema_normalized(&mut self, path: &Path) -> Result<bool, ErrCtx> {
        crate::pragma::repo_conflicts::merge_schema_normalized(&self.repository()?, path)
    }

    /// Builds an Ours-derived private candidate containing every safe non-provider row change.
    pub fn prepare_semantic_merge_seed(
        &mut self,
        path: &Path,
        candidate_path: &Path,
        managed_tables: &std::collections::BTreeSet<String>,
    ) -> Result<RepositorySemanticMergeSeed, ErrCtx> {
        let (applied_sql, managed_conflicts) = self.with_repo_runtime(|rt, file, repo| {
            prepare_repo_semantic_merge_seed(rt, file, repo, path, candidate_path, managed_tables)
        })?;
        Ok(RepositorySemanticMergeSeed { applied_sql, managed_conflicts })
    }

    /// Lists commit metadata without hydrating any commit trees or blobs.
    pub fn history_summaries(
        &mut self,
        limit: usize,
        after: Option<&str>,
    ) -> Result<RepoHistorySummaryPage, ErrCtx> {
        self.repository()?
            .history_summary_page(limit, after)
            .map_err(Into::into)
    }

    /// Hydrates the full details for one commit on demand.
    pub fn commit_details(&mut self, revision: &str) -> Result<CommitObject, ErrCtx> {
        let repo = self.repository()?;
        let id = repo.resolve_revision(revision)?;
        repo.read_commit(&id).map_err(Into::into)
    }

    /// Lazily hydrates one commit's first-parent path changes and returns a bounded page.
    pub fn commit_changed_paths(
        &mut self,
        revision: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<RepoCommitChangedPathsPage, ErrCtx> {
        self.repository()?
            .commit_changed_paths_page(revision, limit, after)
            .map_err(Into::into)
    }

    /// Compares a physical `SQLite` worktree file with its tracked snapshot.
    pub fn physical_sqlite_matches(
        &self,
        path: &Path,
        expected: &CommitFileState,
    ) -> Result<bool, ErrCtx> {
        physical_sqlite_file_matches_state(self.file.runtime(), path, expected)
    }

    /// Injects or rotates an HTTP bearer token without writing it to repository config.
    pub fn set_http_bearer_token(
        &self,
        remote_name: &str,
        token: String,
    ) -> Result<(), RemoteCredentialErr> {
        self.credentials.set_http_bearer_token(remote_name, token)
    }

    /// Clears an injected HTTP bearer token.
    pub fn clear_http_bearer_token(&self, remote_name: &str) -> Result<(), RemoteCredentialErr> {
        self.credentials.clear_http_bearer_token(remote_name)
    }

    /// Redacts all credentials held by this service from a diagnostic string.
    pub fn redact(&self, message: &str) -> String {
        self.credentials.redact(message)
    }
}

fn discover_target_repository(target: &Path) -> Option<Repository> {
    if target
        .file_name()
        .is_some_and(|name| name == graft::repo::GRAFT_DIR)
    {
        return target
            .parent()
            .and_then(|parent| Repository::discover(parent).ok());
    }
    Repository::discover_for_file(target).ok()
}
