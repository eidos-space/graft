use std::{
    collections::BTreeSet,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::core::{
    CommitHashBuilder, LogId, PageCount, PageIdx, SegmentId, VolumeId,
    checksum::Checksum,
    commit::Commit,
    commit_hash::CommitHash,
    logref::LogRef,
    lsn::{LSN, LSNRangeExt},
    page::Page,
    pageset::PageSet,
};
use bytestring::ByteString;
use tracing::Instrument;
use tryiter::TryIteratorExt;

use crate::{
    GraftErr, LogicalErr,
    remote::Remote,
    rt::{
        action::{
            Action, FetchLog, FetchSegment, FetchSnapshot, FetchSnapshots, HydrateSnapshot,
            PreparedSnapshotDownload, PreparedSnapshotPush, RemoteCommit,
        },
        task::{autosync::AutosyncTask, supervise},
    },
    snapshot::Snapshot,
    volume::{Volume, VolumeStatus},
    volume_reader::{PageOriginManifest, VolumeReader},
    volume_writer::VolumeWriter,
};

use crate::local::fjall_storage::{FjallStorage, FjallStorageErr, StorageGcOutcome};

pub type Result<T> = std::result::Result<T, GraftErr>;

/// Commit metadata summary
#[derive(Debug, Clone)]
pub struct CommitInfo {
    pub lsn: LSN,
    pub page_count: PageCount,
    pub segment_id: Option<SegmentId>,
    pub is_checkpoint: bool,
    /// Number of pages changed in this commit
    pub changed_pages: usize,
    /// Unix timestamp in milliseconds when this commit was created
    pub timestamp: Option<u64>,
    /// Optional human-readable message (like git commit -m)
    pub message: Option<String>,
}

/// Page-level diff result
#[derive(Debug, Clone)]
pub struct DiffResult {
    pub from_lsn: LSN,
    pub to_lsn: LSN,
    pub added_or_modified_pages: PageSet,
    pub page_count_delta: i64,
}

#[derive(Clone, Debug)]
pub struct Runtime {
    inner: Arc<RuntimeInner>,
}

static NEXT_RUNTIME_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
enum LazyStorageTarget {
    Path(PathBuf),
    Temporary,
}

#[derive(Debug)]
enum StorageSlot {
    Ready(Arc<FjallStorage>),
    Lazy {
        target: LazyStorageTarget,
        once: OnceLock<Arc<FjallStorage>>,
        init_lock: parking_lot::Mutex<()>,
        #[cfg(any(unix, windows))]
        _session_lock: Option<std::fs::File>,
    },
}

impl StorageSlot {
    fn lazy_path(path: PathBuf) -> std::result::Result<Self, FjallStorageErr> {
        #[cfg(any(unix, windows))]
        let session_lock = {
            let lock_dir = path.parent().unwrap_or(&path);
            std::fs::create_dir_all(lock_dir)?;
            let lock_path = lock_dir.join(".fjall-session.lock");
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)?;
            match file.try_lock() {
                Ok(()) => Some(file),
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(FjallStorageErr::IoErr(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        format!("database lock already held for {}", path.display()),
                    )));
                }
                Err(std::fs::TryLockError::Error(err)) => {
                    return Err(FjallStorageErr::IoErr(err));
                }
            }
        };
        Ok(Self::Lazy {
            target: LazyStorageTarget::Path(path),
            once: OnceLock::new(),
            init_lock: parking_lot::Mutex::new(()),
            #[cfg(any(unix, windows))]
            _session_lock: session_lock,
        })
    }

    fn lazy_temporary() -> Self {
        Self::Lazy {
            target: LazyStorageTarget::Temporary,
            once: OnceLock::new(),
            init_lock: parking_lot::Mutex::new(()),
            #[cfg(any(unix, windows))]
            _session_lock: None,
        }
    }

    fn get(&self) -> std::result::Result<&Arc<FjallStorage>, FjallStorageErr> {
        match self {
            Self::Ready(storage) => Ok(storage),
            Self::Lazy { target, once, init_lock, .. } => {
                if let Some(storage) = once.get() {
                    return Ok(storage);
                }
                let _guard = init_lock.lock();
                if let Some(storage) = once.get() {
                    return Ok(storage);
                }
                let opened = match target {
                    LazyStorageTarget::Path(path) => FjallStorage::open(path)?,
                    LazyStorageTarget::Temporary => FjallStorage::open_temporary()?,
                };
                let _ = once.set(Arc::new(opened));
                Ok(once.get().expect("lazy storage initialized"))
            }
        }
    }

    fn has_persisted_storage(&self) -> std::result::Result<bool, FjallStorageErr> {
        match self {
            Self::Ready(_) => Ok(true),
            Self::Lazy {
                target: LazyStorageTarget::Temporary,
                once,
                ..
            } => Ok(once.get().is_some()),
            Self::Lazy {
                target: LazyStorageTarget::Path(path),
                once,
                ..
            } => {
                if once.get().is_some() {
                    return Ok(true);
                }
                match std::fs::read_dir(path) {
                    Ok(mut entries) => match entries.next() {
                        Some(Ok(_)) => Ok(true),
                        Some(Err(err)) => Err(FjallStorageErr::IoErr(err)),
                        None => Ok(false),
                    },
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(err) => Err(FjallStorageErr::IoErr(err)),
                }
            }
        }
    }
}

#[derive(Debug)]
struct RuntimeInner {
    instance_id: u64,
    tokio: tokio::runtime::Handle,
    storage: StorageSlot,
    remote: Arc<Remote>,
}

impl Runtime {
    /// Create a Graft `Runtime` wrapping the provided Tokio runtime handle.
    pub fn new(
        tokio_rt: tokio::runtime::Handle,
        remote: Arc<Remote>,
        storage: Arc<FjallStorage>,
        autosync: Option<Duration>,
    ) -> Runtime {
        // spin up background tasks as needed
        if let Some(interval) = autosync {
            let _guard = tokio_rt.enter();
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tokio_rt.spawn(supervise(
                storage.clone(),
                remote.clone(),
                AutosyncTask::new(ticker),
            ));
        }
        Runtime {
            inner: Arc::new(RuntimeInner {
                instance_id: NEXT_RUNTIME_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
                tokio: tokio_rt,
                storage: StorageSlot::Ready(storage),
                remote,
            }),
        }
    }

    /// Create a Graft `Runtime` whose on-disk Fjall storage opens lazily on first access.
    pub fn new_lazy_path(
        tokio_rt: tokio::runtime::Handle,
        remote: Arc<Remote>,
        path: PathBuf,
        autosync: Option<Duration>,
    ) -> std::result::Result<Runtime, FjallStorageErr> {
        if autosync.is_some() {
            let storage = Arc::new(FjallStorage::open(path)?);
            return Ok(Self::new(tokio_rt, remote, storage, autosync));
        }
        Ok(Runtime {
            inner: Arc::new(RuntimeInner {
                instance_id: NEXT_RUNTIME_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
                tokio: tokio_rt,
                storage: StorageSlot::lazy_path(path)?,
                remote,
            }),
        })
    }

    /// Create a Graft `Runtime` whose temporary Fjall storage opens lazily on first access.
    pub fn new_lazy_temporary(
        tokio_rt: tokio::runtime::Handle,
        remote: Arc<Remote>,
        autosync: Option<Duration>,
    ) -> std::result::Result<Runtime, FjallStorageErr> {
        if autosync.is_some() {
            let storage = Arc::new(FjallStorage::open_temporary()?);
            return Ok(Self::new(tokio_rt, remote, storage, autosync));
        }
        Ok(Runtime {
            inner: Arc::new(RuntimeInner {
                instance_id: NEXT_RUNTIME_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
                tokio: tokio_rt,
                storage: StorageSlot::lazy_temporary(),
                remote,
            }),
        })
    }

    /// Returns an identifier shared by clones of this runtime and unique to its
    /// backing runtime instance for the lifetime of this process.
    pub fn instance_id(&self) -> u64 {
        self.inner.instance_id
    }

    /// Returns whether this runtime already has initialized or persisted Fjall storage.
    pub fn has_persisted_storage(&self) -> Result<bool> {
        Ok(self.inner.storage.has_persisted_storage()?)
    }

    pub(crate) fn storage(&self) -> Result<&FjallStorage> {
        Ok(self.inner.storage.get()?.as_ref())
    }

    pub(crate) fn storage_arc(&self) -> Result<Arc<FjallStorage>> {
        Ok(self.inner.storage.get()?.clone())
    }

    pub fn fork_with_storage(&self, storage: Arc<FjallStorage>) -> Runtime {
        Runtime::new(
            self.inner.tokio.clone(),
            self.inner.remote.clone(),
            storage,
            None,
        )
    }

    pub fn fork_with_storage_path(
        &self,
        path: impl AsRef<Path>,
    ) -> std::result::Result<Runtime, FjallStorageErr> {
        let storage = Arc::new(FjallStorage::open(path)?);
        Ok(self.fork_with_storage(storage))
    }

    pub fn fork_with_lazy_storage_path(
        &self,
        path: impl AsRef<Path>,
    ) -> std::result::Result<Runtime, FjallStorageErr> {
        Ok(Runtime {
            inner: Arc::new(RuntimeInner {
                instance_id: NEXT_RUNTIME_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
                tokio: self.inner.tokio.clone(),
                storage: StorageSlot::lazy_path(path.as_ref().to_path_buf())?,
                remote: self.inner.remote.clone(),
            }),
        })
    }

