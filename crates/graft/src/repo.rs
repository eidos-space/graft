use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fmt::{self, Display},
    fs,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, stream};

mod artifacts;
mod config;
mod config_methods;
mod history;
mod path_history;
pub use path_history::{
    PathHistoryEntry, PathHistoryOptions, PathHistoryPage, PathHistoryTelemetry,
};
pub mod index;
mod inventory;
mod merge;
#[cfg(any(unix, windows))]
mod mutation_gate;
#[cfg(any(unix, windows))]
pub use mutation_gate::RepositoryMutationGuard;
#[cfg(all(feature = "e2ee", not(target_arch = "wasm32")))]
mod migration;
#[cfg(all(feature = "e2ee", not(target_arch = "wasm32")))]
pub use migration::{
    MigrationDependencyPublication, MigrationDependencyVerification, MigrationPlanningBudget,
    MigrationPublicationBudget, MigrationRefSelection, MigrationSourcePlan, MigrationTargetPlan,
    MigrationTargetRef, MigrationVerificationBudget,
};
pub mod object;
mod refs;
mod refspec;
mod remote_objects;
mod staging;
mod sync;
#[cfg(not(target_arch = "wasm32"))]
pub use sync::ObservedRemoteBranchHead;
pub use sync::PreparedFetch;
mod worktree;
mod worktree_state;

pub use config::{
    CONFIG_KEY_FILES_EXTERNAL_PATHS, CONFIG_KEY_FILES_INLINE_TEXT_THRESHOLD,
    CONFIG_KEY_MERGE_DEFAULT_SEMANTIC_KEYS, CONFIG_KEY_MERGE_GENERATED_COLUMNS_PREFIX,
    CONFIG_KEY_MERGE_INTERNAL_RESOLVERS_PREFIX, CONFIG_KEY_MERGE_SCHEMA_RESOLVERS_PREFIX,
    CONFIG_KEY_MERGE_SEMANTIC_KEYS_PREFIX, CONFIG_KEY_TRACK_DEFAULT_ROOTS,
    CONFIG_KEY_TRACK_USER_ROOTS, CONFIG_KEY_USER_EMAIL, CONFIG_KEY_USER_NAME,
    CONFIG_KEY_WORKTREE_MATERIALIZE_SQLITE, FileConfig, MERGE_POLICY_VERSION,
    ManagedColumnResolver, MergeConfig, RepoConfig, RepoConfigEntry, SemanticKeyCollation,
    TrackConfig, UserConfig, WorktreeConfig,
};
pub use object::{CommitPathChangeCounts, CommitTableSummary};

use config::{
    config_entries, config_entry, config_generated_columns_table, config_internal_resolver_subject,
    config_schema_resolver_operation, config_semantic_keys_table, normalize_config_key,
    parse_config_bool_value, parse_config_byte_unit_value, parse_config_internal_resolver_value,
    parse_config_schema_resolver_value, parse_config_string_list_value,
};
use refspec::{ParsedRefspec, parse_fetch_refspec, parse_push_refspec};
use worktree::{
    IgnoreRules, artifact_storage_for_path, classify_artifact_bytes, classify_artifact_path,
    config_path_patterns_match, is_sqlite_database_file, is_sqlite_sidecar_file,
    normalize_repo_path, normalize_repo_path_key,
};

pub use worktree::{RepoIgnoreMatcher, validate_repo_path_identity};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    core::{
        LogId, VolumeId, byte_unit::ByteUnit, commit_hash::CommitHash, lsn::LSN, lsn::LSNRangeExt,
        page_count::PageCount,
    },
    remote::{
        FetchBundleOutcome, ReadBundleOutcome, Remote, RemoteConfig, RemoteCredentials, RemoteErr,
        UploadBundleOutcome,
    },
    snapshot::Snapshot,
};

pub const GRAFT_DIR: &str = ".graft";
pub const GRAFT_IGNORE_FILE: &str = ".graftignore";
pub const GIT_IGNORE_FILE: &str = ".gitignore";
pub const REPOSITORY_FORMAT_VERSION: u32 = 2;
pub const OBJECT_FORMAT: &str = "blake3";
pub const DEFAULT_TEXT_DIFF_CONTENT_LIMIT: ByteUnit = ByteUnit::MB;
const NULL_OBJECT_ID: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const DEFAULT_LARGE_FILE_THRESHOLD: ByteUnit = ByteUnit::MB;
#[cfg(unix)]
const ARTIFACT_STAT_CACHE_MAX_ENTRIES: usize = 100_000;

thread_local! {
    static ACTIVE_CANCELLATION: RefCell<Option<CancellationToken>> = const { RefCell::new(None) };
    #[cfg(all(feature = "e2ee", any(unix, windows)))]
    static ACTIVE_SECRET_CANCELLATION: RefCell<Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>> = const { RefCell::new(None) };
    static ACTIVE_TRANSFER_PROGRESS: RefCell<Option<TransferProgressReporter>> = const { RefCell::new(None) };
}

const TRANSFER_PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferProgress {
    pub direction: TransferDirection,
    pub transferred_bytes: u64,
    pub total_bytes: Option<u64>,
    /// True when a complete remaining-transfer plan was declared. A total
    /// inferred from individual HTTP responses is not a fixed denominator.
    pub total_is_final: bool,
}

#[derive(Default)]
struct TransferProgressCounters {
    upload: TransferProgressDirectionCounters,
    download: TransferProgressDirectionCounters,
}

#[derive(Default)]
struct TransferProgressDirectionCounters {
    transferred_bytes: u64,
    total_bytes: u64,
    indeterminate: bool,
    total_is_final: bool,
    declared_remaining_bytes: u64,
    last_emit: Option<Instant>,
    download_requests: std::collections::BTreeMap<(String, u64, u64), usize>,
    #[cfg(feature = "e2ee")]
    prepared_headers: std::collections::BTreeMap<String, (Vec<u8>, u64)>,
}

/// Observable work boundaries. Attached body counters are request-scoped,
/// never an estimate of elapsed time or overall operation completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncPhase {
    Confirming,
    CompatibilityVerification,
    Preparing,
    Uploading,
    Downloading,
    Verifying,
    Applying,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncProgress {
    pub phase: SyncPhase,
    /// Present only for a single actual HTTP body attempt.
    pub request_id: Option<u64>,
    pub transfer: Option<TransferProgress>,
}

struct SyncProgressState {
    callback: Arc<dyn Fn(SyncProgress) + Send + Sync>,
    phase: Mutex<Option<SyncPhase>>,
    next_request: std::sync::atomic::AtomicU64,
}

struct TransferProgressReporterInner {
    callback: Arc<dyn Fn(TransferProgress) + Send + Sync>,
    sync: Option<SyncProgressState>,
    counters: Mutex<TransferProgressCounters>,
}

#[derive(Clone)]
pub struct TransferProgressReporter {
    inner: Arc<TransferProgressReporterInner>,
}

impl TransferProgressReporter {
    pub fn new(callback: impl Fn(TransferProgress) + Send + Sync + 'static) -> Self {
        Self {
            inner: Arc::new(TransferProgressReporterInner {
                callback: Arc::new(callback),
                sync: None,
                counters: Mutex::new(TransferProgressCounters::default()),
            }),
        }
    }

    /// Add operation stages and exact per-request body counters. SDK encrypted
    /// pushes also use this observer to enable bounded ciphertext planning;
    /// cumulative operation totals remain on the legacy transfer callback.
    pub fn with_sync_callback(
        mut self,
        callback: impl Fn(SyncProgress) + Send + Sync + 'static,
    ) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure before sharing reporter")
            .sync = Some(SyncProgressState {
            callback: Arc::new(callback),
            phase: Mutex::new(None),
            next_request: std::sync::atomic::AtomicU64::new(1),
        });
        self
    }

    pub fn phase(&self, next: SyncPhase) {
        if let Some(sync) = &self.inner.sync {
            let mut phase = sync.phase.lock().unwrap();
            if *phase == Some(SyncPhase::CompatibilityVerification)
                && matches!(
                    next,
                    SyncPhase::Downloading | SyncPhase::Applying | SyncPhase::Preparing
                )
            {
                return;
            }
            // Independent verification contains its own downloads and checkout.
            if matches!(*phase, Some(SyncPhase::Verifying | SyncPhase::Confirming))
                && !matches!(
                    next,
                    SyncPhase::Confirming
                        | SyncPhase::Completed
                        | SyncPhase::Failed
                        | SyncPhase::Cancelled
                )
            {
                return;
            }
            if *phase == Some(next) {
                return;
            }
            *phase = Some(next);
            drop(phase);
            (sync.callback)(SyncProgress {
                phase: next,
                request_id: None,
                transfer: None,
            });
        }
    }

    fn request_progress(&self, id: u64, transfer: TransferProgress) {
        if let Some(sync) = &self.inner.sync {
            let phase = sync.phase.lock().unwrap().unwrap_or(SyncPhase::Preparing);
            (sync.callback)(SyncProgress {
                phase,
                request_id: Some(id),
                transfer: Some(transfer),
            });
        }
    }

    fn begin(&self, direction: TransferDirection, total_bytes: Option<u64>) {
        let progress = {
            let mut counters = self.inner.counters.lock().unwrap();
            let counters = direction_counters(&mut counters, direction);
            match total_bytes {
                Some(total_bytes) => {
                    let declared = counters.declared_remaining_bytes.min(total_bytes);
                    if total_bytes > declared {
                        counters.total_is_final = false;
                    }
                    counters.declared_remaining_bytes -= declared;
                    counters.total_bytes =
                        counters.total_bytes.saturating_add(total_bytes - declared);
                }
                None => {
                    counters.indeterminate = true;
                    counters.total_is_final = false;
                }
            }
            due_transfer_progress(direction, counters)
        };
        if let Some(progress) = progress {
            (self.inner.callback)(progress);
        }
    }

    fn start_planning(&self, direction: TransferDirection) {
        let progress = {
            let mut counters = self.inner.counters.lock().unwrap();
            let counters = direction_counters(&mut counters, direction);
            counters.total_bytes = counters.transferred_bytes;
            counters.declared_remaining_bytes = 0;
            counters.indeterminate = true;
            counters.total_is_final = false;
            counters.download_requests.clear();
            counters.last_emit = Some(Instant::now());
            transfer_progress(direction, counters)
        };
        (self.inner.callback)(progress);
    }

    fn plan_remaining(&self, direction: TransferDirection, remaining: u64) {
        let progress = {
            let mut counters = self.inner.counters.lock().unwrap();
            let counters = direction_counters(&mut counters, direction);
            counters.total_bytes = counters.transferred_bytes.saturating_add(remaining);
            counters.declared_remaining_bytes = remaining;
            counters.indeterminate = false;
            counters.total_is_final = true;
            counters.last_emit = Some(Instant::now());
            transfer_progress(direction, counters)
        };
        // Planning is a phase boundary, so it must not be throttled away.
        (self.inner.callback)(progress);
    }

    fn advance(&self, direction: TransferDirection, bytes: u64) {
        let progress = {
            let mut counters = self.inner.counters.lock().unwrap();
            let counters = direction_counters(&mut counters, direction);
            counters.transferred_bytes = counters.transferred_bytes.saturating_add(bytes);
            due_transfer_progress(direction, counters)
        };
        if let Some(progress) = progress {
            (self.inner.callback)(progress);
        }
    }

    fn finish(&self) {
        let progress =
            {
                let counters = self.inner.counters.lock().unwrap();
                [
                    counters
                        .upload
                        .last_emit
                        .is_some()
                        .then(|| transfer_progress(TransferDirection::Upload, &counters.upload)),
                    counters.download.last_emit.is_some().then(|| {
                        transfer_progress(TransferDirection::Download, &counters.download)
                    }),
                ]
            };
        for progress in progress.into_iter().flatten() {
            (self.inner.callback)(progress);
        }
    }
}

fn due_transfer_progress(
    direction: TransferDirection,
    counters: &mut TransferProgressDirectionCounters,
) -> Option<TransferProgress> {
    let now = Instant::now();
    if counters
        .last_emit
        .is_some_and(|last_emit| now.duration_since(last_emit) < TRANSFER_PROGRESS_EMIT_INTERVAL)
    {
        return None;
    }
    counters.last_emit = Some(now);
    Some(transfer_progress(direction, counters))
}

fn direction_counters(
    counters: &mut TransferProgressCounters,
    direction: TransferDirection,
) -> &mut TransferProgressDirectionCounters {
    match direction {
        TransferDirection::Upload => &mut counters.upload,
        TransferDirection::Download => &mut counters.download,
    }
}

fn transfer_progress(
    direction: TransferDirection,
    counters: &TransferProgressDirectionCounters,
) -> TransferProgress {
    TransferProgress {
        direction,
        transferred_bytes: counters.transferred_bytes,
        total_bytes: (!counters.indeterminate).then_some(counters.total_bytes),
        total_is_final: counters.total_is_final && !counters.indeterminate,
    }
}

pub(crate) struct TransferProgressHandle {
    reporter: TransferProgressReporter,
    direction: TransferDirection,
    request: Option<(u64, u64, Option<u64>, Instant)>,
    body_total: Option<u64>,
    body_bytes: u64,
}

