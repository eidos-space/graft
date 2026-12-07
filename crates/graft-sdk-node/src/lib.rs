use std::{path::PathBuf, sync::Arc};

use graft_sdk::{
    AbortMergeOptions as CoreAbortMergeOptions,
    AcceptSemanticMergeResultOptions as CoreAcceptSemanticMergeResultOptions,
    ApplyMergeOptions as CoreApplyMergeOptions, CancellationToken,
    CaptureSqliteSnapshotOptions as CoreCaptureSqliteSnapshotOptions,
    CommitChangedPathsOptions as CoreCommitChangedPathsOptions,
    ContinueMergeOptions as CoreContinueMergeOptions,
    DiffMergeSqliteOptions as CoreDiffMergeSqliteOptions, DiffOptions as CoreDiffOptions,
    DiffPathsOptions as CoreDiffPathsOptions,
    ExportMergeSqliteVersionOptions as CoreExportMergeSqliteVersionOptions,
    IgnoredPathsOptions as CoreIgnoredPathsOptions, InventoryKind,
    InventoryOptions as CoreInventoryOptions,
    ListMergeConflictsOptions as CoreListMergeConflictsOptions,
    ListMergePathsOptions as CoreListMergePathsOptions, MergePathFilter as CoreMergePathFilter,
    MergePathResult as CoreMergePathResult, MergePolicyDocument as CoreMergePolicyDocument,
    MergeSqliteVersion as CoreMergeSqliteVersion, MergeVersion as CoreMergeVersion,
    NormalizeMergeSqliteInputsOptions as CoreNormalizeMergeSqliteInputsOptions,
    PlanMergeOptions as CorePlanMergeOptions,
    PrepareSemanticMergeOptions as CorePrepareSemanticMergeOptions,
    ReadMergeVersionOptions as CoreReadMergeVersionOptions,
    ReadPathContentOptions as CoreReadPathContentOptions,
    RecordPathMoveOptions as CoreRecordPathMoveOptions,
    RecordSemanticMergeConflictsOptions as CoreRecordSemanticMergeConflictsOptions,
    RemoteConfigureOptions as CoreRemoteConfigureOptions, RepositoryOperation,
    RepositorySession as CoreRepositorySession,
    RepositorySessionIdentity as CoreRepositorySessionIdentity,
    ResolveMergeCellOptions as CoreResolveMergeCellOptions,
    ResolveMergeRowOptions as CoreResolveMergeRowOptions,
    ResolveMergeTableOptions as CoreResolveMergeTableOptions, RestoreOptions as CoreRestoreOptions,
    RestorePathsOptions as CoreRestorePathsOptions, SdkError,
    SetMergePathResultOptions as CoreSetMergePathResultOptions,
    SetMergePolicyOptions as CoreSetMergePolicyOptions,
    SqliteDiffPathsOptions as CoreSqliteDiffPathsOptions, SqliteDiffResponse,
    StageMergeSqliteResultOptions as CoreStageMergeSqliteResultOptions,
    StagePathsOptions as CoreStagePathsOptions, TransferDirection as CoreTransferDirection,
    TransferProgress as CoreTransferProgress, TransferProgressReporter,
    UnresolveMergePathOptions as CoreUnresolveMergePathOptions,
    UntrackPathsOptions as CoreUntrackPathsOptions,
    WriteAndStageTextResultOptions as CoreWriteAndStageTextResultOptions,
};
use napi::{
    Env, Error, Result, Status, Task,
    bindgen_prelude::{AbortSignal, AsyncTask, FnArgs},
    threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode},
};
use napi_derive::napi;

#[cfg(feature = "e2ee")]
mod e2ee;

macro_rules! serialize_json {
    ($val:expr) => {
        serde_json::to_string(&$val).map_err(|e| Error::new(Status::GenericFailure, e.to_string()))
    };
}

macro_rules! to_json {
    ($res:expr) => {
        serialize_json!($res.map_err(napi_error)?)
    };
}

macro_rules! parse_json_arg {
    ($raw:expr, $msg:expr $(,)?) => {
        serde_json::from_str($raw)
            .map_err(|e| Error::new(Status::InvalidArg, format!("{}: {e}", $msg)))
    };
}