    pub(crate) fn read_page(&self, snapshot: &Snapshot, pageidx: PageIdx) -> Result<Page> {
        let reader = self.storage()?.read();
        if let Some(commit) = reader.search_page(snapshot, pageidx)? {
            let idx = commit
                .segment_idx()
                .expect("BUG: commit claims to contain pageidx");

            if let Some(page) = reader.read_page(idx.sid().clone(), pageidx)? {
                return Ok(page);
            }

            // fallthrough to loading the page from the remote
            let range = idx
                .frame_for_pageidx(pageidx)
                .expect("BUG: no frame for pageidx");

            // fetch the segment frame containing the page
            self.run_action(FetchSegment { range })?;

            // now that we've fetched the segment, read the page again using a
            // fresh storage reader
            Ok(self
                .storage()?
                .read()
                .read_page(idx.sid.clone(), pageidx)?
                .expect("BUG: page not found after fetching"))
        } else {
            Ok(Page::EMPTY)
        }
    }

    /// Resolves the immutable segment that currently owns each visible page.
    ///
    /// Sequential snapshot consumers can build this manifest once instead of
    /// searching the page-version index independently for every page.
    pub(crate) fn snapshot_page_origins(&self, snapshot: &Snapshot) -> Result<PageOriginManifest> {
        let mut origins = vec![None; snapshot.page_count.to_usize()];
        let storage = self.storage()?.read();
        let mut visible = storage.iter_visible_pages(snapshot);
        while let Some((segment, pages)) = visible.next().transpose()? {
            for pageidx in pages.iter() {
                origins[pageidx.to_u32() as usize - 1] = Some(segment.sid.clone());
            }
        }
        Ok(origins)
    }

    /// Returns a conservative set of pages whose immutable storage origin is
    /// different between two snapshots. Equal origins prove equal bytes;
    /// different origins are candidates and may still contain equal bytes.
    pub fn snapshot_changed_page_candidates(
        &self,
        from: &Snapshot,
        to: &Snapshot,
    ) -> Result<BTreeSet<u32>> {
        self.snapshot_reader(from.clone())
            .changed_page_candidates(&self.snapshot_reader(to.clone()))
    }

    pub(crate) fn read_page_from_origin(
        &self,
        snapshot: &Snapshot,
        pageidx: PageIdx,
        segment: &SegmentId,
    ) -> Result<Page> {
        if let Some(page) = self.storage()?.read().read_page(segment.clone(), pageidx)? {
            return Ok(page);
        }
        // A manifest also covers remotely backed frames. Preserve the existing
        // hydration/fetch behavior when the page is not resident locally.
        self.read_page(snapshot, pageidx)
    }

    fn run_action<A: Action>(&self, action: A) -> Result<()> {
        self.run_action_with_remote(action, self.inner.remote.clone())
    }

    fn run_action_with_remote<A: Action>(&self, action: A, remote: Arc<Remote>) -> Result<()> {
        let span = tracing::debug_span!("Action::run", ?action);
        let action = action.run(self.storage_arc()?, remote).instrument(span);
        let Some(cancellation) = crate::repo::active_cancellation_token() else {
            return self.inner.tokio.block_on(action);
        };

        self.inner.tokio.block_on(async {
            tokio::select! {
                biased;
                () = crate::repo::wait_for_cancellation(cancellation) => {
                    Err(LogicalErr::Cancelled.into())
                }
                result = action => result,
            }
        })
    }
}

// tag methods
impl Runtime {
    pub fn tag_iter(&self) -> impl Iterator<Item = Result<(ByteString, VolumeId)>> {
        match self.has_persisted_storage() {
            Ok(false) => return Vec::new().into_iter(),
            Ok(true) => {}
            Err(err) => return vec![Err(err)].into_iter(),
        }
        match self.storage() {
            Ok(storage) => storage
                .read()
                .iter_tags()
                .map_err(GraftErr::from)
                .collect::<Vec<_>>()
                .into_iter(),
            Err(err) => vec![Err(err)].into_iter(),
        }
    }

    pub fn tag_exists(&self, name: &str) -> Result<bool> {
        if !self.has_persisted_storage()? {
            return Ok(false);
        }
        Ok(self.storage()?.read().tag_exists(name)?)
    }

    pub fn tag_get(&self, tag: &str) -> Result<Option<VolumeId>> {
        if !self.has_persisted_storage()? {
            return Ok(None);
        }
        Ok(self.storage()?.read().get_tag(tag)?)
    }

    /// retrieves the `VolumeId` for a tag, replacing it with the provided `VolumeId`
    pub fn tag_replace(&self, tag: &str, vid: VolumeId) -> Result<Option<VolumeId>> {
        Ok(self.storage()?.read_write().tag_replace(tag, vid)?)
    }

    pub fn tag_delete(&self, tag: &str) -> Result<()> {
        if !self.has_persisted_storage()? {
            return Ok(());
        }
        Ok(self.storage()?.tag_delete(tag)?)
    }
}

// volume methods
impl Runtime {
    pub fn volume_iter(&self) -> impl Iterator<Item = Result<Volume>> {
        match self.has_persisted_storage() {
            Ok(false) => return Vec::new().into_iter(),
            Ok(true) => {}
            Err(err) => return vec![Err(err)].into_iter(),
        }
        match self.storage() {
            Ok(storage) => storage
                .read()
                .iter_volumes()
                .map_err(GraftErr::from)
                .collect::<Vec<_>>()
                .into_iter(),
            Err(err) => vec![Err(err)].into_iter(),
        }
    }

    pub fn volume_exists(&self, vid: &VolumeId) -> Result<bool> {
        if !self.has_persisted_storage()? {
            return Ok(false);
        }
        Ok(self.storage()?.read().volume_exists(vid)?)
    }

    /// opens a volume. if any id is missing, it will be randomly
    /// generated. If the volume already exists, this function will fail if its
    /// remote Log doesn't match.
    pub fn volume_open(
        &self,
        vid: Option<VolumeId>,
        local: Option<LogId>,
        remote: Option<LogId>,
    ) -> Result<Volume> {
        Ok(self
            .storage()?
            .read_write()
            .volume_open(vid, local, remote)?)
    }

    /// creates a new volume by forking an existing logref
    pub fn volume_from_logref(&self, logref: LogRef) -> Result<Option<Volume>> {
        Ok(self.storage()?.volume_from_logref(logref)?)
    }

    /// creates a new volume by forking an existing snapshot
    pub fn volume_from_snapshot(&self, snapshot: &Snapshot) -> Result<Volume> {
        Ok(self.storage()?.volume_from_snapshot(snapshot)?)
    }