impl TransferProgressHandle {
    pub(crate) fn advance(&mut self, bytes: u64) {
        self.body_bytes = self.body_bytes.saturating_add(bytes);
        if self.body_total.is_some_and(|total| self.body_bytes > total) {
            self.reporter.start_planning(self.direction);
            self.body_total = None;
        }
        self.reporter.advance(self.direction, bytes);
        if let Some((id, transferred, total, last)) = &mut self.request {
            *transferred = transferred.saturating_add(bytes);
            if total.is_some_and(|length| *transferred > length) {
                *total = None;
            }
            if last.elapsed() >= TRANSFER_PROGRESS_EMIT_INTERVAL {
                self.reporter.request_progress(
                    *id,
                    TransferProgress {
                        direction: self.direction,
                        transferred_bytes: *transferred,
                        total_bytes: *total,
                        total_is_final: total.is_some(),
                    },
                );
                *last = Instant::now();
            }
        }
    }

    pub(crate) fn finish(&mut self) {
        self.reporter.advance(self.direction, 0);
        if let Some((id, transferred, total, _)) = self.request.take() {
            self.reporter.request_progress(
                id,
                TransferProgress {
                    direction: self.direction,
                    transferred_bytes: transferred,
                    total_bytes: total,
                    total_is_final: total.is_some(),
                },
            );
        }
    }
}

impl Drop for TransferProgressHandle {
    fn drop(&mut self) {
        // Flush consumed bytes even when the request fails or is cancelled.
        // This is a measurement, not a successful-operation notification.
        if self
            .body_total
            .is_some_and(|total| total != self.body_bytes)
        {
            self.reporter.start_planning(self.direction);
        }
        if self.request.is_some() {
            self.finish();
        }
    }
}

pub(crate) fn begin_transfer_progress(
    direction: TransferDirection,
    total_bytes: Option<u64>,
) -> Option<TransferProgressHandle> {
    ACTIVE_TRANSFER_PROGRESS.with(|active| {
        let reporter = active.borrow().clone()?;
        reporter.begin(direction, total_bytes);
        let request = reporter.inner.sync.as_ref().map(|sync| {
            let id = sync.next_request.fetch_add(1, Ordering::Relaxed);
            reporter.phase(match direction {
                TransferDirection::Upload => SyncPhase::Uploading,
                TransferDirection::Download => SyncPhase::Downloading,
            });
            reporter.request_progress(
                id,
                TransferProgress {
                    direction,
                    transferred_bytes: 0,
                    total_bytes,
                    total_is_final: total_bytes.is_some(),
                },
            );
            (id, 0, total_bytes, Instant::now())
        });
        Some(TransferProgressHandle {
            reporter,
            direction,
            request,
            body_total: total_bytes,
            body_bytes: 0,
        })
    })
}

pub(crate) fn plan_remaining_transfer(direction: TransferDirection, bytes: u64) {
    ACTIVE_TRANSFER_PROGRESS.with(|active| {
        if let Some(reporter) = active.borrow().as_ref() {
            reporter.plan_remaining(direction, bytes);
        }
    });
}

/// Freeze actual HTTP range attempts, including repeated authenticated headers.
/// The inventory is operation-scoped and never becomes a cache of trusted data.
#[cfg(feature = "e2ee")]
pub(crate) fn plan_download_requests(requests: Vec<(String, std::ops::Range<u64>)>) {
    ACTIVE_TRANSFER_PROGRESS.with(|active| {
        if let Some(reporter) = active.borrow().clone() {
            let mut inventory = std::collections::BTreeMap::new();
            let mut bytes = 0u64;
            for (key, range) in requests {
                bytes = bytes
                    .checked_add(range.end - range.start)
                    .expect("validated download budget");
                *inventory.entry((key, range.start, range.end)).or_insert(0) += 1;
            }
            reporter
                .inner
                .counters
                .lock()
                .unwrap()
                .download
                .download_requests = inventory;
            reporter.plan_remaining(TransferDirection::Download, bytes);
        }
    });
}

/// Keep at most 64 encrypted headers (about 1 MiB) for this progress operation.
/// The consumer authenticates the bytes again using its active session key.
#[cfg(feature = "e2ee")]
pub(crate) fn retain_download_header(url: &str, header: &[u8], total: u64) -> bool {
    ACTIVE_TRANSFER_PROGRESS.with(|active| {
        let Some(reporter) = active.borrow().clone() else {
            return false;
        };
        let mut counters = reporter.inner.counters.lock().unwrap();
        let headers = &mut counters.download.prepared_headers;
        if headers.len() >= 64 && !headers.contains_key(url) {
            return false;
        }
        headers.insert(url.to_owned(), (header.to_vec(), total));
        true
    })
}

#[cfg(feature = "e2ee")]
pub(crate) fn prepared_download_header(url: &str) -> Option<(Vec<u8>, u64)> {
    ACTIVE_TRANSFER_PROGRESS.with(|active| {
        let reporter = active.borrow().clone()?;
        reporter
            .inner
            .counters
            .lock()
            .unwrap()
            .download
            .prepared_headers
            .get(url)
            .cloned()
    })
}

#[cfg(feature = "e2ee")]
pub(crate) fn claim_download_request(key: &str, range: &std::ops::Range<u64>) -> Option<u64> {
    let reporter = ACTIVE_TRANSFER_PROGRESS.with(|active| active.borrow().clone())?;
    let claimed = {
        let mut counters = reporter.inner.counters.lock().unwrap();
        let counters = &mut counters.download;
        if !counters.total_is_final || counters.indeterminate {
            return None;
        }
        let key = (key.to_owned(), range.start, range.end);
        if let Some(count) = counters.download_requests.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                counters.download_requests.remove(&key);
            }
            true
        } else {
            false
        }
    };
    if claimed {
        Some(range.end - range.start)
    } else {
        reporter.start_planning(TransferDirection::Download);
        None
    }
}

/// Report a confirmed synchronous operation boundary on the active reporter.
pub fn sync_phase(phase: SyncPhase) {
    let reporter = ACTIVE_TRANSFER_PROGRESS.with(|active| active.borrow().clone());
    if let Some(reporter) = reporter {
        if phase == SyncPhase::Confirming {
            // Finish the payload budget before bounded metadata reads can make
            // the cumulative byte budget indeterminate again.
            reporter.finish();
        }
        reporter.phase(phase);
    }
}

pub struct TransferProgressScope(Option<TransferProgressReporter>);

impl TransferProgressScope {
    pub fn enter(reporter: &TransferProgressReporter) -> Self {
        Self(ACTIVE_TRANSFER_PROGRESS.with(|active| active.replace(Some(reporter.clone()))))
    }
}

impl Drop for TransferProgressScope {
    fn drop(&mut self) {
        ACTIVE_TRANSFER_PROGRESS.with(|active| {
            let current = active.replace(self.0.take());
            if let Some(reporter) = current {
                reporter.finish();
            }
        });
    }
}

pub fn with_transfer_progress<T>(
    reporter: &TransferProgressReporter,
    operation: impl FnOnce() -> T,
) -> T {
    let _scope = TransferProgressScope::enter(reporter);
    operation()
}

/// A cheap cooperative cancellation flag for repository operations.
///
/// Callers install a token with [`with_cancellation`]. Repository loops use
/// [`cancellation_checkpoint`] and return [`RepoErr::Cancelled`] without poisoning the
/// repository session or retained runtime.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

struct CancellationScope(Option<CancellationToken>);

impl Drop for CancellationScope {
    fn drop(&mut self) {
        ACTIVE_CANCELLATION.with(|active| {
            active.replace(self.0.take());
        });
    }
}

/// Runs an operation with cooperative cancellation enabled on the current worker thread.
pub fn with_cancellation<T>(token: &CancellationToken, operation: impl FnOnce() -> T) -> T {
    let previous = ACTIVE_CANCELLATION.with(|active| active.replace(Some(token.clone())));
    let _scope = CancellationScope(previous);
    operation()
}

/// Returns [`RepoErr::Cancelled`] when the current operation's token was cancelled.
pub fn cancellation_checkpoint() -> Result<()> {
    #[cfg(all(feature = "e2ee", any(unix, windows)))]
    if ACTIVE_SECRET_CANCELLATION
        .with(|active| active.borrow().as_ref().is_some_and(|probe| probe()))
    {
        return Err(RepoErr::Cancelled);
    }
    let cancelled = ACTIVE_CANCELLATION.with(|active| {
        active
            .borrow()
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    });
    if cancelled {
        return Err(RepoErr::Cancelled);
    }
    Ok(())
}

/// Add a scoped native session check while retaining the host's cancellation token.
#[cfg(all(feature = "e2ee", any(unix, windows)))]
pub(crate) fn with_secret_cancellation<T>(
    probe: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    operation: impl FnOnce() -> T,
) -> T {
    struct Scope(Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>);
    impl Drop for Scope {
        fn drop(&mut self) {
            ACTIVE_SECRET_CANCELLATION.with(|active| active.replace(self.0.take()));
        }
    }
    let _scope = Scope(ACTIVE_SECRET_CANCELLATION.with(|active| active.replace(Some(probe))));
    operation()
}

pub(crate) fn active_cancellation_token() -> Option<CancellationToken> {
    ACTIVE_CANCELLATION.with(|active| active.borrow().clone())
}

#[cfg(all(feature = "e2ee", any(unix, windows)))]
pub(crate) fn active_secret_cancellation_probe()
-> Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>> {
    ACTIVE_SECRET_CANCELLATION.with(|active| active.borrow().clone())
}

/// Snapshot of the current thread's cooperative cancellation context for propagation into
/// scoped worker threads.
#[derive(Clone, Default)]
pub struct CancellationContext {
    token: Option<CancellationToken>,
    #[cfg(all(feature = "e2ee", any(unix, windows)))]
    secret_probe: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl CancellationContext {
    /// Captures the active cancellation token (and native secret probe, if any) on the current thread.
    pub fn current() -> Self {
        Self {
            token: active_cancellation_token(),
            #[cfg(all(feature = "e2ee", any(unix, windows)))]
            secret_probe: active_secret_cancellation_probe(),
        }
    }

    /// Executes `operation` with this captured cancellation context installed on the current thread.
    pub fn run<T>(&self, operation: impl FnOnce() -> T) -> T {
        let run_with_token = || match &self.token {
            Some(token) => with_cancellation(token, operation),
            None => operation(),
        };
        #[cfg(all(feature = "e2ee", any(unix, windows)))]
        if let Some(probe) = &self.secret_probe {
            return with_secret_cancellation(probe.clone(), run_with_token);
        }
        run_with_token()
    }
}

const CONFIG_FILE: &str = "config.toml";
const HEAD_FILE: &str = "HEAD";
const MERGE_HEAD_FILE: &str = "MERGE_HEAD";
const ORIG_HEAD_FILE: &str = "ORIG_HEAD";
const DIR_REFS_HEADS: &str = "refs/heads";
const DIR_REFS_REMOTES: &str = "refs/remotes";
const DIR_REFS_TAGS: &str = "refs/tags";
const DIR_OBJECTS: &str = "objects";
const DIR_OBJECTS_PACK: &str = "objects/pack";
const DIR_STORE_FJALL: &str = "store/fjall";
const DIR_STORE_FILES: &str = "store/files";
const DIR_INDEX: &str = "index";
const DIR_LOCKS: &str = "locks";
const DIR_TMP: &str = "tmp";
const DIR_CACHE_REMOTE_OBJECT_PACK_INDEXES: &str = "cache/remote-object-pack-indexes";
const DIR_LOGS_REFS: &str = "logs/refs";
const DIR_LOGS_HEAD: &str = "logs/HEAD";
const SQLITE_DATABASE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const CONTENT_CLASS_SAMPLE_BYTES: usize = 8192;
const REMOTE_REF_READ_CONCURRENCY: usize = 5;
const REMOTE_EXTERNAL_PAYLOAD_PROBE_CONCURRENCY: usize = 5;
const REMOTE_OBJECT_PACK_VERSION: u32 = 1;
const REMOTE_OBJECT_PACK_MAGIC: &[u8] = b"graft-object-pack-v1\n";

#[cfg(all(feature = "e2ee", not(target_arch = "wasm32")))]
mod e2ee_pack;
#[cfg(all(feature = "e2ee", any(unix, windows)))]
mod e2ee_push;
mod fetch_boundary;
mod index_budget;
#[cfg(all(feature = "e2ee", not(target_arch = "wasm32")))]
pub(crate) use e2ee_pack::{VerifiedPack, split_verified_pack, verified_pack_file_topology};

#[derive(Debug, Error)]
pub enum RepoErr {
    #[error("repository is busy with another operation")]
    MutationBusy,

    #[error("repository mutation guard is no longer valid")]
    MutationFenceStale,
    #[error("invalid path history request: {0}")]
    InvalidPathHistory(String),