#[napi(object)]
pub struct PathHistoryOptions {
    pub path: String,
    pub limit: Option<u32>,
    pub max_commits: Option<u32>,
    pub max_bytes: Option<u32>,
    pub cursor: Option<String>,
}
#[napi(object)]
pub struct DiffOptions {
    pub rows: Option<bool>,
    pub staged: Option<bool>,
    pub root: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub path: Option<String>,
    pub table: Option<String>,
}
#[napi(object)]
pub struct RepositorySessionIdentity {
    pub name: String,
    pub email: String,
}
#[napi(object)]
pub struct DiffPathsOptions {
    pub paths: Vec<String>,
    pub rows: Option<bool>,
    pub root: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub table: Option<String>,
    pub limit: Option<u32>,
    pub after: Option<String>,
}
#[napi(object)]
pub struct SqliteDiffPathsOptions {
    pub paths: Vec<String>,
    pub mode: String,
    pub staged: Option<bool>,
    pub staged_fallback: Option<bool>,
    pub root: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub table: Option<String>,
    pub row_limit: Option<u32>,
    pub row_after: Option<String>,
    pub limit: Option<u32>,
    pub after: Option<String>,
}
#[napi(object)]
pub struct ReadPathContentOptions {
    pub path: String,
    pub revision: String,
    pub max_bytes: u32,
}
#[napi(object)]
pub struct CommitChangedPathsOptions {
    pub revision: String,
    pub limit: Option<u32>,
    pub after: Option<String>,
}
#[napi(object)]
pub struct RestoreOptions {
    pub source: Option<String>,
    pub expected_head: Option<String>,
    pub require_clean: Option<bool>,
    pub path: String,
}
#[napi(object)]
pub struct StagePathsOptions {
    pub paths: Vec<String>,
    pub expected_head: Option<String>,
    pub force: Option<bool>,
}
#[napi(object)]
pub struct CaptureSqliteSnapshotOptions {
    pub path: String,
    pub output: String,
    pub base_snapshot_token: Option<String>,
    pub delta_output: Option<String>,
}
#[napi(object)]
pub struct RecordPathMoveOptions {
    pub previous_path: String,
    pub path: String,
    pub expected_head: Option<String>,
}
#[napi(object)]
pub struct UntrackPathsOptions {
    pub paths: Vec<String>,
    pub expected_head: Option<String>,
}
#[napi(object)]
pub struct RestorePathsOptions {
    pub source: Option<String>,
    pub expected_head: Option<String>,
    pub require_clean: Option<bool>,
    pub paths: Vec<String>,
}
#[napi(object)]
pub struct InventoryOptions {
    pub kind: Option<String>,
    pub limit: Option<u32>,
    pub after: Option<String>,
}
#[napi(object)]
pub struct IgnoredPathsOptions {
    pub paths: Vec<String>,
}
#[napi(object)]
pub struct RemoteConfigureOptions {
    pub name: String,
    pub url: String,
    pub bearer_token: Option<String>,
    pub overwrite: Option<bool>,
    pub upstream_branch: Option<String>,
}
#[napi(object)]
pub struct CloneOptions {
    pub remote_url: String,
    pub branch: Option<String>,
    pub bearer_token: Option<String>,
}
#[napi(object)]
pub struct NodeTransferProgress {
    pub direction: String,
    pub transferred_bytes: f64,
    pub total_bytes: Option<f64>,
    pub total_is_final: bool,
}
#[napi(object)]
pub struct NodeSyncProgress {
    pub phase: String,
    pub request_id: Option<f64>,
    pub transfer: Option<NodeTransferProgress>,
}
#[napi(object)]
pub struct PlanMergeOptions {
    pub revision: String,
    pub expected_head: Option<String>,
}
#[napi(object)]
pub struct ApplyMergeOptions {
    pub revision: String,
    pub expected_head: Option<String>,
    pub plan_token: String,
}
#[napi(object)]
pub struct SetMergePolicyOptions {
    pub policy_json: String,
    pub expected_policy_token: String,
}
#[napi(object)]
pub struct ListMergePathsOptions {
    pub filter: String,
    pub limit: u32,
    pub after: Option<String>,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct ListMergeConflictsOptions {
    pub path: String,
    pub limit: u32,
    pub after: Option<String>,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct ReadMergeVersionOptions {
    pub path: String,
    pub version: String,
    pub max_bytes: u32,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct DiffMergeSqliteOptions {
    pub path: String,
    pub from: String,
    pub to: String,
    pub mode: String,
    pub table: Option<String>,
    pub row_limit: Option<u32>,
    pub row_after: Option<String>,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct ExportMergeSqliteVersionOptions {
    pub path: String,
    pub version: String,
    pub output: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct NormalizeMergeSqliteInputsOptions {
    pub path: String,
    pub base: String,
    pub ours: String,
    pub theirs: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct SetMergePathResultOptions {
    pub path: String,
    pub result: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct ResolveMergeRowOptions {
    pub path: String,
    pub table: String,
    pub identity: String,
    pub result: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct ResolveMergeCellOptions {
    pub path: String,
    pub table: String,
    pub identity: String,
    pub column: String,
    pub result: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct ResolveMergeTableOptions {
    pub path: String,
    pub table: String,
    pub result: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct UnresolveMergePathOptions {
    pub path: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct StageMergeSqliteResultOptions {
    pub path: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct PrepareSemanticMergeOptions {
    pub path: String,
    pub provider: String,
    pub managed_tables: Vec<String>,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct RecordSemanticMergeConflictsOptions {
    pub provider_token: String,
    pub conflicts_json: String,
    pub automatic_resolutions_json: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct AcceptSemanticMergeResultOptions {
    pub provider_token: String,
    pub validation_json: String,
    pub automatic_resolutions_json: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct WriteAndStageTextResultOptions {
    pub path: String,
    pub content: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct ContinueMergeOptions {
    pub message: String,
    pub expected_state_token: String,
}
#[napi(object)]
pub struct AbortMergeOptions {
    pub expected_state_token: String,
}

type SyncProgressCallback =
    ThreadsafeFunction<FnArgs<(NodeSyncProgress,)>, (), FnArgs<(NodeSyncProgress,)>, Status, false>;
type TransferProgressCallback = ThreadsafeFunction<
    FnArgs<(NodeTransferProgress,)>,
    (),
    FnArgs<(NodeTransferProgress,)>,
    Status,
    false,
>;
type TaskWork = Box<dyn FnOnce(&CoreRepositorySession) -> Result<String> + Send>;

pub struct JsonTask {
    session: Arc<CoreRepositorySession>,
    work: Option<TaskWork>,
    cancellation: CancellationToken,
    progress: Option<Arc<TransferProgressCallback>>,
    sync_progress: Option<Arc<SyncProgressCallback>>,
}

impl Task for JsonTask {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> Result<Self::Output> {
        let session = self.session.clone();
        let work = self
            .work
            .take()
            .ok_or_else(|| Error::new(Status::GenericFailure, "task already executed"))?;
        let cancellation = self.cancellation.clone();
        let progress = self.progress.clone();
        let sync_progress = self.sync_progress.clone();
        if progress.is_some() || sync_progress.is_some() {
            let mut reporter = TransferProgressReporter::new(move |event| {
                if let Some(progress) = &progress {
                    let _ = progress.call(
                        FnArgs::from((node_transfer_progress(event),)),
                        ThreadsafeFunctionCallMode::NonBlocking,
                    );
                }
            });
            if let Some(sync) = sync_progress {
                reporter = reporter.with_sync_callback(move |event| {
                    let phase = match event.phase {
                        graft_sdk::SyncPhase::Preparing => "preparing",
                        graft_sdk::SyncPhase::Uploading => "uploading",
                        graft_sdk::SyncPhase::Downloading => "downloading",
                        graft_sdk::SyncPhase::Verifying => "verifying",
                        graft_sdk::SyncPhase::Confirming => "confirming",
                        graft_sdk::SyncPhase::CompatibilityVerification => {
                            "compatibility_verification"
                        }
                        graft_sdk::SyncPhase::Applying => "applying",
                        graft_sdk::SyncPhase::Completed => "completed",
                        graft_sdk::SyncPhase::Failed => "failed",
                        graft_sdk::SyncPhase::Cancelled => "cancelled",
                    };
                    let _ = sync.call(
                        FnArgs::from((NodeSyncProgress {
                            phase: phase.into(),
                            request_id: event.request_id.map(|id| id as f64),
                            transfer: event.transfer.map(node_transfer_progress),
                        },)),
                        ThreadsafeFunctionCallMode::NonBlocking,
                    );
                });
            }
            reporter.phase(graft_sdk::SyncPhase::Preparing);
            let result = graft_sdk::with_transfer_progress(&reporter, || {
                graft_sdk::with_cancellation(&cancellation, || work(&session))
            });
            reporter.phase(if result.is_ok() {
                graft_sdk::SyncPhase::Completed
            } else if cancellation.is_cancelled() {
                graft_sdk::SyncPhase::Cancelled
            } else {
                graft_sdk::SyncPhase::Failed
            });
            return result;
        }
        graft_sdk::with_cancellation(&cancellation, || work(&session))
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

#[napi(js_name = "RepositorySession")]
pub struct NodeRepositorySession {
    session: Arc<CoreRepositorySession>,
}

#[cfg(all(feature = "e2ee", any(unix, windows)))]
#[napi]
impl NodeRepositorySession {
    #[napi]
    pub fn prepare_encrypted_migration(
        &self,
        env: Env,
        remote: &e2ee::NodeEncryptedRemoteSession,
        password: napi::bindgen_prelude::Buffer,
        options: e2ee::migration::PrepareEncryptedMigrationOptions,
    ) -> Result<napi::bindgen_prelude::AsyncBlock<String>> {
        e2ee::migration::run(
            env,
            self.session.clone(),
            remote,
            password,
            e2ee::migration::Action::Prepare(options),
        )
    }

    #[napi]
    pub fn resume_encrypted_migration(
        &self,
        env: Env,
        remote: &e2ee::NodeEncryptedRemoteSession,
        password: napi::bindgen_prelude::Buffer,
    ) -> Result<napi::bindgen_prelude::AsyncBlock<String>> {
        e2ee::migration::run(
            env,
            self.session.clone(),
            remote,
            password,
            e2ee::migration::Action::Resume,
        )
    }

    #[napi]
    pub fn verify_encrypted_migration(
        &self,
        env: Env,
        remote: &e2ee::NodeEncryptedRemoteSession,
        password: napi::bindgen_prelude::Buffer,
        options: e2ee::migration::VerifyEncryptedMigrationOptions,
    ) -> Result<napi::bindgen_prelude::AsyncBlock<String>> {
        e2ee::migration::run(
            env,
            self.session.clone(),
            remote,
            password,
            e2ee::migration::Action::Verify(options),
        )
    }

    #[napi]
    pub fn cutover_encrypted_migration(
        &self,
        env: Env,
        remote: &e2ee::NodeEncryptedRemoteSession,
        password: napi::bindgen_prelude::Buffer,
        options: e2ee::migration::VerifyEncryptedMigrationOptions,
    ) -> Result<napi::bindgen_prelude::AsyncBlock<String>> {
        e2ee::migration::run(
            env,
            self.session.clone(),
            remote,
            password,
            e2ee::migration::Action::Cutover(options),
        )
    }
}

#[cfg(feature = "e2ee")]
#[napi]
impl NodeRepositorySession {
    #[napi(factory)]
    pub fn with_encrypted_remote(
        target: String,
        remote: &e2ee::NodeEncryptedRemoteSession,
        identity: Option<RepositorySessionIdentity>,
    ) -> Result<Self> {
        let session = Arc::new(CoreRepositorySession::new_with_remote_credentials(
            target,
            identity.map(|i| CoreRepositorySessionIdentity { name: i.name, email: i.email }),
            remote.credentials.clone(),
        ));
        session
            .validate_encrypted_host_directories(&remote.host_directories)
            .map_err(e2ee::secret_error)?;
        Ok(Self { session })
    }

    #[napi]
    pub fn add_encrypted_remote(
        &self,
        remote: &e2ee::NodeEncryptedRemoteSession,
        signal: Option<AbortSignal>,
    ) -> Result<AsyncTask<JsonTask>> {
        self.session
            .validate_encrypted_host_directories(&remote.host_directories)
            .map_err(e2ee::secret_error)?;
        let (name, config) = (remote.remote_name.clone(), remote.config.clone());
        Ok(json_task(self, signal, move |s| {
            to_json!(s.add_remote_with_config(&name, config))
        }))
    }

    #[napi]
    pub fn push_initial_branch(
        &self,
        remote: &e2ee::NodeEncryptedRemoteSession,
        branch: Option<String>,
        verification_directory: Option<String>,
        signal: Option<AbortSignal>,
        progress: Option<TransferProgressCallback>,
        sync_progress: Option<SyncProgressCallback>,
    ) -> Result<AsyncTask<JsonTask>> {
        self.session
            .validate_encrypted_host_directories(&remote.host_directories)
            .map_err(e2ee::secret_error)?;
        if let Some(directory) = &verification_directory {
            e2ee::validate_verification_directory(
                &self.session,
                &remote.host_directories,
                directory,
            )?;
        }
        let context = remote.initial_branch_context()?;
        Ok(json_task_sync(
            self,
            signal,
            progress,
            sync_progress,
            move |s| {
                serialize_json!(&e2ee::push_initial_branch(
                    s,
                    &context,
                    branch.as_deref(),
                    verification_directory.as_deref(),
                )?)
            },
        ))
    }

    #[napi]
    pub fn clone_encrypted_remote(
        &self,
        remote: &e2ee::NodeEncryptedRemoteSession,
        branch: Option<String>,
        signal: Option<AbortSignal>,
        progress: Option<TransferProgressCallback>,
        sync_progress: Option<SyncProgressCallback>,
    ) -> Result<AsyncTask<JsonTask>> {
        self.session
            .validate_encrypted_host_directories(&remote.host_directories)
            .map_err(e2ee::secret_error)?;
        let (name, config) = (remote.remote_name.clone(), remote.config.clone());
        Ok(json_task_sync(
            self,
            signal,
            progress,
            sync_progress,
            move |s| {
                to_json!(s.clone_repository_with_named_config(&name, config, branch.as_deref()))
            },
        ))
    }
}

macro_rules! napi_json_methods {
    ($(
        $([js = $js:literal])?
        $fn_name:ident($($arg:ident : $ty:ty),* $(,)?) => |$s:ident| $body:expr;
    )*) => {
        #[napi]
        impl NodeRepositorySession {
            $(
                #[napi($(js_name = $js)?)]
                pub fn $fn_name(
                    &self,
                    $($arg: $ty,)*
                    signal: Option<AbortSignal>,
                ) -> AsyncTask<JsonTask> {
                    json_task(self, signal, move |$s| to_json!($body))
                }
            )*
        }
    };
}

macro_rules! napi_json_result_methods {
    ($(
        $([js = $js:literal])?
        $fn_name:ident($($arg:ident : $ty:ty),* $(,)?) => $prep:block => |$s:ident, $opts:ident| $body:expr;
    )*) => {
        #[napi]
        impl NodeRepositorySession {
            $(
                #[napi($(js_name = $js)?)]
                pub fn $fn_name(
                    &self,
                    $($arg: $ty,)*
                    signal: Option<AbortSignal>,
                ) -> Result<AsyncTask<JsonTask>> {
                    let $opts = $prep;
                    Ok(json_task(self, signal, move |$s| to_json!($body)))
                }
            )*
        }
    };
}

macro_rules! napi_sync_methods {
    ($(
        $([js = $js:literal])?
        $fn_name:ident($($arg:ident : $ty:ty),* $(,)?) => |$s:ident| $body:expr;
    )*) => {
        #[napi]
        impl NodeRepositorySession {
            $(
                #[napi($(js_name = $js)?)]
                pub fn $fn_name(
                    &self,
                    $($arg: $ty,)*
                    signal: Option<AbortSignal>,
                    progress: Option<TransferProgressCallback>,
                    sync_progress: Option<SyncProgressCallback>,
                ) -> AsyncTask<JsonTask> {
                    json_task_sync(self, signal, progress, sync_progress, move |$s| to_json!($body))
                }
            )*
        }
    };
}

napi_json_methods! {
    init() => |s| s.init();
    status() => |s| s.status();
    status_incremental() => |s| s.status_incremental();
    repository_metadata() => |s| s.repository_metadata();
    list_remotes() => |s| s.list_remotes();
    [js = "configGet"] config_get(key: String) => |s| s.config_get(&key);
    [js = "configList"] config_list() => |s| s.config_list();
    [js = "configSet"] config_set(key: String, value: String) => |s| s.config_set(&key, &value);
    [js = "configUnset"] config_unset(key: String) => |s| s.config_unset(&key);
    add_all() => |s| s.add_all();
    commit(message: String) => |s| s.commit(&message);
    commit_details(revision: String) => |s| s.commit_details(&revision);
    remove_remote(name: String) => |s| s.remove_remote(&name);
    [js = "getMergePolicy"] get_merge_policy() => |s| s.get_merge_policy();
    [js = "getMergeStatus"] get_merge_status() => |s| s.get_merge_status();
    stage_paths(options: StagePathsOptions) => |s| s.stage_paths(&CoreStagePathsOptions {
        paths: to_paths(options.paths), expected_head: options.expected_head, force: options.force.unwrap_or(false),
    });
    capture_sqlite_snapshot(options: CaptureSqliteSnapshotOptions) => |s| s.capture_sqlite_snapshot(&CoreCaptureSqliteSnapshotOptions {
        path: PathBuf::from(options.path), output: PathBuf::from(options.output),
        base_snapshot_token: options.base_snapshot_token, delta_output: options.delta_output.map(PathBuf::from),
    });
    record_path_move(options: RecordPathMoveOptions) => |s| s.record_path_move(&CoreRecordPathMoveOptions {
        previous_path: PathBuf::from(options.previous_path), path: PathBuf::from(options.path), expected_head: options.expected_head,
    });
    untrack_paths(options: UntrackPathsOptions) => |s| s.untrack_paths(&CoreUntrackPathsOptions {
        paths: to_paths(options.paths), expected_head: options.expected_head,
    });
    diff(options: Option<DiffOptions>) => |s| s.diff(&options.map_or_else(CoreDiffOptions::default, |o| CoreDiffOptions {
        rows: o.rows.unwrap_or(false), staged: o.staged.unwrap_or(false),
        root: o.root, from: o.from, to: o.to, path: o.path.map(PathBuf::from), table: o.table,
    }));
    diff_paths(options: DiffPathsOptions) => |s| s.diff_paths(&CoreDiffPathsOptions {
        paths: to_paths(options.paths), rows: options.rows.unwrap_or(false), root: options.root,
        from: options.from, to: options.to, table: options.table,
        limit: options.limit.unwrap_or(100) as usize, after: options.after,
    });
    diff_sqlite_paths(options: SqliteDiffPathsOptions) => |s| s.diff_sqlite_paths(&CoreSqliteDiffPathsOptions {
        paths: to_paths(options.paths), staged: options.staged.unwrap_or(false),
        staged_fallback: options.staged_fallback.unwrap_or(false),
        root: options.root, from: options.from, to: options.to,
        response: match options.mode.as_str() {
            "summary" => SqliteDiffResponse::Summary,
            "rows" => SqliteDiffResponse::Rows {
                table: options.table.unwrap_or_default(), limit: options.row_limit.unwrap_or(100) as usize, after: options.row_after,
            },
            _ => SqliteDiffResponse::Rows { table: String::new(), limit: 0, after: None },
        },
        limit: options.limit.unwrap_or(100) as usize, after: options.after,
    });
    read_path_content(options: ReadPathContentOptions) => |s| s.read_path_content(&CoreReadPathContentOptions {
        path: PathBuf::from(options.path), revision: options.revision, max_bytes: u64::from(options.max_bytes),
    });
    history(limit: Option<u32>, after: Option<String>) => |s| s.history(limit.unwrap_or(50) as usize, after.as_deref());
    path_history(options: PathHistoryOptions) => |s| s.path_history(&graft_sdk::PathHistoryOptions {
        path: options.path, limit: options.limit.unwrap_or(50) as usize,
        max_commits: options.max_commits.unwrap_or(100) as usize,
        max_bytes: u64::from(options.max_bytes.unwrap_or(8 * 1024 * 1024)), cursor: options.cursor,
    });
    history_summaries(limit: Option<u32>, after: Option<String>) => |s| s.history_summaries(limit.unwrap_or(50) as usize, after.as_deref());
    commit_changed_paths(options: CommitChangedPathsOptions) => |s| s.commit_changed_paths(&CoreCommitChangedPathsOptions {
        revision: options.revision, limit: options.limit.unwrap_or(100) as usize, after: options.after,
    });
    is_ignored_path(path: String) => |s| s.is_ignored_path(&PathBuf::from(path));
    is_ignored_paths(options: IgnoredPathsOptions) => |s| s.is_ignored_paths(&CoreIgnoredPathsOptions { paths: to_paths(options.paths) });
    restore(options: RestoreOptions) => |s| s.restore(&CoreRestoreOptions {
        source: options.source, expected_head: options.expected_head,
        require_clean: options.require_clean.unwrap_or(false), path: PathBuf::from(options.path),
    });
    restore_paths(options: RestorePathsOptions) => |s| s.restore_paths(&CoreRestorePathsOptions {
        source: options.source, expected_head: options.expected_head,
        require_clean: options.require_clean.unwrap_or(false), paths: to_paths(options.paths),
    });
    configure_remote(options: RemoteConfigureOptions) => |s| s.configure_remote(&CoreRemoteConfigureOptions {
        name: options.name, url: options.url, bearer_token: options.bearer_token,
        overwrite: options.overwrite.unwrap_or(false), upstream_branch: options.upstream_branch,
    });
    [js = "planMerge"] plan_merge(options: PlanMergeOptions) => |s| s.plan_merge(&CorePlanMergeOptions {
        revision: options.revision, expected_head: options.expected_head,
    });
    [js = "listMergeConflicts"] list_merge_conflicts(options: ListMergeConflictsOptions) => |s| s.list_merge_conflicts(&CoreListMergeConflictsOptions {
        path: PathBuf::from(options.path), limit: options.limit as usize, after: options.after, expected_state_token: options.expected_state_token,
    });
    [js = "normalizeMergeSqliteInputs"] normalize_merge_sqlite_inputs(options: NormalizeMergeSqliteInputsOptions) => |s| s.normalize_merge_sqlite_inputs(&CoreNormalizeMergeSqliteInputsOptions {
        path: PathBuf::from(options.path), base: PathBuf::from(options.base), ours: PathBuf::from(options.ours),
        theirs: PathBuf::from(options.theirs), expected_state_token: options.expected_state_token,
    });
    [js = "stageMergeSqliteResult"] stage_merge_sqlite_result(options: StageMergeSqliteResultOptions) => |s| s.stage_merge_sqlite_result(&CoreStageMergeSqliteResultOptions {
        path: PathBuf::from(options.path), expected_state_token: options.expected_state_token,
    });
    [js = "prepareSemanticMerge"] prepare_semantic_merge(options: PrepareSemanticMergeOptions) => |s| s.prepare_semantic_merge(&CorePrepareSemanticMergeOptions {
        path: PathBuf::from(options.path), provider: options.provider,
        managed_tables: options.managed_tables, expected_state_token: options.expected_state_token,
    });
    [js = "unresolveMergePath"] unresolve_merge_path(options: UnresolveMergePathOptions) => |s| s.unresolve_merge_path(&CoreUnresolveMergePathOptions {
        path: PathBuf::from(options.path), expected_state_token: options.expected_state_token,
    });
    [js = "writeAndStageTextResult"] write_and_stage_text_result(options: WriteAndStageTextResultOptions) => |s| s.write_and_stage_text_result(&CoreWriteAndStageTextResultOptions {
        path: PathBuf::from(options.path), content: options.content, expected_state_token: options.expected_state_token,
    });
    [js = "continueMerge"] continue_merge(options: ContinueMergeOptions) => |s| s.continue_merge(&CoreContinueMergeOptions {
        message: options.message, expected_state_token: options.expected_state_token,
    });
    [js = "abortMerge"] abort_merge(options: AbortMergeOptions) => |s| s.abort_merge(&CoreAbortMergeOptions {
        expected_state_token: options.expected_state_token,
    });
}

napi_json_result_methods! {
    inventory(options: Option<InventoryOptions>) => {
        let options = options.unwrap_or(InventoryOptions { kind: None, limit: None, after: None });
        let kind = match options.kind.as_deref().unwrap_or("tracked_ignored") {
            "tracked" => InventoryKind::Tracked,
            "untracked" => InventoryKind::Untracked,
            "ignored" => InventoryKind::Ignored,
            "tracked_ignored" | "trackedIgnored" => InventoryKind::TrackedIgnored,
            value => return Err(invalid_enum("inventory kind", value)),
        };
        CoreInventoryOptions { kind, limit: options.limit.unwrap_or(100) as usize, after: options.after }
    } => |s, opts| s.inventory(&opts);
    [js = "listMergePaths"] list_merge_paths(options: ListMergePathsOptions) => {
        let filter = match options.filter.as_str() {
            "all" => CoreMergePathFilter::All,
            "unmerged" => CoreMergePathFilter::Unmerged,
            "resolved" => CoreMergePathFilter::Resolved,
            value => return Err(invalid_enum("merge path filter", value)),
        };
        CoreListMergePathsOptions { filter, limit: options.limit as usize, after: options.after, expected_state_token: options.expected_state_token }
    } => |s, opts| s.list_merge_paths(&opts);
    [js = "readMergeVersion"] read_merge_version(options: ReadMergeVersionOptions) => {
        let version = match options.version.as_str() {
            "base" => CoreMergeVersion::Base,
            "ours" => CoreMergeVersion::Ours,
            "theirs" => CoreMergeVersion::Theirs,
            "result" => CoreMergeVersion::Result,
            value => return Err(invalid_enum("merge version", value)),
        };
        CoreReadMergeVersionOptions { path: PathBuf::from(options.path), version, max_bytes: u64::from(options.max_bytes), expected_state_token: options.expected_state_token }
    } => |s, opts| s.read_merge_version(&opts);
    [js = "exportMergeSqliteVersion"] export_merge_sqlite_version(options: ExportMergeSqliteVersionOptions) => {
        CoreExportMergeSqliteVersionOptions {
            path: PathBuf::from(options.path), version: parse_merge_sqlite_version(&options.version)?,
            output: PathBuf::from(options.output), expected_state_token: options.expected_state_token,
        }
    } => |s, opts| s.export_merge_sqlite_version(&opts);
    [js = "diffMergeSqlite"] diff_merge_sqlite(options: DiffMergeSqliteOptions) => {
        let response = match options.mode.as_str() {
            "summary" => SqliteDiffResponse::Summary,
            "rows" => SqliteDiffResponse::Rows {
                table: options.table.unwrap_or_default(), limit: options.row_limit.unwrap_or(100) as usize, after: options.row_after,
            },
            value => return Err(invalid_enum("merge SQLite diff mode", value)),
        };
        CoreDiffMergeSqliteOptions {
            path: PathBuf::from(options.path), from: parse_merge_sqlite_version(&options.from)?,
            to: parse_merge_sqlite_version(&options.to)?, response, expected_state_token: options.expected_state_token,
        }
    } => |s, opts| s.diff_merge_sqlite(&opts);
    [js = "setMergePathResult"] set_merge_path_result(options: SetMergePathResultOptions) => {
        CoreSetMergePathResultOptions {
            path: PathBuf::from(options.path), result: parse_merge_path_result(&options.result)?, expected_state_token: options.expected_state_token,
        }
    } => |s, opts| s.set_merge_path_result(&opts);
    [js = "resolveMergeRow"] resolve_merge_row(options: ResolveMergeRowOptions) => {
        CoreResolveMergeRowOptions {
            path: PathBuf::from(options.path), table: options.table,
            identity: parse_json_arg!(&options.identity, "merge row identity must be valid JSON")?,
            result: parse_merge_path_result(&options.result)?, expected_state_token: options.expected_state_token,
        }
    } => |s, opts| s.resolve_merge_row(&opts);
    [js = "resolveMergeCell"] resolve_merge_cell(options: ResolveMergeCellOptions) => {
        CoreResolveMergeCellOptions {
            path: PathBuf::from(options.path), table: options.table,
            identity: parse_json_arg!(&options.identity, "merge cell identity must be valid JSON")?,
            column: options.column, result: parse_merge_path_result(&options.result)?, expected_state_token: options.expected_state_token,
        }
    } => |s, opts| s.resolve_merge_cell(&opts);
    [js = "resolveMergeTable"] resolve_merge_table(options: ResolveMergeTableOptions) => {
        CoreResolveMergeTableOptions {
            path: PathBuf::from(options.path), table: options.table,
            result: parse_merge_path_result(&options.result)?, expected_state_token: options.expected_state_token,
        }
    } => |s, opts| s.resolve_merge_table(&opts);
    [js = "recordSemanticMergeConflicts"] record_semantic_merge_conflicts(options: RecordSemanticMergeConflictsOptions) => {
        CoreRecordSemanticMergeConflictsOptions {
            provider_token: options.provider_token,
            conflicts: parse_json_arg!(&options.conflicts_json, "semantic merge conflicts must be a JSON array")?,
            automatic_resolutions: parse_json_arg!(&options.automatic_resolutions_json, "semantic merge automatic resolutions must be a JSON array")?,
            expected_state_token: options.expected_state_token,
        }
    } => |s, opts| s.record_semantic_merge_conflicts(&opts);
    [js = "acceptSemanticMergeResult"] accept_semantic_merge_result(options: AcceptSemanticMergeResultOptions) => {
        CoreAcceptSemanticMergeResultOptions {
            provider_token: options.provider_token,
            validation: parse_json_arg!(&options.validation_json, "semantic merge validation must be valid JSON")?,
            automatic_resolutions: parse_json_arg!(&options.automatic_resolutions_json, "semantic merge automatic resolutions must be a JSON array")?,
            expected_state_token: options.expected_state_token,
        }
    } => |s, opts| s.accept_semantic_merge_result(&opts);
}

napi_sync_methods! {
    push(remote: Option<String>, branch: Option<String>) => |s| s.push(remote.as_deref(), branch.as_deref());
    fetch(remote: Option<String>, branch: Option<String>) => |s| s.fetch(remote.as_deref(), branch.as_deref());
    fetch_for_checkout(remote: String, branch: String) => |s| s.fetch_for_checkout(&remote, &branch);
    pull(remote: Option<String>, branch: Option<String>) => |s| s.pull(remote.as_deref(), branch.as_deref());
    [js = "cloneRepository"] clone_repository(options: CloneOptions) => |s| s.clone_repository(
        &options.remote_url, options.branch.as_deref(), options.bearer_token,
    );
}

#[napi]
impl NodeRepositorySession {
    #[napi(constructor)]
    pub fn new(target: String, identity: Option<RepositorySessionIdentity>) -> Self {
        Self {
            session: Arc::new(CoreRepositorySession::new_with_identity(
                target,
                identity.map(|i| CoreRepositorySessionIdentity { name: i.name, email: i.email }),
            )),
        }
    }

    #[napi(getter)]
    pub fn target(&self) -> String {
        self.session.target().to_string_lossy().into_owned()
    }

    #[napi(getter)]
    pub fn lifecycle(&self) -> &'static str {
        lifecycle_label(self.session.lifecycle())
    }

    #[napi]
    pub fn open(&self, signal: Option<AbortSignal>) -> AsyncTask<JsonTask> {
        lifecycle_task(self, signal, CoreRepositorySession::open)
    }

    #[napi]
    pub fn close(&self, signal: Option<AbortSignal>) -> AsyncTask<JsonTask> {
        lifecycle_task(self, signal, CoreRepositorySession::close)
    }

    #[napi]
    pub fn reopen(&self, signal: Option<AbortSignal>) -> AsyncTask<JsonTask> {
        lifecycle_task(self, signal, CoreRepositorySession::reopen)
    }

    #[napi]
    pub fn set_http_bearer_token(&self, remote_name: String, token: String) -> Result<()> {
        self.session
            .set_http_bearer_token(&remote_name, token)
            .map_err(napi_error)
    }

    #[napi]
    pub fn clear_http_bearer_token(&self, remote_name: String) -> Result<()> {
        self.session
            .clear_http_bearer_token(&remote_name)
            .map_err(napi_error)
    }

    #[napi(js_name = "validateMergePolicy")]
    pub fn validate_merge_policy(
        &self,
        policy_json: String,
        signal: Option<AbortSignal>,
    ) -> AsyncTask<JsonTask> {
        json_task(self, signal, move |s| {
            let policy = serde_json::from_str::<CoreMergePolicyDocument>(&policy_json)
                .map_err(|e| Error::new(Status::InvalidArg, e.to_string()))?;
            serialize_json!(&s.validate_merge_policy(&policy))
        })
    }

    #[napi(js_name = "setMergePolicy")]
    pub fn set_merge_policy(
        &self,
        options: SetMergePolicyOptions,
        signal: Option<AbortSignal>,
    ) -> AsyncTask<JsonTask> {
        json_task(self, signal, move |s| {
            let policy = serde_json::from_str::<CoreMergePolicyDocument>(&options.policy_json)
                .map_err(|e| Error::new(Status::InvalidArg, e.to_string()))?;
            to_json!(s.set_merge_policy(&CoreSetMergePolicyOptions {
                policy,
                expected_policy_token: options.expected_policy_token,
            }))
        })
    }

    #[napi(js_name = "applyMerge")]
    pub fn apply_merge(
        &self,
        options: ApplyMergeOptions,
        signal: Option<AbortSignal>,
        progress: Option<TransferProgressCallback>,
    ) -> AsyncTask<JsonTask> {
        let opts = CoreApplyMergeOptions {
            revision: options.revision,
            expected_head: options.expected_head,
            plan_token: options.plan_token,
        };
        json_task_sync(self, signal, progress, None, move |s| {
            to_json!(s.apply_merge(&opts))
        })
    }
}

#[napi]
pub fn operation_materializes_worktree(operation: String) -> Result<bool> {
    let op = match operation.as_str() {
        "init" => RepositoryOperation::Init,
        "status" => RepositoryOperation::Status,
        "status_incremental" | "statusIncremental" => RepositoryOperation::StatusIncremental,
        "repository_metadata" | "repositoryMetadata" => RepositoryOperation::RepositoryMetadata,
        "list_remotes" | "listRemotes" => RepositoryOperation::ListRemotes,
        "config_get" | "configGet" => RepositoryOperation::ConfigGet,
        "config_list" | "configList" => RepositoryOperation::ConfigList,
        "config_set" | "configSet" => RepositoryOperation::ConfigSet,
        "config_unset" | "configUnset" => RepositoryOperation::ConfigUnset,
        "add_all" | "addAll" => RepositoryOperation::AddAll,
        "stage_paths" | "stagePaths" => RepositoryOperation::StagePaths,
        "capture_sqlite_snapshot" | "captureSqliteSnapshot" => {
            RepositoryOperation::CaptureSqliteSnapshot
        }
        "record_path_move" | "recordPathMove" => RepositoryOperation::RecordPathMove,
        "untrack_paths" | "untrackPaths" => RepositoryOperation::UntrackPaths,
        "commit" => RepositoryOperation::Commit,
        "diff" => RepositoryOperation::Diff,
        "diff_paths" | "diffPaths" | "diff_sqlite_paths" | "diffSqlitePaths" => {
            RepositoryOperation::DiffPaths
        }
        "read_path_content" | "readPathContent" => RepositoryOperation::ReadPathContent,
        "history" => RepositoryOperation::History,
        "path_history" | "pathHistory" => RepositoryOperation::PathHistory,
        "history_summaries" | "historySummaries" => RepositoryOperation::HistorySummaries,
        "commit_details" | "commitDetails" => RepositoryOperation::CommitDetails,
        "commit_changed_paths" | "commitChangedPaths" => RepositoryOperation::CommitChangedPaths,
        "is_ignored_path" | "isIgnoredPath" => RepositoryOperation::IsIgnoredPath,
        "is_ignored_paths" | "isIgnoredPaths" => RepositoryOperation::IsIgnoredPaths,
        "inventory" => RepositoryOperation::Inventory,
        "restore" => RepositoryOperation::Restore,
        "restore_paths" | "restorePaths" => RepositoryOperation::RestorePaths,
        "remote_configure" | "configureRemote" => RepositoryOperation::RemoteConfigure,
        "remote_remove" | "removeRemote" => RepositoryOperation::RemoteRemove,
        "push" => RepositoryOperation::Push,
        "fetch" => RepositoryOperation::Fetch,
        "pull" => RepositoryOperation::Pull,
        "clone" | "cloneRepository" => RepositoryOperation::Clone,
        "plan_merge" | "planMerge" => RepositoryOperation::PlanMerge,
        "get_merge_policy" | "getMergePolicy" => RepositoryOperation::GetMergePolicy,
        "validate_merge_policy" | "validateMergePolicy" => RepositoryOperation::ValidateMergePolicy,
        "set_merge_policy" | "setMergePolicy" => RepositoryOperation::SetMergePolicy,
        "apply_merge" | "applyMerge" => RepositoryOperation::ApplyMerge,
        "get_merge_status" | "getMergeStatus" => RepositoryOperation::GetMergeStatus,
        "list_merge_paths" | "listMergePaths" => RepositoryOperation::ListMergePaths,
        "list_merge_conflicts" | "listMergeConflicts" => RepositoryOperation::ListMergeConflicts,
        "read_merge_version" | "readMergeVersion" => RepositoryOperation::ReadMergeVersion,
        "export_merge_sqlite_version" | "exportMergeSqliteVersion" => {
            RepositoryOperation::ExportMergeSqliteVersion
        }
        "diff_merge_sqlite" | "diffMergeSqlite" => RepositoryOperation::DiffMergeSqlite,
        "set_merge_path_result" | "setMergePathResult" => RepositoryOperation::SetMergePathResult,
        "resolve_merge_row" | "resolveMergeRow" => RepositoryOperation::ResolveMergeRow,
        "resolve_merge_cell" | "resolveMergeCell" => RepositoryOperation::ResolveMergeCell,
        "resolve_merge_table" | "resolveMergeTable" => RepositoryOperation::ResolveMergeTable,
        "normalize_merge_sqlite_inputs" | "normalizeMergeSqliteInputs" => {
            RepositoryOperation::NormalizeMergeSqliteInputs
        }
        "stage_merge_sqlite_result" | "stageMergeSqliteResult" => {
            RepositoryOperation::StageMergeSqliteResult
        }
        "prepare_semantic_merge" | "prepareSemanticMerge" => {
            RepositoryOperation::PrepareSemanticMerge
        }
        "record_semantic_merge_conflicts" | "recordSemanticMergeConflicts" => {
            RepositoryOperation::RecordSemanticMergeConflicts
        }
        "accept_semantic_merge_result" | "acceptSemanticMergeResult" => {
            RepositoryOperation::AcceptSemanticMergeResult
        }
        "unresolve_merge_path" | "unresolveMergePath" => RepositoryOperation::UnresolveMergePath,
        "write_and_stage_text_result" | "writeAndStageTextResult" => {
            RepositoryOperation::WriteAndStageTextResult
        }
        "continue_merge" | "continueMerge" => RepositoryOperation::ContinueMerge,
        "abort_merge" | "abortMerge" => RepositoryOperation::AbortMerge,
        _ => return Err(invalid_enum("repository operation", &operation)),
    };
    Ok(op.materializes_worktree())
}

#[napi]
pub fn sdk_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn lifecycle_task(
    session: &NodeRepositorySession,
    signal: Option<AbortSignal>,
    op: fn(&CoreRepositorySession) -> std::result::Result<(), SdkError>,
) -> AsyncTask<JsonTask> {
    json_task(session, signal, move |s| {
        op(s).map_err(napi_error)?;
        Ok(lifecycle_label(s.lifecycle()).to_string())
    })
}

fn json_task(
    session: &NodeRepositorySession,
    signal: Option<AbortSignal>,
    work: impl FnOnce(&CoreRepositorySession) -> Result<String> + Send + 'static,
) -> AsyncTask<JsonTask> {
    json_task_sync(session, signal, None, None, work)
}

fn json_task_sync(
    session: &NodeRepositorySession,
    signal: Option<AbortSignal>,
    progress: Option<TransferProgressCallback>,
    sync_progress: Option<SyncProgressCallback>,
    work: impl FnOnce(&CoreRepositorySession) -> Result<String> + Send + 'static,
) -> AsyncTask<JsonTask> {
    let cancellation = CancellationToken::new();
    if let Some(signal) = signal.as_ref() {
        let abort_token = cancellation.clone();
        signal.on_abort(move || abort_token.cancel());
    }
    AsyncTask::with_optional_signal(
        JsonTask {
            session: session.session.clone(),
            work: Some(Box::new(work)),
            cancellation,
            progress: progress.map(Arc::new),
            sync_progress: sync_progress.map(Arc::new),
        },
        signal,
    )
}

fn to_paths(paths: Vec<String>) -> Vec<PathBuf> {
    paths.into_iter().map(PathBuf::from).collect()
}

fn node_transfer_progress(progress: CoreTransferProgress) -> NodeTransferProgress {
    NodeTransferProgress {
        direction: match progress.direction {
            CoreTransferDirection::Upload => "upload",
            CoreTransferDirection::Download => "download",
        }
        .to_string(),
        transferred_bytes: progress.transferred_bytes as f64,
        total_bytes: progress.total_bytes.map(|b| b as f64),
        total_is_final: progress.total_is_final,
    }
}

fn invalid_enum(label: &str, value: &str) -> Error {
    Error::new(Status::InvalidArg, format!("unknown {label} `{value}`"))
}

fn parse_merge_path_result(value: &str) -> Result<CoreMergePathResult> {
    match value {
        "ours" => Ok(CoreMergePathResult::Ours),
        "theirs" => Ok(CoreMergePathResult::Theirs),
        value => Err(invalid_enum("merge path result", value)),
    }
}

fn parse_merge_sqlite_version(value: &str) -> Result<CoreMergeSqliteVersion> {
    match value {
        "base" => Ok(CoreMergeSqliteVersion::Base),
        "ours" => Ok(CoreMergeSqliteVersion::Ours),
        "theirs" => Ok(CoreMergeSqliteVersion::Theirs),
        value => Err(invalid_enum("merge SQLite version", value)),
    }
}

fn napi_error(error: SdkError) -> Error {
    Error::new(
        Status::GenericFailure,
        format!("[{}] {}", error.code().as_str(), error.message()),
    )
}

fn lifecycle_label(lifecycle: graft_sdk::SessionLifecycle) -> &'static str {
    match lifecycle {
        graft_sdk::SessionLifecycle::Closed => "closed",
        graft_sdk::SessionLifecycle::Opening => "opening",
        graft_sdk::SessionLifecycle::Open => "open",
        graft_sdk::SessionLifecycle::Closing => "closing",
    }
}