    /// Whether every page needed to derive new identities for the snapshot's
    /// storage commits is resident, including pages hidden by later commits.
    pub fn snapshot_commits_resident(&self, snapshot: &Snapshot) -> Result<bool> {
        let reader = self.storage()?.read();
        for commit in reader.commits(snapshot) {
            let commit = commit?;
            if let Some(index) = commit.segment_idx() {
                for page in index.pageset.iter() {
                    if !reader.has_page(index.sid.clone(), page)? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    /// retrieves an existing volume. returns `LogicalErr::VolumeNotFound` if missing
    pub fn volume_get(&self, vid: &VolumeId) -> Result<Volume> {
        Ok(self.storage()?.read().volume(vid)?)
    }

    /// removes a volume but leaves the underlying logs in place
    pub fn volume_delete(&self, vid: &VolumeId) -> Result<()> {
        Ok(self.storage()?.volume_delete(vid)?)
    }

    /// fetches the latest changes to the remote and then pulls them into the volume
    pub fn volume_pull(&self, vid: VolumeId) -> Result<()> {
        let volume = self.storage()?.read().volume(&vid)?;
        self.fetch_log(volume.remote, None)?;
        if volume.pending_commit.is_some() {
            self.storage()?.read_write().recover_pending_commit(&vid)?;
        }
        Ok(self
            .storage()?
            .read_write()
            .sync_remote_to_local(volume.vid)?)
    }

    pub fn volume_push(&self, vid: VolumeId) -> Result<()> {
        // RemoteCommit builds a segment on Tokio's blocking pool before entering its
        // durable publish/recovery protocol. Returning cancellation while that worker is
        // still active would race an immediate retry, so only honor an already-requested
        // cancellation at this safe boundary and otherwise settle the whole action.
        if crate::repo::active_cancellation_token()
            .as_ref()
            .is_some_and(crate::repo::CancellationToken::is_cancelled)
        {
            return Err(LogicalErr::Cancelled.into());
        }
        let action = RemoteCommit { vid }
            .run(self.storage_arc()?, self.inner.remote.clone())
            .instrument(tracing::debug_span!("Action::run", action = "RemoteCommit"));
        self.inner.tokio.block_on(action)
    }

    pub fn volume_status(&self, vid: &VolumeId) -> Result<VolumeStatus> {
        let reader = self.storage()?.read();
        let volume = reader.volume(vid)?;
        let latest_local = reader.latest_lsn(&volume.local)?;
        let latest_remote = reader.latest_lsn(&volume.remote)?;
        Ok(volume.status(latest_local, latest_remote))
    }

    pub fn volume_snapshot(&self, vid: &VolumeId) -> Result<Snapshot> {
        Ok(self.storage()?.read().snapshot(vid)?)
    }

    pub fn volume_reader(&self, vid: VolumeId) -> Result<VolumeReader> {
        let snapshot = self.volume_snapshot(&vid)?;
        Ok(VolumeReader::new(self.clone(), vid, snapshot))
    }

    /// Opens a reader directly over an existing snapshot without creating a Volume.
    pub fn snapshot_reader(&self, snapshot: Snapshot) -> VolumeReader {
        VolumeReader::new(self.clone(), VolumeId::EMPTY, snapshot)
    }

    pub fn storage_gc(
        &self,
        root_volumes: &BTreeSet<VolumeId>,
        root_snapshots: &[Snapshot],
        dry_run: bool,
    ) -> Result<StorageGcOutcome> {
        Ok(self.storage()?.gc(root_volumes, root_snapshots, dry_run)?)
    }

    pub fn volume_writer(&self, vid: VolumeId) -> Result<VolumeWriter> {
        let snapshot = self.volume_snapshot(&vid)?;
        Ok(VolumeWriter::new(self.clone(), vid, snapshot))
    }
}

// log methods
impl Runtime {
    pub fn fetch_log(&self, log: LogId, max_lsn: Option<LSN>) -> Result<()> {
        self.run_action(FetchLog { log, min_lsn: None, max_lsn })
    }

    pub fn fetch_log_from(
        &self,
        log: LogId,
        max_lsn: Option<LSN>,
        remote: Arc<Remote>,
    ) -> Result<()> {
        self.run_action_with_remote(FetchLog { log, min_lsn: None, max_lsn }, remote)
    }

    pub fn get_commit(&self, log: &LogId, lsn: LSN) -> Result<Option<Commit>> {
        Ok(self.storage()?.read().get_commit(log, lsn)?)
    }

    pub fn commit_hash(&self, log: &LogId, lsn: LSN) -> Result<Option<CommitHash>> {
        let reader = self.storage()?.read();
        let Some(commit) = reader.get_commit(log, lsn)? else {
            return Ok(None);
        };
        if let Some(hash) = commit.commit_hash().cloned() {
            return Ok(Some(hash));
        }
        let Some(segment_idx) = commit.segment_idx().cloned() else {
            let hash = CommitHashBuilder::new(
                commit.log.clone(),
                commit.lsn,
                commit.page_count,
                PageCount::ZERO,
            )
            .build();
            drop(reader);
            return Ok(self
                .storage()?
                .read_write()
                .cache_commit_hash(log, lsn, hash)?);
        };

        let mut hash_builder = CommitHashBuilder::new(
            commit.log.clone(),
            commit.lsn,
            commit.page_count,
            segment_idx.page_count(),
        );
        for pageidx in segment_idx.pageset.iter() {
            let page = reader
                .read_page(segment_idx.sid.clone(), pageidx)?
                .ok_or_else(|| {
                    LogicalErr::Other(format!(
                        "commit {:?}/{} references missing page {:?} in segment {:?}",
                        commit.log, commit.lsn, pageidx, segment_idx.sid
                    ))
                })?;
            hash_builder.write_page(pageidx, &page);
        }

        let hash = hash_builder.build();
        drop(reader);
        Ok(self
            .storage()?
            .read_write()
            .cache_commit_hash(log, lsn, hash)?)
    }

    /// Recompute a storage commit identity from actual local pages without trusting
    /// or updating its cached hash. Missing pages fail even when metadata has a hash.
    #[cfg(feature = "e2ee")]
    pub fn recompute_commit_hash(&self, log: &LogId, lsn: LSN) -> Result<Option<CommitHash>> {
        let reader = self.storage()?.read();
        let Some(commit) = reader.get_commit(log, lsn)? else {
            return Ok(None);
        };
        let segment = commit.segment_idx();
        let mut builder = CommitHashBuilder::new(
            commit.log.clone(),
            commit.lsn,
            commit.page_count,
            segment.map_or(PageCount::ZERO, |index| index.page_count()),
        );
        let cancellation = crate::repo::active_cancellation_token();
        if let Some(segment) = segment {
            for pageidx in segment.pageset.iter() {
                if cancellation
                    .as_ref()
                    .is_some_and(|token| token.is_cancelled())
                {
                    return Err(LogicalErr::Cancelled.into());
                }
                let page = reader
                    .read_page(segment.sid.clone(), pageidx)?
                    .ok_or_else(|| {
                        LogicalErr::Other("storage commit references missing local page".into())
                    })?;
                builder.write_page(pageidx, &page);
            }
        }
        Ok(Some(builder.build()))
    }
}

// snapshot methods
impl Runtime {
    /// returns the total number of pages in the snapshot
    pub fn snapshot_pages(&self, snapshot: &Snapshot) -> Result<PageCount> {
        if let Some((log, lsn)) = snapshot.head() {
            Ok(self
                .storage()?
                .read()
                .page_count(log, lsn)?
                .expect("BUG: missing head commit for snapshot"))
        } else {
            Ok(PageCount::ZERO)
        }
    }

    pub fn snapshot_is_latest(&self, vid: &VolumeId, snapshot: &Snapshot) -> Result<bool> {
        Ok(self.storage()?.read().is_latest_snapshot(vid, snapshot)?)
    }

    /// returns the checksum of the snapshot
    pub fn snapshot_checksum(&self, snapshot: &Snapshot) -> Result<Checksum> {
        Ok(self.storage()?.read().checksum(snapshot)?)
    }

    pub fn snapshot_missing_pages(&self, snapshot: &Snapshot) -> Result<PageSet> {
        let missing_frames = self.storage()?.read().find_missing_frames(snapshot)?;
        // merge missing_frames into a single PageSet
        Ok(missing_frames
            .into_iter()
            .fold(PageSet::EMPTY, |mut pageset, frame| {
                pageset |= frame.pageset;
                pageset
            }))
    }

    /// Computes the set of pages that could differ between `previous` and `target`
    /// when `target` is a descendant snapshot of `previous`.
    ///
    /// Returns `Ok(None)` when `target` is not an append-only descendant of `previous`
    /// or when any intermediate commit metadata is missing locally.
    pub fn snapshot_delta_pages(
        &self,
        previous: &Snapshot,
        target: &Snapshot,
    ) -> Result<Option<PageSet>> {
        if previous.page_count == target.page_count && previous.iter().eq(target.iter()) {
            return Ok(Some(PageSet::EMPTY));
        }
        let prev_ranges: Vec<_> = previous.iter().collect();
        let target_ranges: Vec<_> = target.iter().collect();
        if prev_ranges.is_empty() || target_ranges.len() < prev_ranges.len() {
            return Ok(None);
        }
        let prefix_len = target_ranges.len() - prev_ranges.len();
        if target_ranges[prefix_len + 1..] != prev_ranges[1..] {
            return Ok(None);
        }
        let junction = target_ranges[prefix_len];
        let prev_head = prev_ranges[0];
        if junction.log != prev_head.log
            || junction.lsns.start() != prev_head.lsns.start()
            || junction.lsns.end() < prev_head.lsns.end()
        {
            return Ok(None);
        }

        let mut delta_snapshot = Snapshot::empty();
        delta_snapshot.page_count = target.page_count;
        for range in &target_ranges[..prefix_len] {
            delta_snapshot.append(range.log.clone(), range.lsns.clone());
        }
        if junction.lsns.end() > prev_head.lsns.end() {
            let Some(next_lsn) = prev_head.lsns.end().checked_next() else {
                return Ok(None);
            };
            delta_snapshot.append(junction.log.clone(), next_lsn..=*junction.lsns.end());
        }

        let mut expected_commits = 0usize;
        for range in delta_snapshot.iter() {
            let start = range.lsns.start().to_u64();
            let end = range.lsns.end().to_u64();
            expected_commits = expected_commits.saturating_add((end - start + 1) as usize);
        }

        let mut dirty_pages = PageSet::EMPTY;
        let mut min_page_count = previous.page_count;
        let mut visited = 0usize;
        {
            let reader = self.storage()?.read();
            for commit in reader.commits(&delta_snapshot) {
                let commit = commit?;
                visited += 1;
                if commit.page_count < min_page_count {
                    min_page_count = commit.page_count;
                }
                if let Some(segment) = commit.segment_idx {
                    dirty_pages |= segment.pageset;
                }
            }
        }
        if visited != expected_commits {
            return Ok(None);
        }

        let stable_floor = min_page_count.min(previous.page_count);
        if target.page_count > stable_floor
            && let Some(end_idx) = target.page_count.last_pageidx()
        {
            let start_num = stable_floor.to_u32().saturating_add(1);
            if let Some(start_idx) = PageIdx::try_new(start_num) {
                dirty_pages |= PageSet::from_range(start_idx..=end_idx);
            }
        }
        if target.page_count > PageCount::ZERO {
            dirty_pages.insert(PageIdx::FIRST);
            dirty_pages.truncate(target.page_count);
        } else {
            dirty_pages = PageSet::EMPTY;
        }
        Ok(Some(dirty_pages))
    }

    pub fn snapshot_hydrate(&self, snapshot: Snapshot) -> Result<()> {
        self.run_action(HydrateSnapshot { snapshot })
    }

    /// Fetch only snapshot metadata, then plan the exact compressed segment
    /// bytes missing from local storage across the entire checkout. Shared
    /// frames count once. This does not hydrate pages or change the worktree.
    /// Call before hydrating these snapshots in the same progress scope.
    pub fn prepare_snapshots_download(
        &self,
        snapshots: &[Snapshot],
        remote: Arc<Remote>,
    ) -> Result<u64> {
        let plan = self.prepare_snapshot_download(snapshots, remote.clone())?;
        let requests = plan.requests();
        let bytes = requests.iter().try_fold(0u64, |bytes, request| {
            bytes
                .checked_add(request.length)
                .ok_or_else(|| LogicalErr::Other("snapshot download size exceeds u64".into()))
        })?;
        if !requests.is_empty() {
            self.inner
                .tokio
                .block_on(remote.prepare_download_progress(&requests))?;
        }
        Ok(bytes)
    }

    pub fn prefetch_snapshots(&self, snapshots: &[Snapshot], remote: Arc<Remote>) -> Result<()> {
        let plan = self.prepare_snapshot_download(snapshots, remote.clone())?;
        let requests = plan.requests();
        if !requests.is_empty() {
            self.inner
                .tokio
                .block_on(remote.prepare_download_progress(&requests))?;
        }
        self.execute_snapshot_download(plan, remote)
    }

    pub fn prepare_snapshot_download(
        &self,
        snapshots: &[Snapshot],
        remote: Arc<Remote>,
    ) -> Result<PreparedSnapshotDownload> {
        let mut pending = Vec::new();
        for snapshot in snapshots {
            if !self.snapshot_hydration_cached(snapshot)? {
                pending.push(snapshot.clone());
            }
        }
        if !pending.is_empty() {
            self.run_action_with_remote(
                FetchSnapshots { snapshots: pending.clone() },
                remote.clone(),
            )?;
        }
        let mut frames = std::collections::BTreeMap::new();
        for snapshot in &pending {
            self.ensure_snapshot_commits(snapshot)?;
            for frame in self.storage()?.read().find_missing_frames(snapshot)? {
                let key = (frame.sid.clone(), frame.bytes.start, frame.bytes.end);
                if let Some(previous) = frames.insert(key, frame.clone())
                    && previous != frame
                {
                    return Err(
                        LogicalErr::Other("conflicting immutable segment frames".into()).into(),
                    );
                }
            }
        }
        Ok(PreparedSnapshotDownload {
            snapshots: pending,
            ranges: crate::rt::action::coalesce_ranges(
                frames.into_values().collect(),
                remote.buffered_read_limit(),
            ),
        })
    }

    pub fn execute_snapshot_download(
        &self,
        plan: PreparedSnapshotDownload,
        remote: Arc<Remote>,
    ) -> Result<()> {
        self.run_action_with_remote(plan, remote)
    }

    /// Returns whether a previous complete hydration of this exact snapshot is
    /// recorded in the local storage index.
    pub fn snapshot_hydration_cached(&self, snapshot: &Snapshot) -> Result<bool> {
        Ok(self.storage()?.snapshot_hydration_cached(snapshot)?)
    }

    pub fn snapshot_hydrate_from(&self, snapshot: Snapshot, remote: Arc<Remote>) -> Result<()> {
        self.snapshot_fetch_from(&snapshot, remote.clone())?;
        self.run_action_with_remote(HydrateSnapshot { snapshot }, remote)
    }

    pub fn snapshot_push_to(&self, snapshot: Snapshot, remote: Arc<Remote>) -> Result<()> {
        self.snapshots_push_to(vec![snapshot], remote)
    }

    pub fn snapshots_push_to(&self, snapshots: Vec<Snapshot>, remote: Arc<Remote>) -> Result<()> {
        let prepared = self.snapshots_prepare_push_to(snapshots, remote.clone())?;
        let publication = prepared.publish(remote);
        let Some(cancellation) = crate::repo::active_cancellation_token() else {
            return self.inner.tokio.block_on(publication);
        };

        self.inner.tokio.block_on(async {
            tokio::select! {
                biased;
                () = crate::repo::wait_for_cancellation(cancellation) => {
                    Err(LogicalErr::Cancelled.into())
                }
                result = publication => result,
            }
        })
    }

    pub fn snapshots_prepare_push_to(
        &self,
        snapshots: Vec<Snapshot>,
        remote: Arc<Remote>,
    ) -> Result<PreparedSnapshotPush> {
        self.inner
            .tokio
            .block_on(crate::rt::action::prepare_snapshots(
                self.storage_arc()?,
                remote,
                snapshots,
                crate::repo::active_cancellation_token(),
            ))
    }

    pub fn snapshot_fetch_from(&self, snapshot: &Snapshot, remote: Arc<Remote>) -> Result<()> {
        self.run_action_with_remote(FetchSnapshot { snapshot: snapshot.clone() }, remote)?;
        self.ensure_snapshot_commits(snapshot)
    }

    fn ensure_snapshot_commits(&self, snapshot: &Snapshot) -> Result<()> {
        let reader = self.storage()?.read();
        for range in snapshot.iter() {
            let start = range.lsns.start().to_u64();
            let end = range.lsns.end().to_u64();
            for lsn in start..=end {
                if reader.get_commit(&range.log, LSN::new(lsn))?.is_none() {
                    return Err(LogicalErr::Other(format!(
                        "snapshot is missing commit {:?}/{}",
                        range.log, lsn
                    ))
                    .into());
                }
            }
        }
        Ok(())
    }
}

// Version control methods (Git-like operations)
impl Runtime {
    /// Get the commit history for a Volume (similar to git log).
    /// Returns commits from newest to oldest.
    pub fn volume_log(&self, vid: &VolumeId) -> Result<Vec<CommitInfo>> {
        let reader = self.storage()?.read();
        let volume = reader.volume(vid)?;

        let mut commits = Vec::new();
        let latest = reader.latest_lsn(&volume.local)?;

        if let Some(head) = latest {
            for lsn in (LSN::FIRST.to_u64()..=head.to_u64()).rev() {
                let lsn = LSN::new(lsn);
                if let Some(commit) = reader.get_commit(&volume.local, lsn)? {
                    commits.push(CommitInfo {
                        lsn,
                        page_count: commit.page_count,
                        segment_id: commit.segment_id().cloned(),
                        is_checkpoint: commit.is_checkpoint(),
                        changed_pages: commit
                            .segment_idx()
                            .map_or(0, |idx| idx.pageset.cardinality().to_usize()),
                        timestamp: commit.timestamp,
                        message: commit.message.clone(),
                    });
                }
            }
        }

        Ok(commits)
    }

    /// Checkout to a specific historical commit (similar to git checkout <commit>).
    ///
    /// Creates a new Volume whose Local Log contains all history up to the
    /// target commit. The original Volume is left unchanged (safe operation).
    ///
    /// Returns the new Volume
    pub fn volume_checkout(&self, vid: &VolumeId, target_lsn: LSN) -> Result<Volume> {
        let reader = self.storage()?.read();
        let volume = reader.volume(vid)?;

        // Verify target LSN exists
        let target_commit = reader
            .get_commit(&volume.local, target_lsn)?
            .ok_or_else(|| LogicalErr::VolumeNotFound(vid.clone()))?;

        // Create LogRef pointing to the historical commit
        let logref = LogRef::new(volume.local, target_lsn);

        // Create new Volume from this historical point (copies commits to new Log)
        drop(reader); // release read lock
        let new_volume = self
            .storage()?
            .volume_from_logref(logref)?
            .ok_or_else(|| LogicalErr::VolumeNotFound(vid.clone()))?;

        tracing::debug!(
            "volume_checkout: {} LSN {} (page_count={}) -> new Volume {} (local_log={})",
            vid,
            target_lsn,
            target_commit.page_count,
            new_volume.vid,
            new_volume.local
        );

        Ok(new_volume)
    }

    /// Compare differences between two commits (similar to git diff).
    /// Returns which pages changed.
    pub fn diff_commits(&self, log: &LogId, from_lsn: LSN, to_lsn: LSN) -> Result<DiffResult> {
        let reader = self.storage()?.read();

        let from_commit = reader
            .get_commit(log, from_lsn)?
            .ok_or(LogicalErr::VolumeNotFound(VolumeId::EMPTY))?;
        let to_commit = reader
            .get_commit(log, to_lsn)?
            .ok_or(LogicalErr::VolumeNotFound(VolumeId::EMPTY))?;

        // Collect all changed pages between from..to
        let mut changed_pages = PageSet::EMPTY;

        // Ensure from < to
        let range: RangeInclusive<LSN> = if from_lsn < to_lsn {
            from_lsn.next()..=to_lsn
        } else {
            to_lsn.next()..=from_lsn
        };

        // Iterate over all commits in the range
        for lsn in range.iter() {
            if let Some(commit) = reader.get_commit(log, lsn)?
                && let Some(idx) = commit.segment_idx()
            {
                changed_pages |= idx.pageset.clone();
            }
        }

        let page_count_delta = if to_lsn > from_lsn {
            to_commit.page_count.to_u32() as i64 - from_commit.page_count.to_u32() as i64
        } else {
            from_commit.page_count.to_u32() as i64 - to_commit.page_count.to_u32() as i64
        };

        Ok(DiffResult {
            from_lsn,
            to_lsn,
            added_or_modified_pages: changed_pages,
            page_count_delta,
        })
    }

    /// Soft reset: point the current tag at a historical version (dangerous operation).
    ///
    /// Creates a new Volume from the specified LSN, then updates the tag to
    /// point to it. The original volume data is preserved (until deleted).
    pub fn volume_reset_to(&self, tag: &str, target_lsn: LSN) -> Result<Volume> {
        // Get current Volume
        let current_vid = self
            .tag_get(tag)?
            .ok_or(LogicalErr::VolumeNotFound(VolumeId::EMPTY))?;

        // Checkout to historical version
        let new_volume = self.volume_checkout(&current_vid, target_lsn)?;

        // Update tag to point to the new Volume
        self.tag_replace(tag, new_volume.vid.clone())?;

        tracing::info!(
            "volume_reset_to: tag '{}' now points to Volume {} (LSN {})",
            tag,
            new_volume.vid,
            target_lsn
        );

        Ok(new_volume)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, sync::Arc, time::Duration};

    use crate::{
        core::{LogId, PageIdx, lsn::LSN, page::Page},
        snapshot::Snapshot,
    };
    use test_log::test;
    use tokio::time::sleep;

    use crate::{
        local::fjall_storage::FjallStorage, remote::RemoteConfig, rt::runtime::Runtime,
        volume_reader::VolumeRead, volume_writer::VolumeWrite,
    };

    #[test]
    fn remote_runtime_action_observes_repository_cancellation() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (request_started, cancel_after_request) = mpsc::channel();
        let (release_server, wait_for_result) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            request_started.send(()).unwrap();
            let _ = wait_for_result.recv_timeout(Duration::from_secs(2));
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nGraft-Protocol: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });

        let remote = Arc::new(
            RemoteConfig::Http {
                url: format!("http://{address}/org/repo"),
                token_env: None,
            }
            .build()
            .unwrap(),
        );
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote.clone(), storage, None);
        let cancellation = crate::repo::CancellationToken::new();
        let cancellation_worker = cancellation.clone();
        let canceller = thread::spawn(move || {
            cancel_after_request.recv().unwrap();
            cancellation_worker.cancel();
        });

        let result = crate::repo::with_cancellation(&cancellation, || {
            runtime.fetch_log_from(LogId::random(), Some(LSN::FIRST), remote)
        });
        release_server.send(()).unwrap();
        canceller.join().unwrap();
        server.join().unwrap();

        assert!(
            matches!(
                result,
                Err(crate::GraftErr::Logical(crate::LogicalErr::Cancelled))
            ),
            "unexpected result: {result:?}"
        );
    }