    #[error("operation cancelled")]
    Cancelled,

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to decode TOML: {0}")]
    TomlDe(#[from] toml::de::Error),

    #[error("failed to encode TOML: {0}")]
    TomlSer(#[from] toml::ser::Error),

    #[error("no .graft repository found from {0}")]
    NotFound(PathBuf),

    #[error("unsupported repository format version {actual}; expected {expected}")]
    UnsupportedFormat { expected: u32, actual: u32 },

    #[error("unsupported object format `{actual}`; expected `{expected}`")]
    UnsupportedObjectFormat {
        expected: &'static str,
        actual: String,
    },

    #[error("invalid ref name `{0}`")]
    InvalidRefName(String),

    #[error("cannot create ref `{reference}` because `{existing}` already exists")]
    RefNameConflict { reference: String, existing: String },

    #[error("invalid remote name `{0}`")]
    InvalidRemoteName(String),

    #[error("invalid HEAD contents: {0}")]
    InvalidHead(String),

    #[error("branch `{0}` does not exist")]
    BranchNotFound(String),

    #[error("branch `{0}` already exists")]
    BranchExists(String),

    #[error("cannot delete current branch `{0}`")]
    BranchIsCurrent(String),

    #[error("branch `{branch}` is not fully merged")]
    BranchNotMerged { branch: String, target: String },

    #[error("tag `{0}` already exists")]
    TagExists(String),

    #[error("tag `{0}` does not exist")]
    TagNotFound(String),

    #[error("remote `{0}` already exists")]
    RemoteExists(String),

    #[error("HEAD does not point at a commit yet")]
    UnbornHead,

    #[error("no changes added to commit")]
    NoStagedChanges,

    #[error("cannot commit with unresolved index conflicts")]
    UnresolvedConflicts,

    #[error("merge already in progress")]
    MergeInProgress,

    #[error("merge plan is stale: expected HEAD {expected:?}, found {actual:?}")]
    MergePlanStale {
        expected: Option<String>,
        actual: Option<String>,
    },

    #[error("no merge in progress")]
    NoMergeInProgress,

    #[error("pull target branch `{0}` is not the current branch")]
    NotCurrentBranch(String),

    #[error("commit `{0}` does not exist")]
    CommitNotFound(String),

    #[error("unknown revision `{0}`")]
    UnknownRevision(String),

    #[error("ambiguous revision `{0}`")]
    AmbiguousRevision(String),

    #[error("invalid revision `{0}`")]
    InvalidRevision(String),

    #[error("invalid refspec `{refspec}`: {message}")]
    InvalidRefspec { refspec: String, message: String },

    #[error("path `{path}` is outside repository worktree `{worktree}`")]
    PathOutsideWorktree { path: PathBuf, worktree: PathBuf },

    #[error("path `{0}` is not valid UTF-8")]
    NonUtf8Path(PathBuf),

    #[error("path `{path}` has an unsupported repository identity: {reason}")]
    UnsupportedPathIdentity { path: String, reason: &'static str },

    #[error("failed to load ignore rules: {0}")]
    Ignore(#[from] ignore::Error),

    #[error("path `{path}` does not exist in revision `{rev}`")]
    PathNotFoundInRevision { path: String, rev: String },

    #[error("path `{0}` is not tracked")]
    PathNotTracked(String),

    #[error("cannot record path move from `{from}` to `{to}`: {reason}")]
    InvalidPathMove {
        from: String,
        to: String,
        reason: &'static str,
    },

    #[error("path `{0}` is not a text artifact")]
    PathNotTextArtifact(String),

    #[error("path `{0}` is not an artifact")]
    PathNotArtifact(String),

    #[error("text diff content limit must be greater than zero")]
    InvalidTextDiffContentLimit,

    #[error("path `{0}` is not conflicted")]
    PathNotConflicted(String),

    #[error("remote `{0}` does not exist")]
    RemoteNotFound(String),

    #[error("remote `{remote}` has no branch `{branch}`")]
    RemoteBranchNotFound { remote: String, branch: String },

    #[error(
        "push rejected because remote `{remote}/{remote_branch}` is not an ancestor of local `{local_branch}`"
    )]
    NonFastForward {
        remote: String,
        local_branch: String,
        remote_branch: String,
    },

    #[error("remote ref `{remote}/{branch}` changed during push; fetch and retry")]
    RemoteRefChanged { remote: String, branch: String },

    #[error("invalid remote object `{path}`: {message}")]
    InvalidRemoteObject { path: String, message: String },

    #[error("unknown repository config key `{0}`")]
    UnknownConfigKey(String),

    #[error("invalid repository config value `{value}` for `{key}`: {message}")]
    InvalidConfigValue {
        key: String,
        value: String,
        message: String,
    },

    #[error(transparent)]
    Object(#[from] object::ObjectErr),

    #[error(transparent)]
    Remote(#[from] RemoteErr),
}

pub type Result<T> = std::result::Result<T, RepoErr>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Head {
    Branch { name: String },
    Detached { commit: String },
}

impl Head {
    pub fn branch(name: impl Into<String>) -> Self {
        Self::Branch { name: name.into() }
    }

    fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        if let Some(reference) = raw.strip_prefix("ref: ") {
            let branch = reference
                .strip_prefix("refs/heads/")
                .ok_or_else(|| RepoErr::InvalidHead(raw.to_string()))?;
            validate_ref_name(branch)?;
            Ok(Self::branch(branch))
        } else if raw.is_empty() {
            Err(RepoErr::InvalidHead(raw.to_string()))
        } else {
            Ok(Self::Detached { commit: raw.to_string() })
        }
    }

    pub(crate) fn serialize(&self) -> String {
        match self {
            Self::Branch { name } => format!("ref: refs/heads/{name}\n"),
            Self::Detached { commit } => format!("{commit}\n"),
        }
    }

    pub fn branch_name(&self) -> Option<&str> {
        match self {
            Self::Branch { name } => Some(name),
            Self::Detached { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchUpstream {
    pub remote: String,
    pub branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub target: Option<String>,
    pub current: bool,
    pub upstream: Option<BranchUpstream>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagInfo {
    pub name: String,
    pub object: String,
    pub target: String,
    pub annotated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteInfo {
    pub name: String,
    pub config: RemoteConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePruneOutcome {
    pub remote: String,
    pub branches: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchOutcome {
    pub remote: String,
    pub branch: String,
    pub head: String,
    pub commits: usize,
}

pub struct CloneFetch {
    pub fetch: FetchOutcome,
    remote: Arc<Remote>,
    _bundle: Option<tempfile::TempDir>,
}

impl CloneFetch {
    pub fn remote(&self) -> Arc<Remote> {
        self.remote.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchAllOutcome {
    pub remote: String,
    pub branches: Vec<FetchOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushOutcome {
    pub remote: String,
    pub local_branch: String,
    pub remote_branch: String,
    pub head: String,
    pub commits: usize,
    pub forced: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushAllOutcome {
    pub remote: String,
    pub branches: Vec<PushOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushRefspecBranch {
    pub local_branch: String,
    pub remote_branch: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteBranchRef {
    pub remote: String,
    pub branch: String,
    pub head: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteBranchHead {
    pub raw: Option<Bytes>,
    pub head: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemoteObjectPackIndex {
    version: u32,
    pack: String,
    objects: Vec<RemoteObjectPackEntry>,
    /// Commit ancestry advertised by this immutable pack.
    ///
    /// This is a disposable fetch hint, not repository truth. Older v1 indexes omit it and remain
    /// valid; object decoding and hash validation still define correctness after a pack arrives.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    commits: Vec<RemoteObjectPackCommit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemoteObjectPackEntry {
    id: object::ObjectId,
    offset: u64,
    len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RemoteObjectPackCommit {
    id: object::ObjectId,
    parents: Vec<object::ObjectId>,
}

#[derive(Debug, Default)]
struct RemoteObjectPackCache {
    indexes: Option<Vec<RemoteObjectPackIndex>>,
    packs: BTreeMap<String, Bytes>,
    pack_order: std::collections::VecDeque<String>,
    object_locations: BTreeMap<object::ObjectId, (usize, usize)>,
    pack_sizes: Vec<u64>,
    imported_packs: BTreeSet<String>,
    imported_commits: BTreeSet<object::ObjectId>,
    pending_payloads: BTreeMap<object::ObjectId, u64>,
    index_cache_dir: Option<PathBuf>,
}

fn remote_object_pack_extents(indexes: &[RemoteObjectPackIndex]) -> BTreeMap<&str, u64> {
    let mut extents = BTreeMap::<&str, u64>::new();
    for index in indexes {
        let extent = index
            .objects
            .iter()
            .filter_map(|entry| entry.offset.checked_add(entry.len))
            .max()
            .unwrap_or(0);
        let maximum = extents.entry(&index.pack).or_default();
        *maximum = (*maximum).max(extent);
    }
    extents
}

impl RemoteObjectPackCache {
    fn persistent(index_cache_dir: PathBuf) -> Self {
        Self {
            index_cache_dir: Some(index_cache_dir),
            ..Self::default()
        }
    }

    fn indexes(&mut self, remote: &crate::remote::Remote) -> Result<&[RemoteObjectPackIndex]> {
        if self.indexes.is_none() {
            let mut indexes =
                fetch_remote_object_pack_indexes(remote, self.index_cache_dir.as_deref())?;
            for index in &mut indexes {
                index
                    .objects
                    .sort_unstable_by(|left, right| left.id.cmp(&right.id));
            }
            // This is an advisory lookup, not an integrity proof. Canonical
            // object hashing below remains mandatory. Keep its extra identity
            // inventory bounded even for a larger remote index collection.
            if indexes
                .iter()
                .map(|index| index.objects.len())
                .sum::<usize>()
                <= 100_000
            {
                for (pack, index) in indexes.iter().enumerate() {
                    for (entry, object) in index.objects.iter().enumerate() {
                        self.object_locations
                            .entry(object.id.clone())
                            .or_insert((pack, entry));
                    }
                }
            }
            // Historical indexes may describe different portions of one pack.
            // Admit its combined extent, rather than depending on index order.
            let pack_extents = remote_object_pack_extents(&indexes);
            self.pack_sizes = indexes
                .iter()
                .map(|index| pack_extents[index.pack.as_str()])
                .collect();
            self.indexes = Some(indexes);
        }
        Ok(self.indexes.as_deref().expect("pack indexes initialized"))
    }

    fn locate_object(
        &mut self,
        remote: &crate::remote::Remote,
        id: &object::ObjectId,
    ) -> Result<Option<(String, u64, u64, u64)>> {
        self.indexes(remote)?;
        let indexes = self.indexes.as_ref().expect("pack indexes initialized");
        let location = self.object_locations.get(id).copied().or_else(|| {
            if !self.object_locations.is_empty() {
                return None;
            }
            indexes.iter().enumerate().find_map(|(pack, index)| {
                index
                    .objects
                    .binary_search_by(|entry| entry.id.cmp(id))
                    .ok()
                    .map(|entry| (pack, entry))
            })
        });
        Ok(location.map(|(pack, entry)| {
            let index = &indexes[pack];
            let object = &index.objects[entry];
            (
                index.pack.clone(),
                object.offset,
                object.len,
                self.pack_sizes[pack],
            )
        }))
    }

    fn cache_pack(&mut self, remote: &crate::remote::Remote, pack: String, bytes: Bytes) {
        self.pack_order.retain(|key| key != &pack);
        self.reserve_pack_bytes(remote, bytes.len());
        self.pack_order.push_back(pack.clone());
        self.packs.insert(pack, bytes);
    }

    fn reserve_pack_bytes(&mut self, remote: &crate::remote::Remote, length: usize) {
        if let Some(maximum) = remote.buffered_read_limit() {
            let mut retained: usize = self.packs.values().map(Bytes::len).sum();
            while retained > maximum.saturating_sub(length) {
                let Some(evicted) = self.pack_order.pop_front() else {
                    break;
                };
                if let Some(value) = self.packs.remove(&evicted) {
                    retained -= value.len();
                }
            }
        }
    }

    fn pack_bytes(&mut self, remote: &crate::remote::Remote, pack: &str) -> Result<Bytes> {
        if let Some(bytes) = self.packs.get(pack) {
            self.pack_order.retain(|key| key != pack);
            self.pack_order.push_back(pack.to_string());
            return Ok(bytes.clone());
        }
        let bytes = if let Some(maximum) = remote.buffered_read_limit() {
            let index = self
                .indexes(remote)?
                .iter()
                .position(|index| index.pack == pack)
                .ok_or_else(|| RepoErr::InvalidRemoteObject {
                    path: pack.into(),
                    message: "pack has no index".into(),
                })?;
            let size = usize::try_from(self.pack_sizes[index])
                .ok()
                .filter(|size| *size <= maximum)
                .ok_or_else(|| RepoErr::InvalidRemoteObject {
                    path: pack.into(),
                    message: "pack exceeds buffered read budget".into(),
                })?;
            // Reserve before downloading. The bounded, authenticated range can
            // never allocate more pack bytes than the admitted index extent;
            // an oversized/forged extent remains subject to the host budget.
            self.reserve_pack_bytes(remote, size);
            block_on_remote(remote.get_raw_range(pack, 0..size as u64))?
        } else {
            block_on_remote(remote.get_raw(pack))?.ok_or_else(|| RepoErr::InvalidRemoteObject {
                path: pack.to_string(),
                message: "missing pack object".to_string(),
            })?
        };
        self.cache_pack(remote, pack.to_string(), bytes.clone());
        Ok(bytes)
    }

    fn prefetch_packs(
        &mut self,
        remote: &crate::remote::Remote,
        packs: &BTreeSet<String>,
    ) -> Result<usize> {
        let missing = packs
            .iter()
            .filter(|pack| !self.packs.contains_key(*pack))
            .cloned()
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return Ok(0);
        }

        let prefetch_trace = crate::trace::PushTraceSpan::new("remote_pack_prefetch");
        if remote.buffered_read_limit().is_some() {
            self.packs.clear();
            self.pack_order.clear();
        }
        let mut fetched = match block_on_remote(remote.get_raw_bundle(&missing))? {
            ReadBundleOutcome::Downloaded(objects) => objects,
            ReadBundleOutcome::Unsupported => block_on_remote(async {
                stream::iter(missing.iter().cloned())
                    .map(|path| async move {
                        Ok::<_, RemoteErr>((path.clone(), remote.get_raw(&path).await?))
                    })
                    .buffer_unordered(REMOTE_REF_READ_CONCURRENCY)
                    .try_filter_map(
                        |(path, bytes)| async move { Ok(bytes.map(|bytes| (path, bytes))) },
                    )
                    .try_collect::<BTreeMap<_, _>>()
                    .await
            })?,
        };
        let mut fetched_bytes = 0_u64;
        for pack in &missing {
            let bytes = fetched
                .remove(pack)
                .ok_or_else(|| RepoErr::InvalidRemoteObject {
                    path: pack.clone(),
                    message: "missing pack object".to_string(),
                })?;
            fetched_bytes += bytes.len() as u64;
            self.cache_pack(remote, pack.clone(), bytes);
        }
        prefetch_trace.finish(&[("packs", missing.len() as u64), ("bytes", fetched_bytes)]);
        Ok(missing.len())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullOutcome {
    pub remote: String,
    pub remote_branch: String,
    pub local_branch: String,
    pub head: String,
    pub commits: usize,
    pub merge: MergeOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullPlan {
    pub remote: String,
    pub remote_branch: String,
    pub local_branch: String,
    pub fetch: FetchOutcome,
    pub merge: MergePlan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MergeOutcome {
    FastForward {
        from: Option<String>,
        to: String,
    },
    AlreadyUpToDate {
        head: String,
    },
    Merged {
        head: String,
        target: String,
        merge_base: Option<String>,
        staged: Vec<String>,
        conflicted: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePlan {
    pub rev: String,
    pub target: String,
    pub checkout: CheckoutPlan,
    pub outcome: MergeOutcome,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<index::Index>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeAbortPlan {
    pub target: String,
    pub checkout: CheckoutPlan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitObject {
    pub id: String,
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    pub message: String,
    pub timestamp_ms: u64,

    #[serde(default)]
    pub files: BTreeMap<String, CommitFileState>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub artifacts: BTreeMap<String, CommitArtifactState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<CommitPathChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<CommitTableSummary>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub changed_tables: usize,
}

/// Lightweight commit metadata that never hydrates the commit tree or blob payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCommitSummary {
    pub id: String,
    pub parents: Vec<String>,
    pub message: String,
    pub timestamp_ms: u64,
    /// Present for commits written by versions that persist path counts in the commit object.
    pub path_changes: Option<CommitPathChangeCounts>,
    pub path_counts_complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<CommitTableSummary>,
    pub changed_tables: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoHistorySummaryPage {
    pub commits: Vec<RepoCommitSummary>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

/// One bounded page of paths changed from a commit's first parent to the commit.
///
/// Root commits compare against an empty tree and therefore have no `parent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCommitChangedPathsPage {
    pub revision: String,
    pub parent: Option<String>,
    pub paths: Vec<CommitPathChange>,
    pub total_changed_paths: usize,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitPathChange {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
    pub change: RepoFileChange,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitFileState {
    pub volume: VolumeId,
    pub snapshot: RepoSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RepoTrackedPathState {
    File(CommitFileState),
    Artifact(CommitArtifactState),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommitArtifactState {
    File {
        kind: RepoTrackedPathKind,
        oid: object::ObjectId,
        content_hash: object::ObjectId,
        size: u64,
    },
    LargeFile {
        kind: RepoTrackedPathKind,
        oid: object::ObjectId,
        content_hash: object::ObjectId,
        size: u64,
    },
}

impl CommitArtifactState {
    pub fn kind(&self) -> RepoTrackedPathKind {
        match self {
            Self::File { kind, .. } | Self::LargeFile { kind, .. } => *kind,
        }
    }

    pub fn oid(&self) -> &object::ObjectId {
        match self {
            Self::File { oid, .. } | Self::LargeFile { oid, .. } => oid,
        }
    }

    pub fn content_hash(&self) -> &object::ObjectId {
        match self {
            Self::File { content_hash, .. } | Self::LargeFile { content_hash, .. } => content_hash,
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            Self::File { size, .. } | Self::LargeFile { size, .. } => *size,
        }
    }

    pub fn is_large(&self) -> bool {
        matches!(self, Self::LargeFile { .. })
    }
}

fn artifact_tracked_path_kind(state: &CommitArtifactState) -> RepoTrackedPathKind {
    state.kind()
}

fn artifact_diff_kind(
    before: Option<&CommitArtifactState>,
    after: Option<&CommitArtifactState>,
) -> RepoTrackedPathKind {
    after
        .or(before)
        .map_or(RepoTrackedPathKind::BinaryFile, artifact_tracked_path_kind)
}

fn artifact_tracked_path_storage(state: &CommitArtifactState) -> RepoPathStorage {
    match state {
        CommitArtifactState::File { .. } => RepoPathStorage::Inline,
        CommitArtifactState::LargeFile { .. } => RepoPathStorage::External,
    }
}

fn artifact_diff_storage(
    before: Option<&CommitArtifactState>,
    after: Option<&CommitArtifactState>,
) -> RepoPathStorage {
    after
        .or(before)
        .map_or(RepoPathStorage::Inline, artifact_tracked_path_storage)
}

fn default_path_storage(kind: RepoTrackedPathKind) -> RepoPathStorage {
    match kind {
        RepoTrackedPathKind::SqliteDatabase => RepoPathStorage::SqliteSnapshot,
        RepoTrackedPathKind::TextFile => RepoPathStorage::Inline,
        RepoTrackedPathKind::BinaryFile => RepoPathStorage::External,
    }
}

fn repo_path_kind_from_object_kind(kind: object::FileContentKind) -> RepoTrackedPathKind {
    match kind {
        object::FileContentKind::TextFile => RepoTrackedPathKind::TextFile,
        object::FileContentKind::BinaryFile => RepoTrackedPathKind::BinaryFile,
    }
}

fn object_kind_from_repo_path_kind(kind: RepoTrackedPathKind) -> object::FileContentKind {
    match kind {
        RepoTrackedPathKind::TextFile => object::FileContentKind::TextFile,
        RepoTrackedPathKind::SqliteDatabase | RepoTrackedPathKind::BinaryFile => {
            object::FileContentKind::BinaryFile
        }
    }
}

fn tracked_file_entry(
    path: String,
    stage: index::IndexStage,
    file: &CommitFileState,
) -> RepoTrackedPathEntry {
    let blob = object::Object::Blob(object::BlobObject::SqliteSnapshot(sqlite_snapshot_blob(
        file,
    )));
    RepoTrackedPathEntry {
        path,
        stage,
        kind: RepoTrackedPathKind::SqliteDatabase,
        storage: RepoPathStorage::SqliteSnapshot,
        mode: Some(object::TreeEntryMode::SqliteDatabase),
        oid: Some(blob.id()),
        size: None,
        page_count: Some(file.snapshot.page_count),
    }
}

fn tracked_artifact_entry(
    path: String,
    stage: index::IndexStage,
    artifact: &CommitArtifactState,
) -> RepoTrackedPathEntry {
    let kind = artifact_tracked_path_kind(artifact);
    RepoTrackedPathEntry {
        path,
        stage,
        kind,
        storage: artifact_tracked_path_storage(artifact),
        mode: Some(object::TreeEntryMode::Regular),
        oid: Some(artifact.oid().clone()),
        size: Some(artifact.size()),
        page_count: None,
    }
}

fn tracked_index_entry(entry: &index::IndexEntry) -> Option<RepoTrackedPathEntry> {
    if let Some(file) = &entry.file {
        let mut tracked = tracked_file_entry(entry.path.clone(), entry.stage, file);
        tracked.mode = entry.mode;
        tracked.oid = entry.oid.clone().or(tracked.oid);
        Some(tracked)
    } else if let Some(artifact) = &entry.artifact {
        let mut tracked = tracked_artifact_entry(entry.path.clone(), entry.stage, artifact);
        tracked.mode = entry.mode;
        tracked.oid = entry.oid.clone().or(tracked.oid);
        Some(tracked)
    } else {
        None
    }
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiff {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub paths: Vec<RepoPathDiff>,
    pub files: Vec<RepoFileDiff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<RepoArtifactDiff>,
}

impl RepoDiff {
    pub fn refresh_paths(&mut self) {
        self.paths = repo_diff_paths(&self.files, &self.artifacts);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPathDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
    pub change: RepoFileChange,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoFileDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
    pub change: RepoFileChange,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
    pub from: Option<CommitFileState>,
    pub to: Option<CommitFileState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<RepoWorktreeFileState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoWorktreeFileState {
    pub page_count: PageCount,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoArtifactDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
    pub change: RepoFileChange,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
    pub from: Option<CommitArtifactState>,
    pub to: Option<CommitArtifactState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoTextContentDiff {
    pub path: String,
    pub change: RepoFileChange,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
    pub before: RepoTextContentState,
    pub after: RepoTextContentState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPathContent {
    pub revision: String,
    pub path: String,
    pub kind: Option<RepoTrackedPathKind>,
    pub storage: Option<RepoPathStorage>,
    pub content: RepoPathContentState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RepoPathContentState {
    Absent,
    Utf8 {
        content: String,
        size: u64,
        content_hash: object::ObjectId,
    },
    TooLarge {
        size: u64,
        content_hash: object::ObjectId,
    },
    MissingPayload {
        size: u64,
        content_hash: object::ObjectId,
    },
    InvalidUtf8 {
        size: u64,
        content_hash: object::ObjectId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RepoTextContentState {
    Absent,
    Utf8 {
        content: String,
        size: u64,
        content_hash: object::ObjectId,
    },
    Base64 {
        content: String,
        size: u64,
        content_hash: object::ObjectId,
    },
    TooLarge {
        size: u64,
        content_hash: object::ObjectId,
    },
    MissingPayload {
        size: u64,
        content_hash: object::ObjectId,
    },
    InvalidUtf8 {
        size: u64,
        content_hash: object::ObjectId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoFileChange {
    Added,
    Deleted,
    Modified,
    Renamed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetMode {
    Soft,
    Mixed,
    Hard,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetOutcome {
    pub target: String,
    pub mode: ResetMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetPlan {
    pub rev: String,
    pub target: String,
    pub mode: ResetMode,
    pub checkout: CheckoutPlan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutFileOutcome {
    pub target: String,
    pub path: String,
    pub state: CommitFileState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutFilePlan {
    pub target: String,
    pub path: String,
    pub state: CommitFileState,
    pub entry: index::IndexEntry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutArtifactOutcome {
    pub target: String,
    pub path: String,
    pub state: CommitArtifactState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutArtifactPlan {
    pub target: String,
    pub path: String,
    pub state: CommitArtifactState,
    pub entry: index::IndexEntry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutPlan {
    pub target: Option<String>,
    pub files: BTreeMap<String, CommitFileState>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub artifacts: BTreeMap<String, CommitArtifactState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchNewBranchPlan {
    pub branch: BranchInfo,
    pub checkout: CheckoutPlan,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoSnapshot {
    pub page_count: PageCount,
    pub ranges: Vec<RepoLogRange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoLogRange {
    pub log: LogId,
    pub start: LSN,
    pub end: LSN,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<RepoStorageCommit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoStorageCommit {
    pub lsn: LSN,
    pub commit_hash: CommitHash,
}

impl RepoSnapshot {
    pub fn from_snapshot(snapshot: &Snapshot) -> Self {
        Self {
            page_count: snapshot.page_count,
            ranges: snapshot
                .iter()
                .map(|range| RepoLogRange {
                    log: range.log.clone(),
                    start: *range.lsns.start(),
                    end: *range.lsns.end(),
                    commits: Vec::new(),
                })
                .collect(),
        }
    }

    pub fn to_snapshot(&self) -> Snapshot {
        let Some((first, rest)) = self.ranges.split_first() else {
            return Snapshot::empty();
        };

        let mut snapshot =
            Snapshot::new(first.log.clone(), first.start..=first.end, self.page_count);
        for range in rest {
            snapshot.append(range.log.clone(), range.start..=range.end);
        }
        snapshot
    }

    pub fn expected_commit_count(&self) -> u64 {
        self.ranges
            .iter()
            .map(|range| (range.start..=range.end).len())
            .sum()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoStatus {
    pub worktree: PathBuf,
    pub graft_dir: PathBuf,
    pub repository_format_version: u32,
    pub head: Head,
    pub head_target: Option<String>,
    pub merge_head: Option<String>,
    pub orig_head: Option<String>,
    pub dirty: bool,
    #[serde(default)]
    pub has_unstaged_changes: bool,
    #[serde(default)]
    pub has_staged_changes: bool,
    #[serde(default)]
    pub has_conflicts: bool,
    #[serde(default)]
    pub work_in_progress: bool,
    #[serde(default)]
    pub counts: RepoStatusCounts,
    #[serde(default)]
    pub paths: Vec<RepoStatusPath>,
    #[serde(default)]
    pub unstaged: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unstaged_changes: Vec<RepoWorktreeChange>,
    pub staged: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staged_changes: Vec<RepoStagedChange>,
    pub conflicted: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicted_changes: Vec<RepoConflictChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_diagnostics: Vec<RepoPathDiagnostic>,
    pub branches: Vec<BranchInfo>,
    pub remotes: Vec<RemoteInfo>,
    pub upstream: Option<BranchUpstream>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_status: Option<RepoUpstreamStatus>,
    #[serde(default)]
    pub ahead: usize,
    #[serde(default)]
    pub behind: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPathDiagnostic {
    pub path: String,
    pub status: RepoPathDiagnosticStatus,
    pub operation: String,
    pub protected_by_index: bool,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoPathDiagnosticStatus {
    Skipped,
    Corrupt,
    AnalysisFailed,
}

impl RepoStatus {
    pub fn refresh_summary_flags(&mut self) {
        self.counts = RepoStatusCounts::from_status_parts(
            self.unstaged.len(),
            self.unstaged_changes.len(),
            self.staged.len(),
            self.staged_changes.len(),
            self.conflicted.len(),
            self.conflicted_changes.len(),
        );
        self.has_unstaged_changes = self.counts.unstaged > 0;
        self.has_staged_changes = self.counts.staged > 0;
        self.has_conflicts = self.counts.conflicted > 0;
        self.work_in_progress = self.has_unstaged_changes
            || self.has_staged_changes
            || self.has_conflicts
            || self.merge_head.is_some();
        self.dirty = self.has_unstaged_changes;
        self.paths = Self::status_paths_from_changes(
            &self.unstaged_changes,
            &self.staged_changes,
            &self.conflicted_changes,
        );
    }

    fn status_paths_from_changes(
        unstaged_changes: &[RepoWorktreeChange],
        staged_changes: &[RepoStagedChange],
        conflicted_changes: &[RepoConflictChange],
    ) -> Vec<RepoStatusPath> {
        #[derive(Default)]
        struct Builder {
            kind: Option<RepoTrackedPathKind>,
            storage: Option<RepoPathStorage>,
            unstaged_change: Option<RepoWorktreeChangeKind>,
            staged_change: Option<RepoFileChange>,
            previous_path: Option<String>,
            conflicted: bool,
        }

        fn kind_priority(kind: RepoTrackedPathKind) -> u8 {
            match kind {
                RepoTrackedPathKind::TextFile => 1,
                RepoTrackedPathKind::BinaryFile => 1,
                RepoTrackedPathKind::SqliteDatabase => 3,
            }
        }

        fn storage_priority(storage: RepoPathStorage) -> u8 {
            match storage {
                RepoPathStorage::Inline => 1,
                RepoPathStorage::External => 2,
                RepoPathStorage::SqliteSnapshot => 3,
            }
        }

        fn record_kind(target: &mut Option<RepoTrackedPathKind>, kind: RepoTrackedPathKind) {
            if target.is_none_or(|existing| kind_priority(kind) > kind_priority(existing)) {
                *target = Some(kind);
            }
        }

        fn record_storage(target: &mut Option<RepoPathStorage>, storage: RepoPathStorage) {
            if target.is_none_or(|existing| storage_priority(storage) > storage_priority(existing))
            {
                *target = Some(storage);
            }
        }

        let mut paths = BTreeMap::<String, Builder>::new();

        for change in unstaged_changes {
            let entry = paths.entry(change.path.clone()).or_default();
            record_kind(&mut entry.kind, change.kind);
            record_storage(&mut entry.storage, change.storage);
            entry.unstaged_change = Some(change.change);
        }

        for change in staged_changes {
            let entry = paths.entry(change.path.clone()).or_default();
            record_kind(&mut entry.kind, change.kind);
            record_storage(&mut entry.storage, change.storage);
            entry.staged_change = Some(change.change);
            entry.previous_path = change.previous_path.clone();
        }

        for change in conflicted_changes {
            let entry = paths.entry(change.path.clone()).or_default();
            record_kind(&mut entry.kind, change.kind);
            record_storage(&mut entry.storage, change.storage);
            entry.conflicted = true;
        }

        paths
            .into_iter()
            .filter_map(|(path, entry)| {
                entry.kind.map(|kind| {
                    let index_status = if entry.conflicted {
                        RepoStatusPathState::Unmerged
                    } else {
                        entry.staged_change.map_or(
                            RepoStatusPathState::None,
                            RepoStatusPathState::from_staged_change,
                        )
                    };
                    let worktree_status = if entry.conflicted {
                        RepoStatusPathState::Unmerged
                    } else {
                        entry.unstaged_change.map_or(
                            RepoStatusPathState::None,
                            RepoStatusPathState::from_worktree_change,
                        )
                    };
                    let code = RepoStatusPathState::code(index_status, worktree_status);
                    RepoStatusPath {
                        path,
                        previous_path: entry.previous_path,
                        kind,
                        storage: entry.storage.unwrap_or_else(|| default_path_storage(kind)),
                        index_status,
                        worktree_status,
                        code,
                        unstaged_change: entry.unstaged_change,
                        staged_change: entry.staged_change,
                        conflicted: entry.conflicted,
                    }
                })
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStatusCounts {
    pub unstaged: usize,
    pub staged: usize,
    pub conflicted: usize,
}

impl RepoStatusCounts {
    fn from_status_parts(
        unstaged: usize,
        unstaged_changes: usize,
        staged: usize,
        staged_changes: usize,
        conflicted: usize,
        conflicted_changes: usize,
    ) -> Self {
        Self {
            unstaged: unstaged.max(unstaged_changes),
            staged: staged.max(staged_changes),
            conflicted: conflicted.max(conflicted_changes),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStatusPath {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
    pub index_status: RepoStatusPathState,
    pub worktree_status: RepoStatusPathState,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unstaged_change: Option<RepoWorktreeChangeKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_change: Option<RepoFileChange>,
    #[serde(default)]
    pub conflicted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoStatusPathState {
    None,
    Added,
    Modified,
    Deleted,
    Renamed,
    Untracked,
    Unmerged,
}

impl RepoStatusPathState {
    fn from_staged_change(change: RepoFileChange) -> Self {
        match change {
            RepoFileChange::Added => Self::Added,
            RepoFileChange::Deleted => Self::Deleted,
            RepoFileChange::Modified => Self::Modified,
            RepoFileChange::Renamed => Self::Renamed,
        }
    }

    fn from_worktree_change(change: RepoWorktreeChangeKind) -> Self {
        match change {
            RepoWorktreeChangeKind::Deleted => Self::Deleted,
            RepoWorktreeChangeKind::Modified => Self::Modified,
            RepoWorktreeChangeKind::Untracked => Self::Untracked,
        }
    }

    fn code(index: Self, worktree: Self) -> String {
        if index == Self::Unmerged || worktree == Self::Unmerged {
            return "UU".to_string();
        }
        if index == Self::None && worktree == Self::Untracked {
            return "??".to_string();
        }
        format!("{}{}", index.index_code(), worktree.worktree_code())
    }

    fn index_code(self) -> char {
        match self {
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Modified => 'M',
            Self::Renamed => 'R',
            Self::None | Self::Untracked | Self::Unmerged => ' ',
        }
    }

    fn worktree_code(self) -> char {
        match self {
            Self::Deleted => 'D',
            Self::Modified => 'M',
            Self::Untracked => '?',
            Self::None | Self::Added | Self::Renamed | Self::Unmerged => ' ',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoArtifactAudit {
    pub artifacts: usize,
    pub external_payloads: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<RepoArtifactAuditIssue>,
}

impl RepoArtifactAudit {
    pub fn ok(&self) -> bool {
        self.issues.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoArtifactRepairOutcome {
    pub remote: String,
    pub fetched_objects: usize,
    pub fetched_external_payloads: usize,
    pub before: RepoArtifactAudit,
    pub after: RepoArtifactAudit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLargeFileFetchOutcome {
    pub remote: String,
    pub target: String,
    pub external_payloads: usize,
    pub already_present_payloads: usize,
    pub fetched_payloads: usize,
    pub fetched_bytes: u64,
    pub files: Vec<RepoLargeFileFetchEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLargeFileFetchEntry {
    pub content_hash: object::ObjectId,
    pub size: u64,
    pub store_path: String,
    pub status: RepoLargeFileFetchStatus,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoLargeFileFetchStatus {
    Present,
    Fetched,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLargeFileStatusOutcome {
    pub target: String,
    pub external_payloads: usize,
    pub present_payloads: usize,
    pub missing_payloads: usize,
    pub invalid_payloads: usize,
    pub present_bytes: u64,
    pub missing_bytes: u64,
    pub invalid_bytes: u64,
    pub files: Vec<RepoLargeFileStatusEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLargeFileStatusEntry {
    pub content_hash: object::ObjectId,
    pub size: u64,
    pub store_path: String,
    pub status: RepoLargeFileStatusState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoLargeFileStatusState {
    Present,
    Missing,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLargeFilePruneOutcome {
    pub dry_run: bool,
    pub referenced_payloads: usize,
    pub candidate_payloads: usize,
    pub candidate_bytes: u64,
    pub pruned_payloads: usize,
    pub pruned_bytes: u64,
    pub files: Vec<RepoLargeFilePruneEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLargeFilePruneEntry {
    pub content_hash: object::ObjectId,
    pub size: u64,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoArtifactAuditIssue {
    pub path: String,
    pub kind: RepoArtifactAuditIssueKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oid: Option<object::ObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<object::ObjectId>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoArtifactAuditIssueKind {
    MissingObject,
    InvalidObject,
    MissingExternalPayload,
    InvalidExternalPayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoTrackedPath {
    pub path: String,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_count: Option<PageCount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoTrackedPathDetail {
    pub path: String,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_count: Option<PageCount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oid: Option<object::ObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<object::ObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_present: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_payload_present: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoTrackedPathEntry {
    pub path: String,
    pub stage: index::IndexStage,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<object::TreeEntryMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oid: Option<object::ObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_count: Option<PageCount>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoTrackedPathKind {
    SqliteDatabase,
    TextFile,
    BinaryFile,
}

impl Display for RepoTrackedPathKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SqliteDatabase => f.write_str("sqlite_database"),
            Self::TextFile => f.write_str("text_file"),
            Self::BinaryFile => f.write_str("binary_file"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoPathStorage {
    SqliteSnapshot,
    Inline,
    External,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoUpstreamStatus {
    pub remote: String,
    pub branch: String,
    pub local: String,
    pub remote_target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub common_ancestor: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub state: RepoUpstreamState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoUpstreamState {
    UpToDate,
    Ahead,
    Behind,
    Diverged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoWorktreeChange {
    pub path: String,
    pub change: RepoWorktreeChangeKind,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStagedChange {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
    pub change: RepoFileChange,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoConflictChange {
    pub path: String,
    pub kind: RepoTrackedPathKind,
    pub storage: RepoPathStorage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoWorktreeChangeKind {
    Modified,
    Deleted,
    Untracked,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WorktreeState {
    #[serde(default)]
    dirty: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deleted: Vec<String>,
}

#[derive(Clone)]
pub struct Repository {
    worktree: PathBuf,
    graft_dir: PathBuf,
    remote_credentials: RemoteCredentials,
    user_identity: Option<UserConfig>,
}

impl fmt::Debug for Repository {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Repository")
            .field("worktree", &self.worktree)
            .field("graft_dir", &self.graft_dir)
            .field("remote_credentials", &self.remote_credentials)
            .field("user_identity", &self.user_identity)
            .finish()
    }
}

impl PartialEq for Repository {
    fn eq(&self, other: &Self) -> bool {
        self.worktree == other.worktree && self.graft_dir == other.graft_dir
    }
}

impl Eq for Repository {}

impl Repository {
    pub fn init(worktree: impl AsRef<Path>) -> Result<Self> {
        let worktree = worktree.as_ref();
        fs::create_dir_all(worktree)?;

        let worktree = fs::canonicalize(worktree)?;
        let graft_dir = worktree.join(GRAFT_DIR);
        let repo = Self {
            worktree,
            graft_dir,
            remote_credentials: RemoteCredentials::environment(),
            user_identity: None,
        };

        #[cfg(any(unix, windows))]
        let _mutation = {
            fs::create_dir_all(&repo.graft_dir)?;
            repo.mutation_guard()?
        };

        repo.create_layout()?;

        if !repo.config_path().exists() {
            repo.write_config(&RepoConfig::default())?;
        } else {
            repo.ensure_supported_format()?;
        }

        if !repo.head_path().exists() {
            let default_branch = repo.config()?.core.default_branch;
            repo.write_head(&Head::branch(default_branch))?;
        }

        Ok(repo)
    }

    pub fn init_for_file(path: impl AsRef<Path>) -> Result<Self> {
        Self::init(worktree_for_file(path.as_ref()))
    }

    pub fn open(worktree: impl AsRef<Path>) -> Result<Self> {
        let worktree = fs::canonicalize(worktree)?;
        let graft_dir = worktree.join(GRAFT_DIR);
        if !graft_dir.is_dir() {
            return Err(RepoErr::NotFound(worktree));
        }

        let repo = Self {
            worktree,
            graft_dir,
            remote_credentials: RemoteCredentials::environment(),
            user_identity: None,
        };
        repo.ensure_supported_format()?;
        Ok(repo)
    }

    pub fn discover(start: impl AsRef<Path>) -> Result<Self> {
        let original = start.as_ref().to_path_buf();
        let mut current = normalize_discovery_start(start.as_ref())?;

        loop {
            let graft_dir = current.join(GRAFT_DIR);
            if graft_dir.is_dir() {
                return Self::open(&current);
            }

            if !current.pop() {
                return Err(RepoErr::NotFound(original));
            }
        }
    }

    pub fn discover_for_file(path: impl AsRef<Path>) -> Result<Self> {
        Self::discover(worktree_for_file(path.as_ref()))
    }

    pub fn worktree(&self) -> &Path {
        &self.worktree
    }

    pub fn graft_dir(&self) -> &Path {
        &self.graft_dir
    }

    pub fn store_dir(&self) -> PathBuf {
        self.graft_dir.join(DIR_STORE_FJALL)
    }

    pub fn file_store_dir(&self) -> PathBuf {
        self.graft_dir.join(DIR_STORE_FILES)
    }

    /// Returns this repository with the supplied in-memory remote credential policy.
    pub fn with_remote_credentials(mut self, remote_credentials: RemoteCredentials) -> Self {
        self.remote_credentials = remote_credentials;
        self
    }

    /// Returns this repository with an in-memory user identity override.
    pub fn with_user_identity(mut self, user_identity: Option<UserConfig>) -> Self {
        self.user_identity = user_identity;
        self
    }

    pub fn object_store(&self) -> object::LooseObjectStore {
        object::LooseObjectStore::new(self.graft_dir.join("objects"))
    }
}

impl Display for Head {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Head::Branch { name } => write!(f, "refs/heads/{name}"),
            Head::Detached { commit } => write!(f, "{commit}"),
        }
    }
}

fn branch_upstream_from_config(
    config: &RepoConfig,
    branch: &str,
) -> Result<Option<BranchUpstream>> {
    validate_ref_name(branch)?;
    let Some(branch_config) = config.branches.get(branch) else {
        return Ok(None);
    };
    let Some(remote) = &branch_config.remote else {
        return Ok(None);
    };
    let Some(merge) = &branch_config.merge else {
        return Ok(None);
    };

    validate_remote_name(remote)?;
    let branch = branch_from_merge_ref(merge)?;
    Ok(Some(BranchUpstream { remote: remote.clone(), branch }))
}

fn branch_merge_ref(branch: &str) -> String {
    format!("refs/heads/{branch}")
}

fn branch_from_merge_ref(merge: &str) -> Result<String> {
    let branch = merge.strip_prefix("refs/heads/").unwrap_or(merge);
    validate_ref_name(branch)?;
    Ok(branch.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn normalize_commit_table_summary(tables: Vec<CommitTableSummary>) -> Vec<CommitTableSummary> {
    let mut by_name = BTreeMap::<String, CommitTableSummary>::new();
    for table in tables {
        if table.name.is_empty() || table.inserts + table.deletes + table.updates == 0 {
            continue;
        }
        by_name
            .entry(table.name.clone())
            .and_modify(|entry| {
                entry.inserts += table.inserts;
                entry.deletes += table.deletes;
                entry.updates += table.updates;
            })
            .or_insert(table);
    }
    by_name.into_values().collect()
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    static NEXT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    static START_MS: OnceLock<u64> = OnceLock::new();
    let Some(parent) = path.parent() else {
        fs::write(path, bytes)?;
        return Ok(());
    };
    let start_ms = *START_MS.get_or_init(now_ms);
    let seq = NEXT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".graft-tmp-{start_ms}-{}-{seq}",
        std::process::id()
    ));
    if let Err(err) = fs::write(&tmp, bytes) {
        if err.kind() == std::io::ErrorKind::NotFound {
            fs::create_dir_all(parent)?;
            fs::write(&tmp, bytes)?;
        } else {
            return Err(err.into());
        }
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err.into())
        }
    }
}

fn reflog_line(old: Option<&str>, new: Option<&str>, actor: &str, message: &str) -> String {
    format!(
        "{} {} {} {} +0000\t{}\n",
        reflog_value(old),
        reflog_value(new),
        actor,
        now_ms(),
        sanitize_reflog_message(message)
    )
}

fn reflog_value(value: Option<&str>) -> &str {
    match value {
        Some(value) if !value.is_empty() => value,
        _ => NULL_OBJECT_ID,
    }
}

fn sanitize_reflog_message(message: &str) -> String {
    message
        .chars()
        .map(|ch| match ch {
            '\n' | '\r' | '\t' => ' ',
            ch => ch,
        })
        .collect()
}

fn sqlite_snapshot_blob(state: &CommitFileState) -> object::SqliteSnapshotBlob {
    object::SqliteSnapshotBlob {
        volume: state.volume.clone(),
        page_count: state.snapshot.page_count,
        ranges: state
            .snapshot
            .ranges
            .iter()
            .map(|range| object::SqliteSnapshotRange {
                log: range.log.clone(),
                start: range.start,
                end: range.end,
                commits: range
                    .commits
                    .iter()
                    .map(|commit| object::SqliteSnapshotCommit {
                        lsn: commit.lsn,
                        commit_hash: commit.commit_hash.clone(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn file_state_from_sqlite_snapshot_blob(blob: object::SqliteSnapshotBlob) -> CommitFileState {
    CommitFileState {
        volume: blob.volume,
        snapshot: RepoSnapshot {
            page_count: blob.page_count,
            ranges: blob
                .ranges
                .into_iter()
                .map(|range| RepoLogRange {
                    log: range.log,
                    start: range.start,
                    end: range.end,
                    commits: range
                        .commits
                        .into_iter()
                        .map(|commit| RepoStorageCommit {
                            lsn: commit.lsn,
                            commit_hash: commit.commit_hash,
                        })
                        .collect(),
                })
                .collect(),
        },
    }
}

fn artifact_state_from_blob(
    oid: object::ObjectId,
    blob: object::BlobObject,
) -> Result<CommitArtifactState> {
    match blob {
        object::BlobObject::File(blob) => {
            let content_hash = object::ObjectId::for_bytes(&blob.bytes);
            Ok(CommitArtifactState::File {
                kind: repo_path_kind_from_object_kind(blob.kind),
                oid,
                content_hash,
                size: blob.bytes.len() as u64,
            })
        }
        object::BlobObject::LargeFilePointer(blob) => Ok(CommitArtifactState::LargeFile {
            kind: repo_path_kind_from_object_kind(blob.kind),
            oid,
            content_hash: blob.content_hash,
            size: blob.size,
        }),
        object::BlobObject::SqliteSnapshot(_) => {
            Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                kind: "blob",
                message: "sqlite snapshot cannot be used as a regular artifact".to_string(),
            }))
        }
    }
}

fn validate_artifact_object_matches_state(
    state: &CommitArtifactState,
    object: &object::Object,
) -> Result<()> {
    match (state, object) {
        (
            CommitArtifactState::File { kind, content_hash, size, .. },
            object::Object::Blob(object::BlobObject::File(blob)),
        ) => {
            let actual_hash = object::ObjectId::for_bytes(&blob.bytes);
            if repo_path_kind_from_object_kind(blob.kind) == *kind
                && &actual_hash == content_hash
                && blob.bytes.len() as u64 == *size
            {
                Ok(())
            } else {
                Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                    kind: "blob",
                    message: format!(
                        "file blob metadata mismatch: expected kind {kind}, {size} byte(s), and hash {content_hash}, got kind {}, {} byte(s), and hash {actual_hash}",
                        repo_path_kind_from_object_kind(blob.kind),
                        blob.bytes.len()
                    ),
                }))
            }
        }
        (
            CommitArtifactState::LargeFile { kind, content_hash, size, .. },
            object::Object::Blob(object::BlobObject::LargeFilePointer(pointer)),
        ) => {
            if repo_path_kind_from_object_kind(pointer.kind) == *kind
                && &pointer.content_hash == content_hash
                && pointer.size == *size
            {
                Ok(())
            } else {
                Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                    kind: "blob",
                    message: format!(
                        "large file pointer mismatch: expected kind {kind}, {size} byte(s), and hash {content_hash}, got kind {}, {} byte(s), and hash {}",
                        repo_path_kind_from_object_kind(pointer.kind),
                        pointer.size,
                        pointer.content_hash
                    ),
                }))
            }
        }
        (CommitArtifactState::File { .. }, _) => {
            Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                kind: "blob",
                message: "artifact object is not a file blob".to_string(),
            }))
        }
        (CommitArtifactState::LargeFile { .. }, _) => {
            Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                kind: "blob",
                message: "artifact object is not a large file pointer".to_string(),
            }))
        }
    }
}

fn collect_large_file_payload_from_artifact(
    state: &CommitArtifactState,
    out: &mut BTreeSet<object::ObjectId>,
) {
    if let CommitArtifactState::LargeFile { content_hash, .. } = state {
        out.insert(content_hash.clone());
    }
}

fn large_file_content_relative_path(id: &object::ObjectId) -> String {
    let raw = id.as_str();
    format!("{DIR_STORE_FILES}/{}/{}", &raw[..2], &raw[2..])
}

fn validate_large_file_content(id: &object::ObjectId, size: u64, bytes: &[u8]) -> Result<()> {
    if bytes.len() as u64 != size {
        return Err(RepoErr::Object(object::ObjectErr::InvalidObject {
            kind: "large-file",
            message: format!(
                "external payload {id} size mismatch: expected {size}, got {}",
                bytes.len()
            ),
        }));
    }
    let actual = object::ObjectId::for_bytes(bytes);
    if actual != *id {
        return Err(RepoErr::Object(object::ObjectErr::ObjectIdMismatch {
            expected: id.clone(),
            actual,
        }));
    }
    Ok(())
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArtifactStatFingerprint {
    device: u64,
    inode: u64,
    size: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ArtifactStatCacheEntry {
    expected: object::ObjectId,
    fingerprint: ArtifactStatFingerprint,
    matches: bool,
}

#[cfg(unix)]
static ARTIFACT_STAT_CACHE: OnceLock<Mutex<HashMap<PathBuf, ArtifactStatCacheEntry>>> =
    OnceLock::new();

#[cfg(unix)]
fn artifact_stat_fingerprint(metadata: &fs::Metadata) -> ArtifactStatFingerprint {
    ArtifactStatFingerprint {
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.len(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

#[cfg(unix)]
fn cached_artifact_match(
    path: &Path,
    expected: &object::ObjectId,
    fingerprint: ArtifactStatFingerprint,
) -> Option<bool> {
    let cache = ARTIFACT_STAT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cache = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache
        .get(path)
        .filter(|entry| entry.expected == *expected && entry.fingerprint == fingerprint)
        .map(|entry| entry.matches)
}

#[cfg(unix)]
fn cache_artifact_match(
    path: &Path,
    expected: &object::ObjectId,
    fingerprint: ArtifactStatFingerprint,
    matches: bool,
) {
    let cache = ARTIFACT_STAT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.len() >= ARTIFACT_STAT_CACHE_MAX_ENTRIES && !cache.contains_key(path) {
        cache.clear();
    }
    cache.insert(
        path.to_path_buf(),
        ArtifactStatCacheEntry {
            expected: expected.clone(),
            fingerprint,
            matches,
        },
    );
}

fn artifact_file_matches(path: &Path, expected: &CommitArtifactState) -> Result<Option<bool>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                return Ok(Some(false));
            }
            if metadata.len() != expected.size() {
                return Ok(Some(false));
            }
            #[cfg(unix)]
            let fingerprint = artifact_stat_fingerprint(&metadata);
            #[cfg(unix)]
            if let Some(matches) = cached_artifact_match(path, expected.content_hash(), fingerprint)
            {
                return Ok(Some(matches));
            }
            let bytes = fs::read(path)?;
            let matches = object::ObjectId::for_bytes(&bytes) == *expected.content_hash();
            #[cfg(unix)]
            if fs::symlink_metadata(path)
                .ok()
                .filter(|metadata| metadata.file_type().is_file())
                .is_some_and(|metadata| artifact_stat_fingerprint(&metadata) == fingerprint)
            {
                cache_artifact_match(path, expected.content_hash(), fingerprint, matches);
            }
            Ok(Some(matches))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn check_tracked_artifacts_chunk(
    worktree: &Path,
    chunk: &[(&String, &CommitArtifactState)],
) -> Result<
    Vec<(
        String,
        RepoWorktreeChangeKind,
        RepoTrackedPathKind,
        RepoPathStorage,
    )>,
> {
    let mut results = Vec::new();
    #[cfg(unix)]
    let mut stat_candidates: Vec<(
        &String,
        &CommitArtifactState,
        PathBuf,
        ArtifactStatFingerprint,
    )> = Vec::new();
    #[cfg(not(unix))]
    let mut hash_candidates: Vec<(&String, &CommitArtifactState, PathBuf)> = Vec::new();

    for &(path, expected) in chunk {
        let physical_path = worktree.join(path);
        match fs::symlink_metadata(&physical_path) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    results.push((
                        path.clone(),
                        RepoWorktreeChangeKind::Deleted,
                        artifact_tracked_path_kind(expected),
                        artifact_tracked_path_storage(expected),
                    ));
                } else if metadata.len() != expected.size() {
                    results.push((
                        path.clone(),
                        RepoWorktreeChangeKind::Modified,
                        artifact_tracked_path_kind(expected),
                        artifact_tracked_path_storage(expected),
                    ));
                } else {
                    #[cfg(unix)]
                    stat_candidates.push((
                        path,
                        expected,
                        physical_path,
                        artifact_stat_fingerprint(&metadata),
                    ));
                    #[cfg(not(unix))]
                    hash_candidates.push((path, expected, physical_path));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                results.push((
                    path.clone(),
                    RepoWorktreeChangeKind::Deleted,
                    artifact_tracked_path_kind(expected),
                    artifact_tracked_path_storage(expected),
                ));
            }
            Err(err) => return Err(err.into()),
        }
    }

    #[cfg(unix)]
    {
        let mut misses = Vec::new();
        if !stat_candidates.is_empty() {
            let cache = ARTIFACT_STAT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
            let guard = cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (path, expected, physical_path, fingerprint) in stat_candidates {
                if let Some(entry) = guard.get(&physical_path)
                    && entry.expected == *expected.content_hash()
                    && entry.fingerprint == fingerprint
                {
                    if !entry.matches {
                        results.push((
                            path.clone(),
                            RepoWorktreeChangeKind::Modified,
                            artifact_tracked_path_kind(expected),
                            artifact_tracked_path_storage(expected),
                        ));
                    }
                } else {
                    misses.push((path, expected, physical_path, fingerprint));
                }
            }
        }
        if !misses.is_empty() {
            let mut new_entries = Vec::with_capacity(misses.len());
            for (path, expected, physical_path, fingerprint) in misses {
                let bytes = match fs::read(&physical_path) {
                    Ok(bytes) => bytes,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        results.push((
                            path.clone(),
                            RepoWorktreeChangeKind::Deleted,
                            artifact_tracked_path_kind(expected),
                            artifact_tracked_path_storage(expected),
                        ));
                        continue;
                    }
                    Err(err) => return Err(err.into()),
                };
                let matches = object::ObjectId::for_bytes(&bytes) == *expected.content_hash();
                if !matches {
                    results.push((
                        path.clone(),
                        RepoWorktreeChangeKind::Modified,
                        artifact_tracked_path_kind(expected),
                        artifact_tracked_path_storage(expected),
                    ));
                }
                if fs::symlink_metadata(&physical_path)
                    .ok()
                    .filter(|metadata| metadata.file_type().is_file())
                    .is_some_and(|metadata| artifact_stat_fingerprint(&metadata) == fingerprint)
                {
                    new_entries.push((
                        physical_path,
                        ArtifactStatCacheEntry {
                            expected: expected.content_hash().clone(),
                            fingerprint,
                            matches,
                        },
                    ));
                }
            }
            if !new_entries.is_empty() {
                let cache = ARTIFACT_STAT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
                let mut guard = cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.len() + new_entries.len() >= ARTIFACT_STAT_CACHE_MAX_ENTRIES {
                    guard.clear();
                }
                for (physical_path, entry) in new_entries {
                    guard.insert(physical_path, entry);
                }
            }
        }
    }

    #[cfg(not(unix))]
    for (path, expected, physical_path) in hash_candidates {
        let bytes = match fs::read(&physical_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                results.push((
                    path.clone(),
                    RepoWorktreeChangeKind::Deleted,
                    artifact_tracked_path_kind(expected),
                    artifact_tracked_path_storage(expected),
                ));
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        if object::ObjectId::for_bytes(&bytes) != *expected.content_hash() {
            results.push((
                path.clone(),
                RepoWorktreeChangeKind::Modified,
                artifact_tracked_path_kind(expected),
                artifact_tracked_path_storage(expected),
            ));
        }
    }

    Ok(results)
}

fn validate_commit_file_state(state: &CommitFileState) -> Result<()> {
    for range in &state.snapshot.ranges {
        let expected_count = (range.start..=range.end).len();
        if range.commits.len() as u64 != expected_count {
            return Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                kind: "sqlite-snapshot",
                message: format!(
                    "range {:?} {}..={} has {} storage commit hashes; expected {}",
                    range.log,
                    range.start,
                    range.end,
                    range.commits.len(),
                    expected_count
                ),
            }));
        }

        for (commit, expected_lsn) in range.commits.iter().zip((range.start..=range.end).iter()) {
            if commit.lsn != expected_lsn {
                return Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                    kind: "sqlite-snapshot",
                    message: format!(
                        "range {:?} {}..={} has storage commit hash for LSN {}; expected {}",
                        range.log, range.start, range.end, commit.lsn, expected_lsn
                    ),
                }));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn repo_snapshot_with_test_hashes(snapshot: &Snapshot) -> RepoSnapshot {
    RepoSnapshot {
        page_count: snapshot.page_count,
        ranges: snapshot
            .iter()
            .map(|range| RepoLogRange {
                log: range.log.clone(),
                start: *range.lsns.start(),
                end: *range.lsns.end(),
                commits: range
                    .lsns
                    .iter()
                    .map(|lsn| RepoStorageCommit {
                        lsn,
                        commit_hash: CommitHash::testonly_random(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn commit_parent_ids(commit: &CommitObject) -> Vec<String> {
    if commit.parents.is_empty() {
        commit.parent.iter().cloned().collect()
    } else {
        commit.parents.clone()
    }
}

fn block_on_remote<T>(
    future: impl std::future::Future<Output = std::result::Result<T, RemoteErr>>,
) -> Result<T> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        // HTTP clients are shared with snapshot hydration. Their connection
        // drivers must keep running after a synchronous repository call ends,
        // including while another executor uses or drops the pooled client.
        // One process-wide worker also bounds the cost across SDK sessions.
        static REMOTE_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        let runtime = match REMOTE_RUNTIME.get() {
            Some(runtime) => runtime,
            None => {
                let candidate = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .thread_name("graft-repository-io")
                    .enable_all()
                    .build()?;
                REMOTE_RUNTIME.get_or_init(|| candidate)
            }
        };
        if let Some(cancellation) = active_cancellation_token() {
            return runtime.block_on(async {
                tokio::select! {
                    result = future => Ok(result?),
                    () = wait_for_cancellation(cancellation) => Err(RepoErr::Cancelled),
                }
            });
        }
        Ok(runtime.block_on(future)?)
    }
    #[cfg(target_arch = "wasm32")]
    {
        thread_local! {
            static REMOTE_RUNTIME: RefCell<Option<tokio::runtime::Runtime>> = const { RefCell::new(None) };
        }

        REMOTE_RUNTIME.with(|runtime| {
            let mut runtime = runtime.borrow_mut();
            if runtime.is_none() {
                *runtime = Some(
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?,
                );
            }
            let runtime = runtime.as_ref().expect("runtime initialized");
            if let Some(cancellation) = active_cancellation_token() {
                return runtime.block_on(async {
                    tokio::select! {
                        result = future => Ok(result?),
                        () = wait_for_cancellation(cancellation) => Err(RepoErr::Cancelled),
                    }
                });
            }
            Ok(runtime.block_on(future)?)
        })
    }
}

pub(crate) async fn wait_for_cancellation(cancellation: CancellationToken) {
    while !cancellation.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn parse_remote_ref(path: &str, bytes: bytes::Bytes) -> Result<String> {
    let raw = String::from_utf8(bytes.to_vec()).map_err(|err| RepoErr::InvalidRemoteObject {
        path: path.to_string(),
        message: err.to_string(),
    })?;
    let target = raw.trim();
    if target.is_empty() {
        return Err(RepoErr::InvalidRemoteObject {
            path: path.to_string(),
            message: "empty ref".to_string(),
        });
    }
    Ok(target.to_string())
}

fn remote_loose_object_id(path: &str) -> Result<Option<object::ObjectId>> {
    let Some(rest) = path.strip_prefix("objects/") else {
        return Ok(None);
    };
    if rest.starts_with("pack/") {
        return Ok(None);
    }
    let Some((fanout, suffix)) = rest.split_once('/') else {
        return Ok(None);
    };
    if fanout.len() != 2 || suffix.len() != 62 || suffix.contains('/') {
        return Ok(None);
    }
    let id = format!("{fanout}{suffix}");
    if !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(None);
    }
    Ok(Some(object::ObjectId::from_str(&id)?))
}

fn fetch_remote_object_pack_indexes(
    remote: &crate::remote::Remote,
    cache_dir: Option<&Path>,
) -> Result<Vec<RemoteObjectPackIndex>> {
    let fetch_trace = crate::trace::PushTraceSpan::new("remote_pack_index_fetch");
    let paths = block_on_remote(remote.list_raw(DIR_OBJECTS_PACK))?
        .into_iter()
        .filter(|path| path.ends_with(".idx"))
        .collect::<Vec<_>>();
    let listed_indexes = paths.len() as u64;
    let mut budget = index_budget::PackIndexBudget::new(remote.buffered_read_limit(), paths.len())?;
    let mut indexes = Vec::new();
    let mut missing = Vec::new();
    for path in paths {
        let cache_path =
            cache_dir.and_then(|cache_dir| remote_object_pack_index_cache_path(cache_dir, &path));
        if let Some(cache_path) = cache_path.as_deref()
            && let Some(index) = budget.cached(&path, cache_path)?
        {
            indexes.push(index);
        } else {
            missing.push((path, cache_path));
        }
    }
    let cache_hits = indexes.len() as u64;
    let fetched_indexes = missing.len() as u64;

    let missing_paths = missing
        .iter()
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    let mut missing = missing.into_iter().collect::<BTreeMap<_, _>>();
    for batch in block_on_remote(remote.buffered_read_batches(&missing_paths))? {
        let fetched = match block_on_remote(remote.get_raw_bundle(&batch))? {
            ReadBundleOutcome::Downloaded(objects) => objects,
            ReadBundleOutcome::Unsupported => block_on_remote(async {
                stream::iter(batch)
                    .map(|path| async move {
                        Ok::<_, RemoteErr>((path.clone(), remote.get_raw(&path).await?))
                    })
                    .buffered(REMOTE_REF_READ_CONCURRENCY)
                    .try_filter_map(
                        |(path, bytes)| async move { Ok(bytes.map(|bytes| (path, bytes))) },
                    )
                    .try_collect::<BTreeMap<_, _>>()
                    .await
            })?,
        };
        for (path, bytes) in fetched {
            let index = budget.decode(&path, &bytes)?;
            if let Some(Some(cache_path)) = missing.remove(&path) {
                let _ = write_remote_object_pack_index_cache(&cache_path, &bytes);
            }
            indexes.push(index);
        }
    }
    fetch_trace.finish(&[
        ("listed_indexes", listed_indexes),
        ("cache_hits", cache_hits),
        ("fetched_indexes", fetched_indexes),
    ]);
    Ok(indexes)
}

fn remote_object_pack_index_cache_path(cache_dir: &Path, remote_path: &str) -> Option<PathBuf> {
    let name = remote_path.strip_prefix(&format!("{DIR_OBJECTS_PACK}/"))?;
    let stem = name.strip_suffix(".idx")?;
    if stem.len() != 64 || !stem.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(cache_dir.join(name))
}

fn write_remote_object_pack_index_cache(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(bytes)?;
    // Replace the directory entry atomically; never follow an existing cache
    // symlink or expose a partially written index to concurrent readers.
    staged.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn decode_remote_object_pack_index(path: &str, bytes: &[u8]) -> Result<RemoteObjectPackIndex> {
    let index: RemoteObjectPackIndex =
        serde_json::from_slice(bytes).map_err(|err| RepoErr::InvalidRemoteObject {
            path: path.to_string(),
            message: format!("invalid pack index JSON: {err}"),
        })?;
    validate_remote_object_pack_index(path, index)
}

fn validate_remote_object_pack_index(
    path: &str,
    index: RemoteObjectPackIndex,
) -> Result<RemoteObjectPackIndex> {
    if index.version != REMOTE_OBJECT_PACK_VERSION {
        return Err(RepoErr::InvalidRemoteObject {
            path: path.to_string(),
            message: format!(
                "unsupported pack index version {}; expected {}",
                index.version, REMOTE_OBJECT_PACK_VERSION
            ),
        });
    }
    if !index.pack.starts_with(&format!("{DIR_OBJECTS_PACK}/")) || !index.pack.ends_with(".pack") {
        return Err(RepoErr::InvalidRemoteObject {
            path: path.to_string(),
            message: format!("pack path `{}` is outside {DIR_OBJECTS_PACK}", index.pack),
        });
    }
    let min_offset = REMOTE_OBJECT_PACK_MAGIC.len() as u64;
    let mut object_ids = BTreeSet::new();
    for entry in &index.objects {
        if !object_ids.insert(entry.id.clone()) {
            return Err(RepoErr::InvalidRemoteObject {
                path: path.to_string(),
                message: format!("pack index repeats object {}", entry.id),
            });
        }
        if entry.len == 0 {
            return Err(RepoErr::InvalidRemoteObject {
                path: path.to_string(),
                message: format!("pack entry for object {} is empty", entry.id),
            });
        }
        if entry.offset < min_offset {
            return Err(RepoErr::InvalidRemoteObject {
                path: path.to_string(),
                message: format!(
                    "pack entry for object {} starts inside pack header",
                    entry.id
                ),
            });
        }
        entry
            .offset
            .checked_add(entry.len)
            .ok_or_else(|| RepoErr::InvalidRemoteObject {
                path: path.to_string(),
                message: format!("pack entry for object {} overflows u64 range", entry.id),
            })?;
    }
    let mut commit_ids = BTreeSet::new();
    for commit in &index.commits {
        if !object_ids.contains(&commit.id) {
            return Err(RepoErr::InvalidRemoteObject {
                path: path.to_string(),
                message: format!(
                    "pack ancestry advertises commit {} outside the pack",
                    commit.id
                ),
            });
        }
        if !commit_ids.insert(commit.id.clone()) {
            return Err(RepoErr::InvalidRemoteObject {
                path: path.to_string(),
                message: format!("pack ancestry repeats commit {}", commit.id),
            });
        }
    }
    Ok(index)
}

fn parse_remote_head_branch(path: &str, bytes: bytes::Bytes) -> Result<Option<String>> {
    let raw = String::from_utf8(bytes.to_vec()).map_err(|err| RepoErr::InvalidRemoteObject {
        path: path.to_string(),
        message: err.to_string(),
    })?;
    let target = raw.trim();
    if target.is_empty() {
        return Err(RepoErr::InvalidRemoteObject {
            path: path.to_string(),
            message: "empty HEAD".to_string(),
        });
    }
    let Some(reference) = target.strip_prefix("ref: ") else {
        return Ok(None);
    };
    let Some(branch) = reference.strip_prefix("refs/heads/") else {
        return Err(RepoErr::InvalidRemoteObject {
            path: path.to_string(),
            message: format!("HEAD points outside refs/heads: {reference}"),
        });
    };
    validate_ref_name(branch)?;
    Ok(Some(branch.to_string()))
}

fn worktree_for_file(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn remove_empty_parent_dirs(mut dir: Option<&Path>, root: &Path) -> Result<()> {
    while let Some(current) = dir {
        if current == root || !current.starts_with(root) {
            break;
        }
        match fs::remove_dir(current) {
            Ok(()) => dir = current.parent(),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound
                ) =>
            {
                break;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn path_tree_contains_only_file(dir: &Path, allowed_file: &Path) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if !path_tree_contains_only_file(&path, allowed_file)? {
                return Ok(false);
            }
        } else if path != allowed_file {
            return Ok(false);
        }
    }
    Ok(true)
}

fn move_path_if_exists(from: PathBuf, to: PathBuf) -> Result<()> {
    if !from.exists() {
        return Ok(());
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(from, to)?;
    Ok(())
}

fn remove_path_if_exists(path: PathBuf) -> Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)?;
    } else if path.is_file() {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn normalize_discovery_start(start: &Path) -> Result<PathBuf> {
    if start.exists() {
        let start = fs::canonicalize(start)?;
        if start.is_file() {
            Ok(start
                .parent()
                .map_or_else(|| PathBuf::from("/"), Path::to_path_buf))
        } else {
            Ok(start)
        }
    } else {
        let base = if start.extension().is_some() {
            worktree_for_file(start)
        } else {
            start
        };
        Ok(fs::canonicalize(base)?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RevisionOp {
    FirstParent(usize),
    Parent(usize),
}

fn split_revision_ops(rev: &str) -> Result<(&str, Vec<RevisionOp>)> {
    let Some(first_op) = rev.find(['~', '^']) else {
        return Ok((rev, Vec::new()));
    };
    if first_op == 0 {
        return Err(RepoErr::InvalidRevision(rev.to_string()));
    }

    let base = &rev[..first_op];
    let suffix = &rev[first_op..];
    let bytes = suffix.as_bytes();
    let mut ops = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let op = bytes[i];
        if op != b'~' && op != b'^' {
            return Err(RepoErr::InvalidRevision(rev.to_string()));
        }
        i += 1;
        let digits_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let value = if digits_start == i {
            1
        } else {
            suffix[digits_start..i]
                .parse()
                .map_err(|_| RepoErr::InvalidRevision(rev.to_string()))?
        };
        ops.push(match op {
            b'~' => RevisionOp::FirstParent(value),
            b'^' => RevisionOp::Parent(value),
            _ => unreachable!("validated op"),
        });
    }

    Ok((base, ops))
}

fn diff_repo_maps(
    from: impl Into<String>,
    to: impl Into<String>,
    from_files: &BTreeMap<String, CommitFileState>,
    to_files: &BTreeMap<String, CommitFileState>,
    from_artifacts: &BTreeMap<String, CommitArtifactState>,
    to_artifacts: &BTreeMap<String, CommitArtifactState>,
    path: Option<&str>,
) -> RepoDiff {
    let path = path.map(normalize_repo_path);
    let mut keys = BTreeMap::<String, ()>::new();
    for key in from_files.keys().chain(to_files.keys()) {
        keys.insert(key.clone(), ());
    }

    let mut files = Vec::new();
    for key in keys.keys() {
        let before = from_files.get(key).cloned();
        let after = to_files.get(key).cloned();
        let change = match (&before, &after) {
            (None, Some(_)) => Some(RepoFileChange::Added),
            (Some(_), None) => Some(RepoFileChange::Deleted),
            (Some(before), Some(after)) if before != after => Some(RepoFileChange::Modified),
            _ => None,
        };
        if let Some(change) = change {
            files.push(RepoFileDiff {
                path: key.clone(),
                previous_path: None,
                change,
                kind: RepoTrackedPathKind::SqliteDatabase,
                storage: RepoPathStorage::SqliteSnapshot,
                from: before,
                to: after,
                worktree: None,
            });
        }
    }

    let mut artifact_keys = BTreeMap::<String, ()>::new();
    for key in from_artifacts.keys().chain(to_artifacts.keys()) {
        artifact_keys.insert(key.clone(), ());
    }

    let mut artifacts = Vec::new();
    for key in artifact_keys.keys() {
        let before = from_artifacts.get(key).cloned();
        let after = to_artifacts.get(key).cloned();
        let change = match (&before, &after) {
            (None, Some(_)) => Some(RepoFileChange::Added),
            (Some(_), None) => Some(RepoFileChange::Deleted),
            (Some(before), Some(after)) if before != after => Some(RepoFileChange::Modified),
            _ => None,
        };
        if let Some(change) = change {
            artifacts.push(RepoArtifactDiff {
                path: key.clone(),
                previous_path: None,
                change,
                kind: artifact_diff_kind(before.as_ref(), after.as_ref()),
                storage: artifact_diff_storage(before.as_ref(), after.as_ref()),
                from: before,
                to: after,
            });
        }
    }

    pair_sqlite_moves(&mut files);
    pair_exact_artifact_renames(&mut artifacts);
    files.retain(|diff| {
        repo_path_matches_filter(&diff.path, path.as_deref())
            || diff
                .previous_path
                .as_deref()
                .is_some_and(|previous| repo_path_matches_filter(previous, path.as_deref()))
    });
    artifacts.retain(|diff| {
        repo_path_matches_filter(&diff.path, path.as_deref())
            || diff
                .previous_path
                .as_deref()
                .is_some_and(|previous| repo_path_matches_filter(previous, path.as_deref()))
    });

    let paths = repo_diff_paths(&files, &artifacts);
    RepoDiff {
        from: from.into(),
        to: to.into(),
        paths,
        files,
        artifacts,
    }
}

fn pair_sqlite_moves(files: &mut Vec<RepoFileDiff>) {
    let mut deleted = BTreeMap::<VolumeId, VecDeque<(usize, String, CommitFileState)>>::new();
    for (index, diff) in files.iter().enumerate() {
        if diff.change != RepoFileChange::Deleted {
            continue;
        }
        let Some(state) = diff.from.as_ref() else {
            continue;
        };
        deleted.entry(state.volume.clone()).or_default().push_back((
            index,
            diff.path.clone(),
            state.clone(),
        ));
    }
    let mut consumed = BTreeSet::new();
    let mut replacements = Vec::new();
    for (added_index, added) in files.iter().enumerate() {
        if added.change != RepoFileChange::Added {
            continue;
        }
        let Some(after) = added.to.as_ref() else {
            continue;
        };
        let Some((deleted_index, previous_path, before)) =
            deleted.get_mut(&after.volume).and_then(VecDeque::pop_front)
        else {
            continue;
        };
        consumed.insert(deleted_index);
        replacements.push((added_index, previous_path, before));
    }
    for (added_index, previous_path, from) in &replacements {
        let added = &mut files[*added_index];
        added.change = RepoFileChange::Renamed;
        added.previous_path = Some(previous_path.clone());
        added.from = Some(from.clone());
    }
    let mut index = 0;
    files.retain(|_| {
        let keep = !consumed.contains(&index);
        index += 1;
        keep
    });
}

fn pair_exact_artifact_renames(artifacts: &mut Vec<RepoArtifactDiff>) {
    let mut deleted =
        BTreeMap::<object::ObjectId, VecDeque<(usize, String, CommitArtifactState)>>::new();
    for (index, diff) in artifacts.iter().enumerate() {
        if diff.change != RepoFileChange::Deleted {
            continue;
        }
        let Some(state) = diff.from.as_ref() else {
            continue;
        };
        deleted.entry(state.oid().clone()).or_default().push_back((
            index,
            diff.path.clone(),
            state.clone(),
        ));
    }
    let mut consumed = BTreeSet::new();
    let mut replacements = Vec::new();
    for (added_index, added) in artifacts.iter().enumerate() {
        if added.change != RepoFileChange::Added {
            continue;
        }
        let Some(after) = added.to.as_ref() else {
            continue;
        };
        let Some((deleted_index, previous_path, before)) =
            deleted.get_mut(after.oid()).and_then(VecDeque::pop_front)
        else {
            continue;
        };
        consumed.insert(deleted_index);
        replacements.push((added_index, previous_path, before));
    }
    for (added_index, previous_path, from) in &replacements {
        let added = &mut artifacts[*added_index];
        added.change = RepoFileChange::Renamed;
        added.previous_path = Some(previous_path.clone());
        added.from = Some(from.clone());
    }
    let mut index = 0;
    artifacts.retain(|_| {
        let keep = !consumed.contains(&index);
        index += 1;
        keep
    });
}

fn repo_diff_paths(files: &[RepoFileDiff], artifacts: &[RepoArtifactDiff]) -> Vec<RepoPathDiff> {
    let mut paths = Vec::with_capacity(files.len() + artifacts.len());
    paths.extend(files.iter().map(|file| RepoPathDiff {
        path: file.path.clone(),
        previous_path: file.previous_path.clone(),
        change: file.change,
        kind: file.kind,
        storage: file.storage,
    }));
    paths.extend(artifacts.iter().map(|artifact| RepoPathDiff {
        path: artifact.path.clone(),
        previous_path: artifact.previous_path.clone(),
        change: artifact.change,
        kind: artifact.kind,
        storage: artifact.storage,
    }));
    paths.sort_by(|left, right| left.path.cmp(&right.path));
    paths
}

fn commit_path_changes(
    from_files: &BTreeMap<String, CommitFileState>,
    to_files: &BTreeMap<String, CommitFileState>,
    from_artifacts: &BTreeMap<String, CommitArtifactState>,
    to_artifacts: &BTreeMap<String, CommitArtifactState>,
) -> Vec<CommitPathChange> {
    let diff = diff_repo_maps(
        "parent",
        "commit",
        from_files,
        to_files,
        from_artifacts,
        to_artifacts,
        None,
    );
    diff.paths
        .into_iter()
        .map(|path| CommitPathChange {
            path: path.path,
            previous_path: path.previous_path,
            change: path.change,
            kind: path.kind,
            storage: path.storage,
        })
        .collect()
}

fn commit_path_change_counts(changes: &[CommitPathChange]) -> CommitPathChangeCounts {
    let mut counts = CommitPathChangeCounts { added: 0, modified: 0, deleted: 0 };
    for change in changes {
        match change.change {
            RepoFileChange::Added => counts.added += 1,
            RepoFileChange::Modified => counts.modified += 1,
            RepoFileChange::Deleted => counts.deleted += 1,
            RepoFileChange::Renamed => counts.modified += 1,
        }
    }
    counts
}

fn repo_path_matches_filter(key: &str, path: Option<&str>) -> bool {
    path.is_none_or(|path| {
        path.is_empty()
            || key == path
            || key
                .strip_prefix(path)
                .is_some_and(|suffix| suffix.starts_with('/'))
    })
}

fn validate_remote_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains("@{")
        || name == "@"
        || name.starts_with('-')
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name.chars().any(is_invalid_ref_char)
    {
        return Err(RepoErr::InvalidRemoteName(name.to_string()));
    }
    Ok(())
}

fn validate_ref_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains("//")
        || name.contains("..")
        || name.contains("@{")
        || name == "@"
        || name.starts_with('-')
        || name.ends_with('.')
        || name.chars().any(is_invalid_ref_char)
    {
        return Err(RepoErr::InvalidRefName(name.to_string()));
    }

    if name.split('/').any(|part| {
        part == "."
            || part == ".."
            || part.is_empty()
            || part.starts_with('.')
            || part.ends_with(".lock")
    }) {
        return Err(RepoErr::InvalidRefName(name.to_string()));
    }

    Ok(())
}

fn is_invalid_ref_char(ch: char) -> bool {
    ch.is_control() || ch.is_whitespace() || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
}

pub(crate) fn validate_full_ref(reference: &str) -> Result<()> {
    if let Some(name) = reference.strip_prefix("refs/heads/") {
        validate_ref_name(name)
    } else if let Some(rest) = reference.strip_prefix("refs/remotes/") {
        let (remote, branch) = rest
            .split_once('/')
            .ok_or_else(|| RepoErr::InvalidRefName(reference.to_string()))?;
        validate_remote_name(remote)?;
        validate_ref_name(branch)
    } else if let Some(name) = reference.strip_prefix("refs/tags/") {
        validate_ref_name(name)
    } else {
        Err(RepoErr::InvalidRefName(reference.to_string()))
    }
}

trait WriteAll {
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()>;
}

impl WriteAll for fs::File {
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        Write::write_all(self, buf)
    }
}

#[cfg(feature = "e2ee")]
pub(crate) fn has_upload_planning_observer() -> bool {
    ACTIVE_TRANSFER_PROGRESS.with(|active| {
        active
            .borrow()
            .as_ref()
            .is_some_and(|reporter| reporter.inner.sync.is_some())
    })
}

pub(crate) fn invalidate_transfer_plan(direction: TransferDirection) {
    let reporter = ACTIVE_TRANSFER_PROGRESS.with(|active| active.borrow().clone());
    if let Some(reporter) = reporter {
        reporter.start_planning(direction);
    }
}

#[cfg(feature = "e2ee")]
pub(crate) fn final_transfer_plan(direction: TransferDirection) -> bool {
    let reporter = ACTIVE_TRANSFER_PROGRESS.with(|active| active.borrow().clone());
    reporter.is_some_and(|reporter| {
        let mut counters = reporter.inner.counters.lock().unwrap();
        let counters = direction_counters(&mut counters, direction);
        counters.total_is_final && !counters.indeterminate
    })
}

#[cfg(test)]
mod tests;