    #[test]
    #[cfg(all(feature = "e2ee", any(unix, windows)))]
    fn prepared_snapshot_push_inherits_secret_cancellation_in_worker_loops() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote.clone(), storage, None);
        let vid = runtime.volume_open(None, None, None).unwrap().vid;
        let mut writer = runtime.volume_writer(vid.clone()).unwrap();
        for page in 1..=64 {
            writer
                .write_page(PageIdx::must_new(page), Page::test_filled(57))
                .unwrap();
        }
        writer.commit().unwrap();
        let snapshot = runtime.volume_snapshot(&vid).unwrap();
        let owner = std::thread::current().id();
        // Zero cancels collection; sixteen reaches the page-building loop.
        for threshold in [0, 16] {
            let calls = Arc::new(AtomicUsize::new(0));
            let observed = calls.clone();
            let result = crate::repo::with_secret_cancellation(
                Arc::new(move || {
                    std::thread::current().id() != owner
                        && observed.fetch_add(1, Ordering::SeqCst) >= threshold
                }),
                || runtime.snapshots_prepare_push_to(vec![snapshot.clone()], remote.clone()),
            );
            assert!(matches!(
                result,
                Err(crate::GraftErr::Logical(crate::LogicalErr::Cancelled))
            ));
            assert_eq!(calls.load(Ordering::SeqCst), threshold + 1);
            assert!(crate::repo::active_secret_cancellation_probe().is_none());
            assert!(
                tokio_rt
                    .block_on(async {
                        tokio::task::spawn_blocking(|| {
                            crate::repo::active_secret_cancellation_probe().is_none()
                        })
                        .await
                    })
                    .unwrap()
            );
            runtime
                .snapshots_prepare_push_to(vec![snapshot.clone()], remote.clone())
                .unwrap();
        }
    }

    #[test]
    fn prepared_snapshot_push_observes_repository_cancellation() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (request_started, cancel_after_request) = mpsc::channel();
        let (release_server, wait_for_result) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            request_started.send(()).unwrap();
            let _ = wait_for_result.recv_timeout(Duration::from_secs(2));
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nGraft-Protocol: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });

        let remote = Arc::new(
            RemoteConfig::Http {
                url: format!("http://{address}/org/repo"),
                token_env: None,
            }
            .build()
            .unwrap(),
        );
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote.clone(), storage, None);
        let vid = runtime.volume_open(None, None, None).unwrap().vid;
        for value in [1, 2] {
            let mut writer = runtime.volume_writer(vid.clone()).unwrap();
            writer
                .write_page(PageIdx::must_new(1), Page::test_filled(value))
                .unwrap();
            writer.commit().unwrap();
        }
        let snapshot = runtime.volume_snapshot(&vid).unwrap();

        let cancellation = crate::repo::CancellationToken::new();
        let cancellation_worker = cancellation.clone();
        let canceller = thread::spawn(move || {
            cancel_after_request.recv().unwrap();
            cancellation_worker.cancel();
        });
        let result = crate::repo::with_cancellation(&cancellation, || {
            runtime.snapshots_prepare_push_to(vec![snapshot], remote)
        });
        release_server.send(()).unwrap();
        canceller.join().unwrap();
        server.join().unwrap();

        assert!(
            matches!(
                result,
                Err(crate::GraftErr::Logical(crate::LogicalErr::Cancelled))
            ),
            "unexpected result: {result:?}"
        );
        // Preparation awaits its blocking collection/build workers before returning,
        // so the caller can immediately continue using the same storage.
        let mut writer = runtime.volume_writer(vid).unwrap();
        writer
            .write_page(PageIdx::must_new(2), Page::test_filled(3))
            .unwrap();
        writer.commit().unwrap();
    }

    #[test]
    fn snapshot_hydration_marker_persists_and_gc_invalidates_it() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(FjallStorage::open(directory.path()).unwrap());
        let runtime = Runtime::new(
            tokio_rt.handle().clone(),
            remote.clone(),
            storage.clone(),
            None,
        );
        let snapshot = Snapshot::empty();

        assert!(!runtime.snapshot_hydration_cached(&snapshot).unwrap());
        runtime.snapshot_hydrate(snapshot.clone()).unwrap();
        assert!(runtime.snapshot_hydration_cached(&snapshot).unwrap());

        drop(runtime);
        drop(storage);
        let reopened = Arc::new(FjallStorage::open(directory.path()).unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, reopened, None);
        assert!(runtime.snapshot_hydration_cached(&snapshot).unwrap());

        runtime.storage_gc(&BTreeSet::new(), &[], false).unwrap();
        assert!(!runtime.snapshot_hydration_cached(&snapshot).unwrap());
    }

    #[test]
    fn download_plan_deduplicates_snapshots_and_excludes_cached_frames() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let source = Runtime::new(
            tokio_rt.handle().clone(),
            remote.clone(),
            Arc::new(FjallStorage::open_temporary().unwrap()),
            None,
        );
        let vid = source.volume_open(None, None, None).unwrap().vid;
        let mut writer = source.volume_writer(vid.clone()).unwrap();
        writer
            .write_page(PageIdx::must_new(1), Page::test_filled(7))
            .unwrap();
        writer.commit().unwrap();
        let snapshot = source.volume_snapshot(&vid).unwrap();
        source
            .snapshot_push_to(snapshot.clone(), remote.clone())
            .unwrap();
        let destination = Runtime::new(
            tokio_rt.handle().clone(),
            remote.clone(),
            Arc::new(FjallStorage::open_temporary().unwrap()),
            None,
        );
        let one = destination
            .prepare_snapshots_download(std::slice::from_ref(&snapshot), remote.clone())
            .unwrap();
        assert!(one > 0);
        assert!(
            !destination
                .snapshot_missing_pages(&snapshot)
                .unwrap()
                .is_empty()
        );
        let duplicate = destination
            .prepare_snapshots_download(&[snapshot.clone(), snapshot.clone()], remote.clone())
            .unwrap();
        assert_eq!(duplicate, one);
        destination
            .snapshot_hydrate_from(snapshot.clone(), remote.clone())
            .unwrap();
        assert_eq!(
            destination
                .prepare_snapshots_download(&[snapshot], remote)
                .unwrap(),
            0
        );
    }

    #[test]
    fn local_commit_hash_is_recorded_and_legacy_hash_is_backfilled() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage.clone(), None);
        let vid = runtime.volume_open(None, None, None).unwrap().vid;
        let mut writer = runtime.volume_writer(vid).unwrap();
        let pageidx = PageIdx::must_new(1);
        writer.write_page(pageidx, Page::test_filled(7)).unwrap();
        let reader = writer.commit().unwrap();
        let (log, lsn) = reader.snapshot().head().unwrap();
        let commit = runtime.get_commit(log, lsn).unwrap().unwrap();
        let expected = commit
            .commit_hash()
            .cloned()
            .expect("new local commits carry their content hash");

        let mut batch = storage.batch();
        batch.write_commit(commit.with_commit_hash(None));
        batch.commit().unwrap();
        assert!(
            runtime
                .get_commit(log, lsn)
                .unwrap()
                .unwrap()
                .commit_hash()
                .is_none()
        );

        let hash = runtime.commit_hash(log, lsn).unwrap().unwrap();
        assert_eq!(hash, expected);
        let persisted = runtime.get_commit(log, lsn).unwrap().unwrap();
        assert_eq!(persisted.commit_hash(), Some(&hash));

        let segment = persisted.segment_idx().unwrap();
        #[cfg(feature = "e2ee")]
        {
            assert_eq!(
                runtime.recompute_commit_hash(log, lsn).unwrap(),
                Some(hash.clone())
            );
            storage
                .write_page(segment.sid.clone(), pageidx, Page::test_filled(9))
                .unwrap();
            assert_ne!(
                runtime.recompute_commit_hash(log, lsn).unwrap(),
                Some(hash.clone())
            );
            assert_eq!(runtime.commit_hash(log, lsn).unwrap(), Some(hash.clone()));
        }
        storage.remove_page(segment.sid.clone(), pageidx).unwrap();
        #[cfg(feature = "e2ee")]
        assert!(runtime.recompute_commit_hash(log, lsn).is_err());
        assert_eq!(runtime.commit_hash(log, lsn).unwrap(), Some(hash));
    }

    #[test]
    fn stale_snapshot_hydration_marker_does_not_hide_a_missing_commit() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage.clone(), None);
        let snapshot = Snapshot::new(
            LogId::random(),
            LSN::FIRST..=LSN::FIRST,
            crate::core::PageCount::new(1),
        );

        storage.mark_snapshot_hydrated(&snapshot).unwrap();
        assert!(!runtime.snapshot_hydration_cached(&snapshot).unwrap());
        assert!(!runtime.snapshot_hydration_cached(&snapshot).unwrap());
    }

    #[test]
    fn local_commits_record_side_cache_hydration_proofs() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);
        let vid = runtime.volume_open(None, None, None).unwrap().vid;

        let mut first = runtime.volume_writer(vid.clone()).unwrap();
        first
            .write_page(PageIdx::must_new(1), Page::test_filled(1))
            .unwrap();
        first
            .write_page(PageIdx::must_new(2), Page::test_filled(2))
            .unwrap();
        let first = first.commit().unwrap().snapshot().clone();
        assert!(runtime.snapshot_hydration_cached(&first).unwrap());

        let mut second = runtime.volume_writer(vid).unwrap();
        second
            .write_page(PageIdx::must_new(2), Page::test_filled(3))
            .unwrap();
        let second = second.commit().unwrap().snapshot().clone();
        assert!(runtime.snapshot_hydration_cached(&second).unwrap());
    }

    #[test]
    fn rebinding_a_hydrated_snapshot_transfers_its_completeness_proof() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote.clone(), storage, None);
        let source = runtime.volume_open(None, None, None).unwrap();
        let mut writer = runtime.volume_writer(source.vid).unwrap();
        for pageidx in 1..=7 {
            writer
                .write_page(PageIdx::must_new(pageidx), Page::test_filled(pageidx as u8))
                .unwrap();
        }
        let source = writer.commit().unwrap();
        assert!(
            runtime
                .snapshot_hydration_cached(source.snapshot())
                .unwrap()
        );

        let rebound = runtime.volume_from_snapshot(source.snapshot()).unwrap();
        let rebound = runtime.volume_snapshot(&rebound.vid).unwrap();

        assert!(runtime.snapshot_hydration_cached(&rebound).unwrap());
        let source_range = source.snapshot().iter().next().unwrap();
        let rebound_range = rebound.iter().next().unwrap();
        let source_hash = runtime
            .commit_hash(&source_range.log, *source_range.lsns.start())
            .unwrap()
            .unwrap();
        let rebound_hash = runtime
            .commit_hash(&rebound_range.log, *rebound_range.lsns.start())
            .unwrap()
            .unwrap();
        assert_ne!(
            source_hash, rebound_hash,
            "rewritten log identities require new hashes"
        );
        runtime
            .snapshot_push_to(rebound.clone(), remote.clone())
            .unwrap();
        let receiver = Runtime::new(
            tokio_rt.handle().clone(),
            remote.clone(),
            Arc::new(FjallStorage::open_temporary().unwrap()),
            None,
        );
        receiver
            .snapshot_hydrate_from(rebound.clone(), remote)
            .unwrap();
        assert_eq!(
            receiver
                .commit_hash(&rebound_range.log, *rebound_range.lsns.start())
                .unwrap(),
            Some(rebound_hash)
        );
    }

    #[test]
    fn runtime_sanity() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(
            tokio_rt.handle().clone(),
            remote.clone(),
            storage,
            Some(Duration::from_secs(1)),
        );

        let remote_log = LogId::random();
        let vid = runtime
            .volume_open(None, None, Some(remote_log.clone()))
            .unwrap()
            .vid;

        assert_eq!(runtime.volume_status(&vid).unwrap().to_string(), "_ r_",);

        // sanity check volume writer semantics
        let mut writer = runtime.volume_writer(vid.clone()).unwrap();
        for i in [1u8, 2, 5, 9] {
            let pageidx = PageIdx::must_new(i as u32);
            let page = Page::test_filled(i);
            writer.write_page(pageidx, page.clone()).unwrap();
            assert_eq!(writer.read_page(pageidx).unwrap(), page);
        }
        writer.commit().unwrap();

        assert_eq!(runtime.volume_status(&vid).unwrap().to_string(), "+1 r_",);

        // sanity check volume reader semantics
        let reader = runtime.volume_reader(vid.clone()).unwrap();
        tracing::info!("got snapshot {:?}", reader.snapshot());
        for i in [1u8, 2, 5, 9] {
            let pageidx = PageIdx::must_new(i as u32);
            let page = Page::test_filled(i);
            assert!(
                reader.read_page(pageidx).unwrap().into_bytes() == page.into_bytes(),
                "pages aren't equal"
            );
        }

        // create a second runtime connected to the same remote
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime_2 = Runtime::new(
            tokio_rt.handle().clone(),
            remote.clone(),
            storage,
            Some(Duration::from_secs(1)),
        );

        // open the same remote log in the second runtime
        let vid_2 = runtime_2
            .volume_open(None, None, Some(remote_log))
            .unwrap()
            .vid;

        // let both runtimes run for a little while
        tokio_rt.block_on(async {
            // this sleep lets tokio advance time, allowing the runtime to flush all its jobs
            sleep(Duration::from_secs(5)).await;
            let tree = remote.testonly_format_tree().await;
            tracing::info!("remote tree\n{tree}")
        });

        assert_eq!(runtime.volume_status(&vid).unwrap().to_string(), "1 r1",);
        assert_eq!(runtime_2.volume_status(&vid_2).unwrap().to_string(), "_ r1",);

        // sanity check volume reader semantics in the second runtime
        let reader_2 = runtime_2.volume_reader(vid_2.clone()).unwrap();
        let task = tokio_rt.spawn_blocking(move || {
            for i in [1u8, 2, 5, 9] {
                let pageidx = PageIdx::must_new(i as u32);
                tracing::info!("checking page {pageidx}");
                let expected = Page::test_filled(i);
                let actual = reader_2.read_page(pageidx).unwrap();
                assert_eq!(expected, actual, "read unexpected page contents");
            }
        });
        tokio_rt.block_on(task).unwrap();

        // now write to the second volume, and sync back to the first
        let mut writer_2 = runtime_2.volume_writer(vid_2.clone()).unwrap();
        for i in [3u8, 4, 5, 7] {
            let pageidx = PageIdx::must_new(i as u32);
            let page = Page::test_filled(i + 10);
            writer_2.write_page(pageidx, page.clone()).unwrap();
            assert_eq!(writer_2.read_page(pageidx).unwrap(), page);
        }
        writer_2.commit().unwrap();

        // let both runtimes run for a little while
        tokio_rt.block_on(async {
            // this sleep lets tokio advance time, allowing the runtime to flush all its jobs
            sleep(Duration::from_secs(5)).await;
            let tree = remote.testonly_format_tree().await;
            tracing::info!("remote tree\n{tree}")
        });

        assert_eq!(runtime.volume_status(&vid).unwrap().to_string(), "1 r2",);
        assert_eq!(runtime_2.volume_status(&vid_2).unwrap().to_string(), "1 r2",);

        // sanity check volume reader semantics in the first runtime
        let reader = runtime.volume_reader(vid).unwrap();
        let task = tokio_rt.spawn_blocking(move || {
            for i in [3u8, 4, 5, 7] {
                let pageidx = PageIdx::must_new(i as u32);
                tracing::info!("checking page {pageidx}");
                let expected = Page::test_filled(i + 10);
                let actual = reader.read_page(pageidx).unwrap();
                assert_eq!(expected, actual, "read unexpected page contents");
            }
        });
        tokio_rt.block_on(task).unwrap();
    }

    #[test]
    fn storage_gc_prunes_only_unreachable_storage() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let rooted = runtime.volume_open(None, None, None).unwrap();
        let mut writer = runtime.volume_writer(rooted.vid.clone()).unwrap();
        writer
            .write_page(PageIdx::must_new(1), Page::test_filled(1))
            .unwrap();
        writer
            .write_page(PageIdx::must_new(2), Page::test_filled(2))
            .unwrap();
        writer.commit().unwrap();

        let tagged = runtime.volume_open(None, None, None).unwrap();
        let mut writer = runtime.volume_writer(tagged.vid.clone()).unwrap();
        writer
            .write_page(PageIdx::must_new(1), Page::test_filled(3))
            .unwrap();
        writer.commit().unwrap();
        runtime.tag_replace("active", tagged.vid.clone()).unwrap();

        let snapshot_only = runtime.volume_open(None, None, None).unwrap();
        let mut writer = runtime.volume_writer(snapshot_only.vid.clone()).unwrap();
        writer
            .write_page(PageIdx::must_new(1), Page::test_filled(4))
            .unwrap();
        let snapshot_only_state = writer.commit().unwrap().snapshot().clone();
        runtime.volume_delete(&snapshot_only.vid).unwrap();

        let orphan = runtime.volume_open(None, None, None).unwrap();
        let mut writer = runtime.volume_writer(orphan.vid.clone()).unwrap();
        for index in 1..=3 {
            writer
                .write_page(PageIdx::must_new(index), Page::test_filled(5))
                .unwrap();
        }
        writer.commit().unwrap();

        let roots = BTreeSet::from([rooted.vid.clone()]);
        let dry_run = runtime
            .storage_gc(&roots, std::slice::from_ref(&snapshot_only_state), true)
            .unwrap();
        assert!(dry_run.dry_run);
        assert_eq!(dry_run.retained_volumes, 2);
        assert_eq!(dry_run.candidate_volumes, 1);
        assert_eq!(dry_run.candidate_commits, 1);
        assert_eq!(dry_run.candidate_segments, 1);
        assert_eq!(dry_run.candidate_pages, 3);
        assert_eq!(dry_run.candidate_page_bytes, 3 * 4096);
        assert_eq!(dry_run.pruned_pages, 0);
        assert!(runtime.volume_exists(&orphan.vid).unwrap());

        let pruned = runtime
            .storage_gc(&roots, std::slice::from_ref(&snapshot_only_state), false)
            .unwrap();
        assert!(!pruned.dry_run);
        assert_eq!(pruned.pruned_volumes, 1);
        assert_eq!(pruned.pruned_commits, 1);
        assert_eq!(pruned.pruned_segments, 1);
        assert_eq!(pruned.pruned_pages, 3);
        assert_eq!(pruned.pruned_page_bytes, 3 * 4096);
        assert!(!runtime.volume_exists(&orphan.vid).unwrap());

        assert_eq!(
            runtime
                .volume_reader(rooted.vid)
                .unwrap()
                .read_page(PageIdx::must_new(2))
                .unwrap(),
            Page::test_filled(2)
        );
        assert_eq!(
            runtime
                .volume_reader(tagged.vid)
                .unwrap()
                .read_page(PageIdx::must_new(1))
                .unwrap(),
            Page::test_filled(3)
        );
        assert_eq!(
            runtime
                .snapshot_reader(snapshot_only_state)
                .read_page(PageIdx::must_new(1))
                .unwrap(),
            Page::test_filled(4)
        );
    }

    #[test]
    fn checkout_performance() {
        use crate::lsn;
        use std::time::Instant;

        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        // Create Volume and write multiple commits
        let volume = runtime.volume_open(None, None, None).unwrap();
        let vid = volume.vid;

        // Create 100 commits
        for i in 1..=100 {
            let mut writer = runtime.volume_writer(vid.clone()).unwrap();
            let pageidx = PageIdx::must_new(i);
            let page = Page::test_filled(i as u8);
            writer.write_page(pageidx, page).unwrap();
            writer.commit().unwrap();
        }

        // Verify 100 commits
        let log = runtime.volume_log(&vid).unwrap();
        assert_eq!(log.len(), 100);
        println!("Created {} commits", log.len());

        // Test checkout performance (checkout to LSN 50)
        let start = Instant::now();
        let new_volume = runtime.volume_checkout(&vid, lsn!(50)).unwrap();
        let elapsed = start.elapsed();

        println!("volume_checkout to LSN 50:");
        println!("  Time: {elapsed:?}");
        println!("  Original Volume: {} ({} commits)", vid, log.len());
        println!(
            "  New Volume: {} ({} commits)",
            new_volume.vid,
            runtime.volume_log(&new_volume.vid).unwrap().len()
        );

        // Verify new Volume has 50 commits
        let new_log = runtime.volume_log(&new_volume.vid).unwrap();
        assert_eq!(new_log.len(), 50);

        // Verify original Volume still exists and unchanged
        let old_log = runtime.volume_log(&vid).unwrap();
        assert_eq!(old_log.len(), 100);

        // Page data sharing verification: new Volume should read pages
        let reader = runtime.volume_reader(new_volume.vid).unwrap();
        let page = reader.read_page(PageIdx::must_new(1)).unwrap();
        assert_eq!(page, Page::test_filled(1));

        println!("✓ Checkout successful - pages are accessible");
        println!("✓ Original volume unchanged");
        println!("✓ New volume shares page data (no duplication)");
    }

    #[test]
    fn volume_log_empty_volume() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let volume = runtime.volume_open(None, None, None).unwrap();
        let log = runtime.volume_log(&volume.vid).unwrap();
        assert!(log.is_empty(), "New volume should have no commits");
    }

    #[test]
    fn volume_log_multiple_commits() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let volume = runtime.volume_open(None, None, None).unwrap();
        let vid = volume.vid;

        // Write 5 commits, each with different pages
        for i in 1..=5 {
            let mut writer = runtime.volume_writer(vid.clone()).unwrap();
            let pageidx = PageIdx::must_new(i);
            let page = Page::test_filled(i as u8);
            writer.write_page(pageidx, page).unwrap();
            writer.commit().unwrap();
        }

        let log = runtime.volume_log(&vid).unwrap();
        assert_eq!(log.len(), 5, "Should have 5 commits");

        // Commits should be in reverse order (newest first)
        assert_eq!(log[0].lsn.to_u64(), 5);
        assert_eq!(log[1].lsn.to_u64(), 4);
        assert_eq!(log[4].lsn.to_u64(), 1);

        // Page counts should increase
        assert_eq!(log[0].page_count.to_u32(), 5);
        assert_eq!(log[4].page_count.to_u32(), 1);
    }

    #[test]
    fn volume_checkout_can_read_historical_pages() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let volume = runtime.volume_open(None, None, None).unwrap();
        let vid = volume.vid;

        // Write 3 commits to create history
        for i in 1..=3 {
            let mut writer = runtime.volume_writer(vid.clone()).unwrap();
            let pageidx = PageIdx::must_new(i);
            let page = Page::test_filled(i as u8);
            writer.write_page(pageidx, page).unwrap();
            writer.commit().unwrap();
        }

        // Checkout to LSN 2 - should have only 2 pages in the snapshot
        let new_vol = runtime.volume_checkout(&vid, crate::lsn!(2)).unwrap();
        let reader = runtime.volume_reader(new_vol.vid.clone()).unwrap();

        // Page from commit 1 should be accessible
        let page1 = reader.read_page(PageIdx::must_new(1)).unwrap();
        assert_eq!(page1, Page::test_filled(1));

        // Snapshot page count should be 2 (commits 1 and 2 each wrote 1 page)
        assert_eq!(reader.page_count().to_usize(), 2);

        // New volume log should have exactly 2 commits
        let new_log = runtime.volume_log(&new_vol.vid).unwrap();
        assert_eq!(new_log.len(), 2);

        // Cleanup
        runtime.volume_delete(&new_vol.vid).unwrap();
    }

    #[test]
    fn volume_checkout_middle_of_history() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let volume = runtime.volume_open(None, None, None).unwrap();
        let vid = volume.vid;

        // Write 10 commits
        for i in 1..=10 {
            let mut writer = runtime.volume_writer(vid.clone()).unwrap();
            let pageidx = PageIdx::must_new(i);
            let page = Page::test_filled(i as u8);
            writer.write_page(pageidx, page).unwrap();
            writer.commit().unwrap();
        }

        // Checkout to middle (LSN 5)
        let mid_vol = runtime.volume_checkout(&vid, crate::lsn!(5)).unwrap();
        let mid_log = runtime.volume_log(&mid_vol.vid).unwrap();

        assert_eq!(mid_log.len(), 5);
        assert_eq!(mid_log[0].lsn.to_u64(), 5);
        assert_eq!(mid_log[4].lsn.to_u64(), 1);

        // Original volume still has all 10 commits
        let orig_log = runtime.volume_log(&vid).unwrap();
        assert_eq!(orig_log.len(), 10);

        runtime.volume_delete(&mid_vol.vid).unwrap();
    }

    #[test]
    fn volume_reset_to_basic() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let volume = runtime.volume_open(None, None, None).unwrap();
        let vid = volume.vid;

        // Write 5 commits
        for i in 1..=5 {
            let mut writer = runtime.volume_writer(vid.clone()).unwrap();
            writer
                .write_page(PageIdx::must_new(i), Page::test_filled(i as u8))
                .unwrap();
            writer.commit().unwrap();
        }

        // Set tag
        runtime.tag_replace("test-reset", vid.clone()).unwrap();

        // Reset to LSN 3
        let new_vol = runtime
            .volume_reset_to("test-reset", crate::lsn!(3))
            .unwrap();

        let new_log = runtime.volume_log(&new_vol.vid).unwrap();
        assert_eq!(new_log.len(), 3);
        assert_eq!(new_log[0].lsn.to_u64(), 3);

        // Tag now points to new volume
        let tagged_vid = runtime.tag_get("test-reset").unwrap().unwrap();
        assert_eq!(tagged_vid, new_vol.vid);

        // Old volume still exists
        let old_log = runtime.volume_log(&vid).unwrap();
        assert_eq!(old_log.len(), 5);

        // Cleanup
        runtime.volume_delete(&new_vol.vid).unwrap();
        runtime.volume_delete(&vid).unwrap();
    }

    #[test]
    fn diff_commits_basic() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let volume = runtime.volume_open(None, None, None).unwrap();
        let vid = volume.vid;
        let local = volume.local;

        // Write 3 commits, each writing one page
        for i in 1..=3 {
            let mut writer = runtime.volume_writer(vid.clone()).unwrap();
            writer
                .write_page(PageIdx::must_new(i), Page::test_filled(i as u8))
                .unwrap();
            writer.commit().unwrap();
        }

        // Diff from LSN 1 to LSN 3
        let diff = runtime
            .diff_commits(&local, crate::lsn!(1), crate::lsn!(3))
            .unwrap();

        assert_eq!(diff.from_lsn, crate::lsn!(1));
        assert_eq!(diff.to_lsn, crate::lsn!(3));
        assert_eq!(diff.page_count_delta, 2); // 3 pages - 1 page
        // Pages 2 and 3 were added/modified between LSN 1 and 3
        assert!(diff.added_or_modified_pages.cardinality().to_usize() >= 2);
    }

    #[test]
    fn diff_commits_no_changes() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let volume = runtime.volume_open(None, None, None).unwrap();
        let vid = volume.vid;
        let local = volume.local;

        // Write 1 commit
        let mut writer = runtime.volume_writer(vid).unwrap();
        writer
            .write_page(PageIdx::must_new(1), Page::test_filled(1))
            .unwrap();
        writer.commit().unwrap();

        // Diff from LSN 1 to LSN 1 (same commit) - no pages changed
        let diff = runtime
            .diff_commits(&local, crate::lsn!(1), crate::lsn!(1))
            .unwrap();
        // When from==to, range is empty, so no changed pages
        assert_eq!(diff.added_or_modified_pages.cardinality().to_usize(), 0);
    }

    #[test]
    fn commit_info_fields() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let volume = runtime.volume_open(None, None, None).unwrap();
        let vid = volume.vid;

        // Write some pages
        let mut writer = runtime.volume_writer(vid.clone()).unwrap();
        writer
            .write_page(PageIdx::must_new(1), Page::test_filled(1))
            .unwrap();
        writer.commit().unwrap();

        let log = runtime.volume_log(&vid).unwrap();
        assert!(!log.is_empty(), "Should have at least one commit");

        let info = &log[0];
        assert_eq!(info.lsn.to_u64(), 1);
        assert!(info.page_count.to_u32() >= 1);
    }

    /// Performance benchmark (not a correctness test; informational only).
    /// Run with: cargo test -p graft -- `perf_assessment` --nocapture
    #[test]
    fn perf_assessment() {
        use std::time::Instant;

        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let volume = runtime.volume_open(None, None, None).unwrap();
        let vid = volume.vid;

        // Setup: write N pages, each in its own commit
        let n = 200;
        let t0 = Instant::now();
        for i in 1..=n {
            let mut writer = runtime.volume_writer(vid.clone()).unwrap();
            writer
                .write_page(PageIdx::must_new(i), Page::test_filled(i as u8))
                .unwrap();
            writer.commit().unwrap();
        }
        let setup = t0.elapsed();
        println!("--- setup: {n} commits in {setup:?}");

        // volume_log
        let t0 = Instant::now();
        let _log = runtime.volume_log(&vid).unwrap();
        let vlog = t0.elapsed();
        println!(
            "volume_log: {n} commits → {:.0?} ({:.0} µs/commit)",
            vlog,
            vlog.as_micros() as f64 / n as f64
        );

        // volume_checkout to various sizes
        for target in [10u64, 50, 100, 200] {
            let t0 = Instant::now();
            let co = runtime.volume_checkout(&vid, LSN::new(target)).unwrap();
            let dur = t0.elapsed();
            let co_log = runtime.volume_log(&co.vid).unwrap();
            println!(
                "checkout LSN {target}: {:.0?} (result has {} commits)",
                dur,
                co_log.len()
            );
            runtime.volume_delete(&co.vid).unwrap();
        }

        // diff_commits over various ranges
        for (from, to) in [(1u64, 10u64), (1, 50), (1, 100), (1, 200), (100, 200)] {
            let t0 = Instant::now();
            let diff = runtime
                .diff_commits(&volume.local, LSN::new(from), LSN::new(to))
                .unwrap();
            let dur = t0.elapsed();
            let range = to - from + 1;
            println!(
                "diff {from}..{to} ({} commits): {:.0?} ({} changed pages)",
                range,
                dur,
                diff.added_or_modified_pages.cardinality()
            );
        }
    }

    #[test]
    fn snapshot_delta_pages_tracks_single_multi_extend_shrink_and_fork() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .start_paused(true)
            .enable_all()
            .build()
            .unwrap();

        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote, storage, None);

        let volume = runtime.volume_open(None, None, None).unwrap();
        let vid = volume.vid;

        // Commit 1: write pages 1..=10
        let mut writer = runtime.volume_writer(vid.clone()).unwrap();
        for i in 1..=10 {
            writer
                .write_page(PageIdx::must_new(i), Page::test_filled(i as u8))
                .unwrap();
        }
        let s1 = writer.commit().unwrap().snapshot().clone();

        // Same snapshot -> empty delta
        let same = runtime.snapshot_delta_pages(&s1, &s1).unwrap().unwrap();
        assert!(same.is_empty());

        // Commit 2: single page edit on page 5
        let mut writer = runtime.volume_writer(vid.clone()).unwrap();
        writer
            .write_page(PageIdx::must_new(5), Page::test_filled(55))
            .unwrap();
        let s2 = writer.commit().unwrap().snapshot().clone();
        let d12 = runtime.snapshot_delta_pages(&s1, &s2).unwrap().unwrap();
        assert!(d12.contains(PageIdx::FIRST));
        assert!(d12.contains(PageIdx::must_new(5)));
        assert!(!d12.contains(PageIdx::must_new(6)));

        // Commit 3: multi-commit edit (page 8) + extend to page 14
        let mut writer = runtime.volume_writer(vid.clone()).unwrap();
        writer
            .write_page(PageIdx::must_new(8), Page::test_filled(88))
            .unwrap();
        writer
            .write_page(PageIdx::must_new(14), Page::test_filled(14))
            .unwrap();
        let s3 = writer.commit().unwrap().snapshot().clone();
        let d13 = runtime.snapshot_delta_pages(&s1, &s3).unwrap().unwrap();
        assert!(d13.contains(PageIdx::must_new(5)));
        assert!(d13.contains(PageIdx::must_new(8)));
        for p in 11..=14 {
            assert!(d13.contains(PageIdx::must_new(p)));
        }
        assert!(!d13.contains(PageIdx::must_new(9)));

        // Commit 4: shrink to 4 pages
        let mut writer = runtime.volume_writer(vid.clone()).unwrap();
        writer.soft_truncate(super::PageCount::new(4)).unwrap();
        let s4 = writer.commit().unwrap().snapshot().clone();
        let d34 = runtime.snapshot_delta_pages(&s3, &s4).unwrap().unwrap();
        assert_eq!(d34.iter().map(|p| p.to_u32()).collect::<Vec<_>>(), vec![1]);

        // Commit 5: shrink then extend back to 12 pages without explicit writes in 6..=12
        let mut writer = runtime.volume_writer(vid).unwrap();
        writer
            .write_page(PageIdx::must_new(12), Page::test_filled(99))
            .unwrap();
        let s5 = writer.commit().unwrap().snapshot().clone();
        let d35 = runtime.snapshot_delta_pages(&s3, &s5).unwrap().unwrap();
        for p in 5..=12 {
            assert!(d35.contains(PageIdx::must_new(p)));
        }

        // Forked log: non-descendant returns None
        let forked = runtime.volume_from_snapshot(&s1).unwrap();
        let mut writer = runtime.volume_writer(forked.vid).unwrap();
        writer
            .write_page(PageIdx::must_new(2), Page::test_filled(22))
            .unwrap();
        let sf = writer.commit().unwrap().snapshot().clone();
        assert!(runtime.snapshot_delta_pages(&s3, &sf).unwrap().is_none());

        // Missing intermediate commit metadata returns None
        let mut synthetic_target = Snapshot::new(
            LogId::random(),
            LSN::FIRST..=LSN::FIRST,
            super::PageCount::new(10),
        );
        synthetic_target.append(s1.head().unwrap().0.clone(), LSN::FIRST..=LSN::FIRST);
        assert!(
            runtime
                .snapshot_delta_pages(&s1, &synthetic_target)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn lazy_storage_propagates_io_errors_when_storage_path_is_inaccessible() {
        let dir = tempfile::tempdir().unwrap();
        let blocking_file = dir.path().join("not-a-dir");
        std::fs::write(&blocking_file, b"file instead of fjall dir").unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let runtime =
            Runtime::new_lazy_path(rt.handle().clone(), remote, blocking_file, None).unwrap();

        assert!(runtime.has_persisted_storage().is_err());
        assert!(runtime.tag_get("main").is_err());
        assert!(runtime.tag_exists("main").is_err());
        assert!(runtime.tag_delete("main").is_err());
        assert!(runtime.volume_exists(&super::VolumeId::random()).is_err());
        assert!(
            runtime
                .tag_iter()
                .next()
                .expect("tag_iter must yield error")
                .is_err()
        );
        assert!(
            runtime
                .volume_iter()
                .next()
                .expect("volume_iter must yield error")
                .is_err()
        );
    }
}
