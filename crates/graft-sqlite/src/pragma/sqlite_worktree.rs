use graft::volume_writer::VolumeWriter;
use rusqlite::{Connection, ErrorCode, OpenFlags, backup::Backup};
use std::collections::VecDeque;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(target_os = "macos")]
use std::{
    ffi::{CString, c_char, c_int},
    os::unix::ffi::OsStrExt,
};
use std::{
    fs::OpenOptions,
    io::{BufReader, BufWriter},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;

use super::*;

const PAGE_HASH_CACHE_MAGIC: &[u8; 16] = b"graft-page-index";
const PAGE_HASH_CACHE_VERSION: u32 = 5;
const PAGE_HASH_BYTES: usize = 32;
const PAGE_HASH_CHUNK_PAGES: usize = 64;
const PAGE_HASH_CHUNK_BYTES: usize = PAGE_HASH_CHUNK_PAGES * PAGESIZE.as_usize();
const PAGE_HASH_CACHE_HEADER_BYTES: usize = PAGE_HASH_CACHE_MAGIC.len() + 12;
const PAGE_HASH_CACHE_CHECKSUM_BYTES: usize = 32;
const PAGE_SCAN_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const MIN_PAGE_HASH_CACHE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PAGE_HASH_CACHE_ENTRIES: usize = 4;
const MAX_WORKTREE_DIFF_PROBES: usize = 16;
const WORKTREE_DIFF_PROBE_VERSION: u32 = 5;
const MAX_PERSISTED_DIFF_PROBE_BYTES: u64 = 64 * 1024;
const PAGE_OWNERSHIP_CACHE_VERSION: u32 = 1;
const MAX_PAGE_OWNERSHIP_CACHE_BYTES: u64 = 16 * 1024 * 1024;
const SQLITE_FILE_CHANGE_COUNTER_OFFSET: usize = 24;
const SQLITE_SCHEMA_COOKIE_OFFSET: usize = 40;
const SQLITE_VERSION_VALID_FOR_OFFSET: usize = 92;
const SQLITE_LIBRARY_VERSION_OFFSET: usize = 96;
const SQLITE_VOLATILE_HEADER_FIELD_BYTES: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WorktreeFileFingerprint {
    pub(super) len: u64,
    pub(super) modified_nanos: Option<u128>,
    #[cfg(unix)]
    pub(super) device: u64,
    #[cfg(unix)]
    pub(super) inode: u64,
    #[cfg(unix)]
    pub(super) ctime_seconds: i64,
    #[cfg(unix)]
    pub(super) ctime_nanos: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) wal: Option<Box<WorktreeFileFingerprint>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) journal: Option<Box<WorktreeFileFingerprint>>,
}

#[derive(Clone, PartialEq, Eq)]
struct WorktreeDiffProbeIdentity {
    path: PathBuf,
    expected_index: PathBuf,
    fingerprint: WorktreeFileFingerprint,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WorktreeDiffProbe {
    matches: bool,
    table_candidates: Option<BTreeSet<String>>,
    #[serde(skip)]
    changed_pages: Option<BTreeSet<u32>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SqlitePageOwnershipRange {
    first_page: u32,
    last_page: u32,
    table: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SqlitePageOwnershipIndex {
    page_count: u32,
    ranges: Vec<SqlitePageOwnershipRange>,
}

#[derive(Serialize, Deserialize)]
struct PersistedSqlitePageOwnershipPayload {
    version: u32,
    index: SqlitePageOwnershipIndex,
}

#[derive(Serialize, Deserialize)]
struct PersistedSqlitePageOwnership {
    payload: PersistedSqlitePageOwnershipPayload,
    checksum: String,
}

impl SqlitePageOwnershipIndex {
    fn table_for_page(&self, page_number: u32) -> Option<&str> {
        let index = self
            .ranges
            .partition_point(|range| range.last_page < page_number);
        self.ranges.get(index).and_then(|range| {
            (range.first_page <= page_number && page_number <= range.last_page)
                .then_some(range.table.as_str())
        })
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedWorktreeDiffProbePayload {
    version: u32,
    fingerprint: WorktreeFileFingerprint,
    probe: WorktreeDiffProbe,
}

#[derive(Serialize, Deserialize)]
struct PersistedWorktreeDiffProbe {
    payload: PersistedWorktreeDiffProbePayload,
    checksum: String,
}

static WORKTREE_DIFF_PROBES: OnceLock<
    Mutex<VecDeque<(WorktreeDiffProbeIdentity, WorktreeDiffProbe)>>,
> = OnceLock::new();

type CleanMainDbFingerprintMap =
    std::collections::HashMap<(PathBuf, blake3::Hash), (WorktreeFileFingerprint, BTreeSet<u32>)>;

static CLEAN_MAIN_DB_FINGERPRINTS: OnceLock<Mutex<CleanMainDbFingerprintMap>> = OnceLock::new();

fn record_clean_main_db_fingerprint(
    path: &Path,
    state: &CommitFileState,
    wal_pages: BTreeSet<u32>,
) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    let Ok(state_hash) = sqlite_page_index_state_hash(state) else {
        return;
    };
    let main_fp = worktree_file_fingerprint(&metadata);
    let cache =
        CLEAN_MAIN_DB_FINGERPRINTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut guard = cache.lock();
    if guard.len() >= 64 {
        guard.clear();
    }
    guard.insert((path.to_path_buf(), state_hash), (main_fp, wal_pages));
}

fn wal_candidate_pages_if_main_unchanged(
    path: &Path,
    expected_state: &CommitFileState,
    overlay: &WalOverlay,
) -> Option<BTreeSet<u32>> {
    let metadata = std::fs::metadata(path).ok()?;
    let current_main_fp = worktree_file_fingerprint(&metadata);
    let state_hash = sqlite_page_index_state_hash(expected_state).ok()?;
    let cache =
        CLEAN_MAIN_DB_FINGERPRINTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let guard = cache.lock();
    let (recorded_fp, prev_wal_pages) = guard.get(&(path.to_path_buf(), state_hash))?;
    if *recorded_fp != current_main_fp {
        return None;
    }
    let mut candidates = BTreeSet::new();
    let expected_pages = expected_state.snapshot.page_count.to_u32();
    let current_pages = overlay.effective_page_count;
    let max_pages = expected_pages.max(current_pages);
    if max_pages >= 1 {
        candidates.insert(1);
    }
    for &p in overlay.page_offsets.keys() {
        if p <= max_pages {
            candidates.insert(p);
        }
    }
    for &p in prev_wal_pages {
        if p <= max_pages {
            candidates.insert(p);
        }
    }
    let min_pages = expected_pages.min(current_pages);
    for p in (min_pages + 1)..=max_pages {
        candidates.insert(p);
    }
    Some(candidates)
}

pub(super) const SQLITE_PAGE_HASH_CHUNK_PAGES: usize = PAGE_HASH_CHUNK_PAGES;
pub(super) const SQLITE_MIN_PAGE_HASH_CACHE_FILE_BYTES: u64 = MIN_PAGE_HASH_CACHE_FILE_BYTES;

pub(super) fn hash_sqlite_page_chunk(first_page: u32, bytes: &[u8]) -> [u8; PAGE_HASH_BYTES] {
    *sqlite_page_chunk_hash(first_page, bytes).as_bytes()
}

pub(super) fn worktree_file_fingerprint(metadata: &std::fs::Metadata) -> WorktreeFileFingerprint {
    WorktreeFileFingerprint {
        len: metadata.len(),
        modified_nanos: metadata.modified().ok().and_then(system_time_nanos),
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
        #[cfg(unix)]
        ctime_seconds: metadata.ctime(),
        #[cfg(unix)]
        ctime_nanos: metadata.ctime_nsec(),
        wal: None,
        journal: None,
    }
}

fn optional_sidecar_fingerprint(
    path: &Path,
    suffix: &str,
) -> Result<Option<Box<WorktreeFileFingerprint>>, ErrCtx> {
    let sidecar_path = PathBuf::from(format!("{}{suffix}", path.display()));
    match std::fs::metadata(&sidecar_path) {
        Ok(metadata) => Ok(Some(Box::new(worktree_file_fingerprint(&metadata)))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn worktree_file_fingerprint_for_path(path: &Path) -> Result<WorktreeFileFingerprint, ErrCtx> {
    let metadata = std::fs::metadata(path)?;
    let mut fp = worktree_file_fingerprint(&metadata);
    fp.wal = optional_sidecar_fingerprint(path, "-wal")?;
    fp.journal = optional_sidecar_fingerprint(path, "-journal")?;
    Ok(fp)
}

fn worktree_diff_probe_identity(
    path: &Path,
    cache: &SqlitePageHashCache,
    expected: &CommitFileState,
) -> Result<WorktreeDiffProbeIdentity, ErrCtx> {
    Ok(WorktreeDiffProbeIdentity {
        path: path.to_path_buf(),
        expected_index: cache.path_for_state(expected)?,
        fingerprint: worktree_file_fingerprint_for_path(path)?,
    })
}

fn system_time_nanos(time: SystemTime) -> Option<u128> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|value| value.as_nanos())
}

fn load_worktree_diff_probe(identity: &WorktreeDiffProbeIdentity) -> Option<WorktreeDiffProbe> {
    WORKTREE_DIFF_PROBES
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .iter()
        .rev()
        .find(|(candidate, _)| candidate == identity)
        .map(|(_, probe)| probe.clone())
}

fn store_worktree_diff_probe(identity: WorktreeDiffProbeIdentity, probe: WorktreeDiffProbe) {
    let mut probes = WORKTREE_DIFF_PROBES
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock();
    probes.retain(|(candidate, _)| candidate != &identity);
    probes.push_back((identity, probe));
    while probes.len() > MAX_WORKTREE_DIFF_PROBES {
        probes.pop_front();
    }
}

pub(super) fn record_verified_worktree_diff_probe(
    repo: &Repository,
    key: &str,
    path: &Path,
    state: &CommitFileState,
    fingerprint: WorktreeFileFingerprint,
) {
    let cache = SqlitePageHashCache::new(repo, key);
    let Ok(expected_index) = cache.path_for_state(state) else {
        return;
    };
    let identity = WorktreeDiffProbeIdentity {
        path: path.to_path_buf(),
        expected_index,
        fingerprint,
    };
    let probe = WorktreeDiffProbe {
        matches: true,
        table_candidates: Some(BTreeSet::new()),
        changed_pages: Some(BTreeSet::new()),
    };
    if let Err(error) = cache.store_probe(state, &identity.fingerprint, &probe) {
        tracing::debug!(
            ?error,
            "failed to persist post-checkout SQLite worktree probe"
        );
    }
    store_worktree_diff_probe(identity, probe);
}

#[cfg(not(target_os = "windows"))]
fn is_non_empty_rollback_sqlite_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_file() || metadata.len() < PAGESIZE.as_u64() {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0_u8; 100];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    &header[..16] == b"SQLite format 3\0" && header[18] == 1 && header[19] == 1
}

/// Replaces `destination` with a newly materialized `SQLite` file and returns a
/// fingerprint captured while an exclusive `SQLite` transaction protects that
/// exact inode from concurrent external writers.
pub(super) fn replace_sqlite_file_and_capture_clean_fingerprint(
    temporary: &Path,
    destination: &Path,
    replacement_guard: Option<SqliteReplacementGuard>,
    replace: impl FnOnce(&Path, &Path, Option<SqliteReplacementGuard>) -> Result<(), ErrCtx>,
) -> Result<Option<WorktreeFileFingerprint>, ErrCtx> {
    #[cfg(target_os = "windows")]
    {
        replace(temporary, destination, replacement_guard)?;
        Ok(None)
    }

    #[cfg(not(target_os = "windows"))]
    {
        if !is_non_empty_rollback_sqlite_file(temporary) {
            replace(temporary, destination, replacement_guard)?;
            return Ok(None);
        }

        let pre_rename = worktree_file_fingerprint(&std::fs::metadata(temporary)?);
        let lock_connection = Connection::open_with_flags(
            temporary,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()
        .and_then(
            |connection| match connection.execute_batch("BEGIN EXCLUSIVE") {
                Ok(()) => Some(connection),
                Err(_) => None,
            },
        );

        replace(temporary, destination, replacement_guard)?;

        let post_rename = lock_connection.as_ref().and_then(|_| {
            std::fs::metadata(destination)
                .ok()
                .map(|metadata| worktree_file_fingerprint(&metadata))
        });

        if let Some(connection) = lock_connection {
            let _ = connection.execute_batch("ROLLBACK");
        }

        Ok(post_rename.filter(|post| {
            post.len == pre_rename.len
                && post.modified_nanos == pre_rename.modified_nanos
                && post.device == pre_rename.device
                && post.inode == pre_rename.inode
        }))
    }
}

/// A content-addressed page index for one repository `SQLite` path.
///
/// The file name binds the index to an exact `CommitFileState`. The body is checksummed before any
/// page hashes are trusted, so a missing, stale, truncated, or corrupted cache only disables the
/// optimization and falls back to the authoritative page comparison.
struct SqlitePageHashCache {
    directory: PathBuf,
}

impl SqlitePageHashCache {
    fn new(repo: &Repository, key: &str) -> Self {
        let key_hash = blake3::hash(key.as_bytes()).to_hex();
        Self {
            directory: repo
                .graft_dir()
                .join("cache")
                .join("sqlite-pages")
                .join(key_hash.as_str()),
        }
    }

    fn path_for_state(&self, state: &CommitFileState) -> Result<PathBuf, ErrCtx> {
        let state_hash = sqlite_page_index_state_hash(state)?;
        Ok(self.directory.join(format!("pages-v5-{state_hash}.bin")))
    }

    fn probe_path_for_state(&self, state: &CommitFileState) -> Result<PathBuf, ErrCtx> {
        let state_hash = sqlite_page_index_state_hash(state)?;
        Ok(self
            .directory
            .join(format!("worktree-probe-v5-{state_hash}.json")))
    }

    fn ownership_path_for_state(&self, state: &CommitFileState) -> Result<PathBuf, ErrCtx> {
        let state_hash = sqlite_page_index_state_hash(state)?;
        Ok(self
            .directory
            .join(format!("page-ownership-v1-{state_hash}.json")))
    }

    fn load_ownership(
        &self,
        state: &CommitFileState,
    ) -> Result<Option<SqlitePageOwnershipIndex>, ErrCtx> {
        let path = self.ownership_path_for_state(state)?;
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) if metadata.len() <= MAX_PAGE_OWNERSHIP_CACHE_BYTES => metadata,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        debug_assert!(metadata.len() <= MAX_PAGE_OWNERSHIP_CACHE_BYTES);
        let persisted: PersistedSqlitePageOwnership = serde_json::from_slice(&std::fs::read(path)?)
            .map_err(|error| {
                ErrCtx::InvalidCommand(
                    format!("failed to decode persisted SQLite page ownership: {error}").into(),
                )
            })?;
        let payload_bytes = serde_json::to_vec(&persisted.payload).map_err(|error| {
            ErrCtx::InvalidCommand(
                format!("failed to verify persisted SQLite page ownership: {error}").into(),
            )
        })?;
        if persisted.payload.version != PAGE_OWNERSHIP_CACHE_VERSION
            || persisted.payload.index.page_count != state.snapshot.page_count.to_u32()
            || blake3::hash(&payload_bytes).to_hex().as_str() != persisted.checksum
        {
            return Ok(None);
        }
        Ok(Some(persisted.payload.index))
    }

    fn load_probe(
        &self,
        state: &CommitFileState,
        fingerprint: &WorktreeFileFingerprint,
    ) -> Result<Option<WorktreeDiffProbe>, ErrCtx> {
        let path = self.probe_path_for_state(state)?;
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) if metadata.len() <= MAX_PERSISTED_DIFF_PROBE_BYTES => metadata,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        debug_assert!(metadata.len() <= MAX_PERSISTED_DIFF_PROBE_BYTES);
        let persisted: PersistedWorktreeDiffProbe = serde_json::from_slice(&std::fs::read(path)?)
            .map_err(|error| {
            ErrCtx::InvalidCommand(
                format!("failed to decode persisted SQLite worktree probe: {error}").into(),
            )
        })?;
        let payload_bytes = serde_json::to_vec(&persisted.payload).map_err(|error| {
            ErrCtx::InvalidCommand(
                format!("failed to verify persisted SQLite worktree probe: {error}").into(),
            )
        })?;
        if persisted.payload.version != WORKTREE_DIFF_PROBE_VERSION
            || &persisted.payload.fingerprint != fingerprint
            || blake3::hash(&payload_bytes).to_hex().as_str() != persisted.checksum
        {
            return Ok(None);
        }
        Ok(Some(persisted.payload.probe))
    }

    fn store_probe(
        &self,
        state: &CommitFileState,
        fingerprint: &WorktreeFileFingerprint,
        probe: &WorktreeDiffProbe,
    ) -> Result<(), ErrCtx> {
        std::fs::create_dir_all(&self.directory)?;
        let payload = PersistedWorktreeDiffProbePayload {
            version: WORKTREE_DIFF_PROBE_VERSION,
            fingerprint: fingerprint.clone(),
            probe: probe.clone(),
        };
        let payload_bytes = serde_json::to_vec(&payload).map_err(|error| {
            ErrCtx::InvalidCommand(
                format!("failed to encode persisted SQLite worktree probe: {error}").into(),
            )
        })?;
        let persisted = PersistedWorktreeDiffProbe {
            payload,
            checksum: blake3::hash(&payload_bytes).to_hex().to_string(),
        };
        let bytes = serde_json::to_vec(&persisted).map_err(|error| {
            ErrCtx::InvalidCommand(
                format!("failed to encode persisted SQLite worktree probe: {error}").into(),
            )
        })?;
        let final_path = self.probe_path_for_state(state)?;
        write_atomic_cache_file(&self.directory, &final_path, "worktree-probe-v5", &bytes)
    }

    fn store_ownership(
        &self,
        state: &CommitFileState,
        index: SqlitePageOwnershipIndex,
    ) -> Result<(), ErrCtx> {
        std::fs::create_dir_all(&self.directory)?;
        let payload = PersistedSqlitePageOwnershipPayload {
            version: PAGE_OWNERSHIP_CACHE_VERSION,
            index,
        };
        let payload_bytes = serde_json::to_vec(&payload).map_err(|error| {
            ErrCtx::InvalidCommand(
                format!("failed to encode persisted SQLite page ownership: {error}").into(),
            )
        })?;
        let persisted = PersistedSqlitePageOwnership {
            payload,
            checksum: blake3::hash(&payload_bytes).to_hex().to_string(),
        };
        let bytes = serde_json::to_vec(&persisted).map_err(|error| {
            ErrCtx::InvalidCommand(
                format!("failed to encode persisted SQLite page ownership: {error}").into(),
            )
        })?;
        let final_path = self.ownership_path_for_state(state)?;
        write_atomic_cache_file(&self.directory, &final_path, "page-ownership-v1", &bytes)
    }

    fn load(&self, state: &CommitFileState) -> Result<Option<Vec<[u8; PAGE_HASH_BYTES]>>, ErrCtx> {
        let path = self.path_for_state(state)?;
        let expected_page_count = state.snapshot.page_count.to_u32() as usize;
        let expected_hash_count = page_hash_chunk_count(expected_page_count);
        let expected_len = PAGE_HASH_CACHE_HEADER_BYTES
            .checked_add(
                expected_hash_count
                    .checked_mul(PAGE_HASH_BYTES)
                    .ok_or_else(page_hash_cache_size_error)?,
            )
            .and_then(|value| value.checked_add(PAGE_HASH_CACHE_CHECKSUM_BYTES))
            .ok_or_else(page_hash_cache_size_error)?;
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) if metadata.len() == expected_len as u64 => metadata,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        debug_assert_eq!(metadata.len(), expected_len as u64);
        let bytes = std::fs::read(path)?;
        if bytes.len() != expected_len
            || &bytes[..PAGE_HASH_CACHE_MAGIC.len()] != PAGE_HASH_CACHE_MAGIC
        {
            return Ok(None);
        }
        let version_offset = PAGE_HASH_CACHE_MAGIC.len();
        let version = u32::from_le_bytes(
            bytes[version_offset..version_offset + 4]
                .try_into()
                .expect("page-index version has a fixed width"),
        );
        let page_count = u32::from_le_bytes(
            bytes[version_offset + 4..version_offset + 8]
                .try_into()
                .expect("page-index count has a fixed width"),
        );
        let chunk_pages = u32::from_le_bytes(
            bytes[version_offset + 8..PAGE_HASH_CACHE_HEADER_BYTES]
                .try_into()
                .expect("page-index chunk size has a fixed width"),
        );
        if version != PAGE_HASH_CACHE_VERSION
            || page_count as usize != expected_page_count
            || chunk_pages as usize != PAGE_HASH_CHUNK_PAGES
        {
            return Ok(None);
        }
        let checksum_offset = bytes.len() - PAGE_HASH_CACHE_CHECKSUM_BYTES;
        let actual_checksum = blake3::hash(&bytes[..checksum_offset]);
        if actual_checksum.as_bytes() != &bytes[checksum_offset..] {
            return Ok(None);
        }
        let mut hashes = Vec::with_capacity(expected_hash_count);
        for hash in
            bytes[PAGE_HASH_CACHE_HEADER_BYTES..checksum_offset].chunks_exact(PAGE_HASH_BYTES)
        {
            hashes.push(
                hash.try_into()
                    .expect("validated page-index hashes have a fixed width"),
            );
        }
        Ok(Some(hashes))
    }

    fn store(
        &self,
        state: &CommitFileState,
        hashes: &[[u8; PAGE_HASH_BYTES]],
    ) -> Result<(), ErrCtx> {
        let page_count = state.snapshot.page_count.to_u32() as usize;
        if hashes.len() != page_hash_chunk_count(page_count) {
            return Err(page_hash_cache_size_error());
        }
        std::fs::create_dir_all(&self.directory)?;
        let final_path = self.path_for_state(state)?;
        let temp_path = self.directory.join(format!(
            ".pages-v5-{}-{}.tmp",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos())
        ));
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)?;
        let mut writer = BufWriter::new(file);
        let mut checksum = blake3::Hasher::new();
        write_page_hash_cache_bytes(&mut writer, &mut checksum, PAGE_HASH_CACHE_MAGIC)?;
        write_page_hash_cache_bytes(
            &mut writer,
            &mut checksum,
            &PAGE_HASH_CACHE_VERSION.to_le_bytes(),
        )?;
        write_page_hash_cache_bytes(
            &mut writer,
            &mut checksum,
            &(page_count as u32).to_le_bytes(),
        )?;
        write_page_hash_cache_bytes(
            &mut writer,
            &mut checksum,
            &(PAGE_HASH_CHUNK_PAGES as u32).to_le_bytes(),
        )?;
        for hash in hashes {
            write_page_hash_cache_bytes(&mut writer, &mut checksum, hash)?;
        }
        writer.write_all(checksum.finalize().as_bytes())?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);
        if let Err(error) = std::fs::rename(&temp_path, &final_path) {
            let _ = std::fs::remove_file(&temp_path);
            if !final_path.exists() {
                return Err(error.into());
            }
        }
        prune_page_hash_cache(&self.directory, &final_path);
        Ok(())
    }
}

fn write_atomic_cache_file(
    directory: &Path,
    final_path: &Path,
    prefix: &str,
    bytes: &[u8],
) -> Result<(), ErrCtx> {
    let temp_path = directory.join(format!(
        ".{prefix}-{}-{}.tmp",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos())
    ));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp_path)?;
    let mut writer = BufWriter::new(file);
    writer.write_all(bytes)?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    drop(writer);
    if let Err(error) = std::fs::rename(&temp_path, final_path) {
        let _ = std::fs::remove_file(&temp_path);
        if !final_path.exists() {
            return Err(error.into());
        }
    }
    Ok(())
}

fn sqlite_page_index_state_hash(state: &CommitFileState) -> Result<blake3::Hash, ErrCtx> {
    let encoded = serde_json::to_vec(state).map_err(|error| {
        ErrCtx::InvalidCommand(format!("failed to encode SQLite page-index state: {error}").into())
    })?;
    Ok(blake3::hash(&encoded))
}

fn page_hash_cache_size_error() -> ErrCtx {
    ErrCtx::InvalidCommand("SQLite page-index size exceeds supported limits".into())
}

fn write_page_hash_cache_bytes(
    writer: &mut BufWriter<File>,
    checksum: &mut blake3::Hasher,
    bytes: &[u8],
) -> Result<(), ErrCtx> {
    writer.write_all(bytes)?;
    checksum.update(bytes);
    Ok(())
}

fn prune_page_hash_cache(directory: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut indexes = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                name.starts_with("pages-v") && name.ends_with(".bin")
            })
        })
        .collect::<Vec<_>>();
    indexes.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .unwrap_or(UNIX_EPOCH)
    });
    let remove_count = indexes.len().saturating_sub(MAX_PAGE_HASH_CACHE_ENTRIES);
    for path in indexes.into_iter().take(remove_count) {
        if path != keep {
            if let Some(state_hash) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| {
                    name.strip_prefix("pages-v5-")
                        .or_else(|| name.strip_prefix("pages-v4-"))
                })
                .and_then(|name| name.strip_suffix(".bin"))
            {
                for cache_name in [
                    format!("worktree-probe-v2-{state_hash}.json"),
                    format!("worktree-probe-v3-{state_hash}.json"),
                    format!("worktree-probe-v4-{state_hash}.json"),
                    format!("worktree-probe-v5-{state_hash}.json"),
                    format!("page-ownership-v1-{state_hash}.json"),
                ] {
                    let _ = std::fs::remove_file(directory.join(cache_name));
                }
            }
            let _ = std::fs::remove_file(path);
        }
    }
}

fn page_hash_chunk_count(page_count: usize) -> usize {
    page_count.div_ceil(PAGE_HASH_CHUNK_PAGES)
}

/// Hash `SQLite` pages using stable database-content semantics.
///
/// `SQLite`'s online backup rewrites cache-invalidation counters, the schema cookie, and the
/// version number of the `SQLite` library that last wrote page 1. They are not database content, so
/// excluding them keeps page indexes portable between rollback-journal and online-backup snapshots
/// created on different platforms.
const SQLITE_FORMAT_VERSION_OFFSET: usize = 18;
const SQLITE_FORMAT_VERSION_BYTES: usize = 2;

fn sqlite_page_chunk_hash(first_page: u32, bytes: &[u8]) -> blake3::Hash {
    if first_page != 1 {
        return blake3::hash(bytes);
    }

    let format_version_end = SQLITE_FORMAT_VERSION_OFFSET + SQLITE_FORMAT_VERSION_BYTES;
    let change_counter_end = SQLITE_FILE_CHANGE_COUNTER_OFFSET + SQLITE_VOLATILE_HEADER_FIELD_BYTES;
    let schema_cookie_end = SQLITE_SCHEMA_COOKIE_OFFSET + SQLITE_VOLATILE_HEADER_FIELD_BYTES;
    let library_version_end = SQLITE_LIBRARY_VERSION_OFFSET + SQLITE_VOLATILE_HEADER_FIELD_BYTES;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&bytes[..SQLITE_FORMAT_VERSION_OFFSET]);
    hasher.update(&bytes[format_version_end..SQLITE_FILE_CHANGE_COUNTER_OFFSET]);
    hasher.update(&bytes[change_counter_end..SQLITE_SCHEMA_COOKIE_OFFSET]);
    hasher.update(&bytes[schema_cookie_end..SQLITE_VERSION_VALID_FOR_OFFSET]);
    hasher.update(&bytes[library_version_end..]);
    hasher.finalize()
}

fn sqlite_page_bytes_equal(page_number: u32, left: &[u8], right: &[u8]) -> bool {
    if page_number != 1 {
        return left == right;
    }

    let format_version_end = SQLITE_FORMAT_VERSION_OFFSET + SQLITE_FORMAT_VERSION_BYTES;
    let change_counter_end = SQLITE_FILE_CHANGE_COUNTER_OFFSET + SQLITE_VOLATILE_HEADER_FIELD_BYTES;
    let schema_cookie_end = SQLITE_SCHEMA_COOKIE_OFFSET + SQLITE_VOLATILE_HEADER_FIELD_BYTES;
    let library_version_end = SQLITE_LIBRARY_VERSION_OFFSET + SQLITE_VOLATILE_HEADER_FIELD_BYTES;
    left[..SQLITE_FORMAT_VERSION_OFFSET] == right[..SQLITE_FORMAT_VERSION_OFFSET]
        && left[format_version_end..SQLITE_FILE_CHANGE_COUNTER_OFFSET]
            == right[format_version_end..SQLITE_FILE_CHANGE_COUNTER_OFFSET]
        && left[change_counter_end..SQLITE_SCHEMA_COOKIE_OFFSET]
            == right[change_counter_end..SQLITE_SCHEMA_COOKIE_OFFSET]
        && left[schema_cookie_end..SQLITE_VERSION_VALID_FOR_OFFSET]
            == right[schema_cookie_end..SQLITE_VERSION_VALID_FOR_OFFSET]
        && left[library_version_end..] == right[library_version_end..]
}

/// A stable page reader for a physical `SQLite` worktree file.
///
/// This module is the data-plane boundary between repository operations and `SQLite`. Repository
/// commands must not read physical `SQLite` pages or manipulate Graft volumes directly.
const WAL_MAGIC_LE: u32 = 0x377f_0682;
const WAL_MAGIC_BE: u32 = 0x377f_0683;
const WAL_FORMAT_VERSION: u32 = 3_007_000;
const WAL_HEADER_BYTES: usize = 32;
const WAL_FRAME_HEADER_BYTES: usize = 24;

struct WalOverlay {
    wal_file: Option<Mutex<File>>,
    page_offsets: std::collections::HashMap<u32, u64>,
    effective_page_count: u32,
    main_db_pages: u32,
}

fn wal_checksum(big_endian: bool, data: &[u8], init: (u32, u32)) -> (u32, u32) {
    debug_assert_eq!(data.len() % 8, 0);
    let (mut s0, mut s1) = init;
    for chunk in data.chunks_exact(8) {
        let w0 = [chunk[0], chunk[1], chunk[2], chunk[3]];
        let w1 = [chunk[4], chunk[5], chunk[6], chunk[7]];
        let (x0, x1) = if big_endian {
            (u32::from_be_bytes(w0), u32::from_be_bytes(w1))
        } else {
            (u32::from_le_bytes(w0), u32::from_le_bytes(w1))
        };
        s0 = s0.wrapping_add(x0).wrapping_add(s1);
        s1 = s1.wrapping_add(x1).wrapping_add(s0);
    }
    (s0, s1)
}

fn parse_committed_wal_overlay(
    db_path: &Path,
    main_db_len: u64,
    expected_page_count: u32,
) -> Result<Option<WalOverlay>, ErrCtx> {
    let page_size = PAGESIZE.as_usize();
    if !main_db_len.is_multiple_of(page_size as u64) {
        return Ok(None);
    }
    let main_db_pages = match u32::try_from(main_db_len / page_size as u64) {
        Ok(pages) => pages,
        Err(_) => return Ok(None),
    };

    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let mut wal_file = match File::open(&wal_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if main_db_pages == expected_page_count {
                return Ok(Some(WalOverlay {
                    wal_file: None,
                    page_offsets: std::collections::HashMap::new(),
                    effective_page_count: expected_page_count,
                    main_db_pages,
                }));
            }
            return Ok(None);
        }
        Err(err) => return Err(err.into()),
    };

    let wal_len = wal_file.metadata()?.len();
    if wal_len < WAL_HEADER_BYTES as u64 {
        if main_db_pages == expected_page_count {
            return Ok(Some(WalOverlay {
                wal_file: None,
                page_offsets: std::collections::HashMap::new(),
                effective_page_count: expected_page_count,
                main_db_pages,
            }));
        }
        return Ok(None);
    }

    let mut hdr = [0_u8; WAL_HEADER_BYTES];
    wal_file.read_exact(&mut hdr)?;
    let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let big_endian = match magic {
        WAL_MAGIC_LE => false,
        WAL_MAGIC_BE => true,
        _ => return Ok(None),
    };
    let format_ver = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let wal_page_size = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if format_ver != WAL_FORMAT_VERSION || wal_page_size as usize != page_size {
        return Ok(None);
    }
    let salt1 = u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
    let salt2 = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
    let hdr_csum1 = u32::from_be_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]);
    let hdr_csum2 = u32::from_be_bytes([hdr[28], hdr[29], hdr[30], hdr[31]]);
    let mut running_csum = wal_checksum(big_endian, &hdr[0..24], (0, 0));
    if running_csum != (hdr_csum1, hdr_csum2) {
        return Ok(None);
    }

    let frame_stride = (WAL_FRAME_HEADER_BYTES + page_size) as u64;
    let max_frames = (wal_len - WAL_HEADER_BYTES as u64) / frame_stride;
    let mut frame_buf = vec![0_u8; WAL_FRAME_HEADER_BYTES + page_size];
    let mut page_offsets = std::collections::HashMap::new();
    let mut tx_frames: Vec<(u32, u64)> = Vec::new();
    let mut effective_page_count = main_db_pages;

    for frame_idx in 0..max_frames {
        graft::repo::cancellation_checkpoint()?;
        let frame_offset = WAL_HEADER_BYTES as u64 + frame_idx * frame_stride;
        wal_file.read_exact(&mut frame_buf)?;
        let fh = &frame_buf[0..WAL_FRAME_HEADER_BYTES];
        let page_no = u32::from_be_bytes([fh[0], fh[1], fh[2], fh[3]]);
        let db_size_after_commit = u32::from_be_bytes([fh[4], fh[5], fh[6], fh[7]]);
        let f_salt1 = u32::from_be_bytes([fh[8], fh[9], fh[10], fh[11]]);
        let f_salt2 = u32::from_be_bytes([fh[12], fh[13], fh[14], fh[15]]);
        let f_csum1 = u32::from_be_bytes([fh[16], fh[17], fh[18], fh[19]]);
        let f_csum2 = u32::from_be_bytes([fh[20], fh[21], fh[22], fh[23]]);
        if f_salt1 != salt1 || f_salt2 != salt2 || page_no == 0 {
            break;
        }
        let c1 = wal_checksum(big_endian, &fh[0..8], running_csum);
        let c2 = wal_checksum(big_endian, &frame_buf[WAL_FRAME_HEADER_BYTES..], c1);
        if c2 != (f_csum1, f_csum2) {
            break;
        }
        running_csum = c2;
        tx_frames.push((page_no, frame_offset + WAL_FRAME_HEADER_BYTES as u64));
        if db_size_after_commit != 0 {
            for (p, off) in tx_frames.drain(..) {
                page_offsets.insert(p, off);
            }
            page_offsets.retain(|&p, _| p <= db_size_after_commit);
            effective_page_count = db_size_after_commit;
        }
    }

    if effective_page_count != expected_page_count {
        return Ok(None);
    }
    // Verify every page beyond main_db_pages is covered by a committed WAL frame.
    if effective_page_count > main_db_pages {
        for p in (main_db_pages + 1)..=effective_page_count {
            if !page_offsets.contains_key(&p) {
                return Ok(None);
            }
        }
    }

    Ok(Some(WalOverlay {
        wal_file: if page_offsets.is_empty() {
            None
        } else {
            Some(Mutex::new(wal_file))
        },
        page_offsets,
        effective_page_count,
        main_db_pages,
    }))
}

pub(crate) struct PhysicalSqliteReader {
    input: Mutex<File>,
    wal_overlay: Option<Arc<WalOverlay>>,
    path: PathBuf,
    snapshot_path: PathBuf,
    snapshot: graft::snapshot::Snapshot,
    _snapshot_dir: Option<TempDir>,
}

struct LockedPhysicalSqliteReader {
    physical: PhysicalSqliteReader,
    _guard: Connection,
}

impl LockedPhysicalSqliteReader {
    /// Reads the live rollback-journal or WAL database under one `SQLite` shared read transaction.
    ///
    /// For `DELETE` mode, reads directly from the main database file. For `WAL` mode, parses
    /// committed WAL frames and overlays them onto the main database file without running an
    /// expensive full-database online backup copy. Falls back to `Ok(None)` (online backup) on
    /// any unexpected journal mode or WAL header/page-count mismatch.
    fn open(path: &Path) -> Result<Option<Self>, ErrCtx> {
        validate_sqlite_source(path)?;
        let source = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        source.busy_timeout(Duration::from_secs(5))?;
        let journal_mode: String =
            source.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if journal_mode.eq_ignore_ascii_case("delete") {
            source.execute_batch("BEGIN")?;
            source.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
            let physical = PhysicalSqliteReader::open_snapshot(path, path, None)?;
            return Ok(Some(Self { physical, _guard: source }));
        }
        if journal_mode.eq_ignore_ascii_case("wal") {
            source.execute_batch("BEGIN")?;
            source.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
            let expected_page_count: u32 =
                source.pragma_query_value(None, "page_count", |row| row.get(0))?;
            let metadata = std::fs::symlink_metadata(path)?;
            if !metadata.file_type().is_file() {
                return Ok(None);
            }
            let Some(overlay) =
                parse_committed_wal_overlay(path, metadata.len(), expected_page_count)?
            else {
                return Ok(None);
            };
            let physical = PhysicalSqliteReader::open_with_wal_overlay(path, overlay)?;
            return Ok(Some(Self { physical, _guard: source }));
        }
        Ok(None)
    }
}

/// Runs a bounded read against a consistent physical `SQLite` image.
///
/// Rollback-journal databases can be read directly under a shared transaction, which avoids
/// copying an entire large worktree merely to inspect one table. WAL databases retain the online
/// backup fallback because their committed image may span the database and WAL sidecar.
pub(super) fn with_consistent_physical_sqlite_reader<T>(
    path: &Path,
    read: impl FnOnce(&PhysicalSqliteReader) -> Result<T, ErrCtx>,
) -> Result<T, ErrCtx> {
    if let Some(locked) = LockedPhysicalSqliteReader::open(path)? {
        return read(&locked.physical);
    }
    let snapshot = PhysicalSqliteReader::open(path)?;
    read(&snapshot)
}

/// The stable `SQLite` image and page-set produced by one staging operation.
///
/// Keeping this alive until commit mirrors Git's index semantics: the staged snapshot, not the
/// possibly newer worktree, is the source of truth for the commit. The captured changed-page set
/// also avoids repeating the full physical/staged/previous comparison during summary generation.
pub(crate) struct PreparedSqliteStage {
    physical: Option<PhysicalSqliteReader>,
    prepared_table_candidates: Option<Option<BTreeSet<String>>>,
    previous: Option<CommitFileState>,
    staged: CommitFileState,
    changed_pages: BTreeSet<u32>,
    page_hash_cache_hit: bool,
}

impl PreparedSqliteStage {
    pub(crate) fn matches(&self, previous: &CommitFileState, staged: &CommitFileState) -> bool {
        self.previous.as_ref() == Some(previous) && &self.staged == staged
    }

    pub(crate) fn table_candidates(&self) -> Result<Option<BTreeSet<String>>, ErrCtx> {
        if let Some(candidates) = &self.prepared_table_candidates {
            return Ok(candidates.clone());
        }
        self.physical
            .as_ref()
            .expect("deferred table candidates retain their stable SQLite snapshot")
            .table_candidates_for_changed_pages(&self.changed_pages, None, None)
    }

    pub(crate) fn page_hash_cache_hit(&self) -> bool {
        self.page_hash_cache_hit
    }

    pub(crate) fn changed_page_count(&self) -> usize {
        self.changed_pages.len()
    }

    pub(crate) fn changed_pages(&self) -> &BTreeSet<u32> {
        &self.changed_pages
    }
}

impl PhysicalSqliteReader {
    pub(crate) fn open(path: &Path) -> Result<Self, ErrCtx> {
        validate_sqlite_source(path)?;

        let snapshot_dir = tempfile::Builder::new()
            .prefix("graft-sqlite-snapshot-")
            .tempdir()?;
        let snapshot_path = snapshot_dir.path().join("snapshot.sqlite");
        backup_sqlite_source(path, &snapshot_path)?;

        Self::open_snapshot(path, &snapshot_path, Some(snapshot_dir))
    }

    /// Opens a database whose writer has already been closed and whose bytes are therefore stable.
    ///
    /// Unlike `SQLite`'s online backup, this preserves page-1 change counters. That matters when an
    /// internally generated merge result is rebound to an already-open VFS connection.
    pub(crate) fn open_stable(path: &Path) -> Result<Self, ErrCtx> {
        validate_sqlite_source(path)?;
        Self::open_snapshot(path, path, None)
    }

    fn open_snapshot(
        path: &Path,
        snapshot_path: &Path,
        snapshot_dir: Option<TempDir>,
    ) -> Result<Self, ErrCtx> {
        let metadata = std::fs::symlink_metadata(snapshot_path)?;
        if !metadata.file_type().is_file() {
            return pragma_err!(format!(
                "path `{}` is not a regular SQLite database file",
                snapshot_path.display()
            ));
        }
        let mut input = File::open(snapshot_path)?;
        let mut header = [0_u8; 100];
        input.read_exact(&mut header)?;
        validate_sqlite_header(path, &header)?;

        let page_size = PAGESIZE.as_usize();
        if metadata.len() % page_size as u64 != 0 {
            return Err(ErrCtx::InvalidCommand(
                format!(
                    "SQLite database `{}` is not an even multiple of {page_size} bytes",
                    path.display()
                )
                .into(),
            ));
        }

        let page_count = metadata.len() / page_size as u64;
        let page_count = u32::try_from(page_count).map_err(|_| {
            ErrCtx::InvalidCommand(
                format!("SQLite database `{}` has too many pages", path.display()).into(),
            )
        })?;
        let mut snapshot = graft::snapshot::Snapshot::empty();
        snapshot.page_count = PageCount::new(page_count);
        Ok(Self {
            input: Mutex::new(input),
            wal_overlay: None,
            path: path.to_path_buf(),
            snapshot_path: snapshot_path.to_path_buf(),
            snapshot,
            _snapshot_dir: snapshot_dir,
        })
    }

    fn open_with_wal_overlay(path: &Path, overlay: WalOverlay) -> Result<Self, ErrCtx> {
        let mut input = File::open(path)?;
        let mut header = [0_u8; 100];
        if let Some(&wal_offset) = overlay.page_offsets.get(&1)
            && let Some(wal_file) = overlay.wal_file.as_ref()
        {
            let mut wf = wal_file.lock();
            wf.seek(SeekFrom::Start(wal_offset))?;
            wf.read_exact(&mut header)?;
        } else {
            input.read_exact(&mut header)?;
        }
        validate_sqlite_header(path, &header)?;

        let mut snapshot = graft::snapshot::Snapshot::empty();
        snapshot.page_count = PageCount::new(overlay.effective_page_count);
        Ok(Self {
            input: Mutex::new(input),
            wal_overlay: Some(Arc::new(overlay)),
            path: path.to_path_buf(),
            snapshot_path: path.to_path_buf(),
            snapshot,
            _snapshot_dir: None,
        })
    }

    pub(super) fn worktree_state(&self) -> RepoWorktreeFileState {
        RepoWorktreeFileState { page_count: self.page_count() }
    }

    pub(crate) fn matches_reader(&self, other: &dyn VolumeRead) -> Result<bool, ErrCtx> {
        if self.page_count() != other.page_count() {
            return Ok(false);
        }
        for page_number in 1..=self.page_count().to_u32() {
            graft::repo::cancellation_checkpoint()?;
            let pageidx = PageIdx::try_from(page_number).map_err(|error| {
                ErrCtx::InvalidCommand(
                    format!("invalid SQLite page index {page_number}: {error}").into(),
                )
            })?;
            if !sqlite_page_bytes_equal(
                page_number,
                self.read_page(pageidx)?.as_ref(),
                other.read_page(pageidx)?.as_ref(),
            ) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn visit_page_chunks(
        &self,
        mut visitor: impl FnMut(u32, &[u8]) -> Result<(), ErrCtx>,
    ) -> Result<(), ErrCtx> {
        let page_size = PAGESIZE.as_usize();
        let page_count = self.page_count().to_u32();
        let main_db_pages = self
            .wal_overlay
            .as_ref()
            .map_or(page_count, |w| w.main_db_pages.min(page_count));
        let mut input = self.input.lock();
        input.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::with_capacity(PAGE_SCAN_BUFFER_BYTES, &mut *input);
        let mut chunk = vec![0_u8; PAGE_HASH_CHUNK_BYTES];
        let mut first_page = 1_u32;
        while first_page <= page_count {
            graft::repo::cancellation_checkpoint()?;
            let pages_remaining = (page_count - first_page + 1) as usize;
            let chunk_pages = pages_remaining.min(PAGE_HASH_CHUNK_PAGES);
            let chunk_bytes = chunk_pages * page_size;
            let main_pages_in_chunk = if first_page <= main_db_pages {
                ((main_db_pages - first_page + 1) as usize).min(chunk_pages)
            } else {
                0
            };
            let main_bytes = main_pages_in_chunk * page_size;
            if main_bytes > 0 {
                reader.read_exact(&mut chunk[..main_bytes])?;
            }
            if main_bytes < chunk_bytes {
                chunk[main_bytes..chunk_bytes].fill(0);
            }
            if let Some(overlay) = self.wal_overlay.as_ref()
                && let Some(wal_file) = overlay.wal_file.as_ref()
            {
                let mut wf = wal_file.lock();
                for offset_idx in 0..chunk_pages {
                    let page_no = first_page + offset_idx as u32;
                    if let Some(&wal_offset) = overlay.page_offsets.get(&page_no) {
                        let start = offset_idx * page_size;
                        wf.seek(SeekFrom::Start(wal_offset))?;
                        wf.read_exact(&mut chunk[start..start + page_size])?;
                    }
                }
            }
            visitor(first_page, &chunk[..chunk_bytes])?;
            first_page += chunk_pages as u32;
        }
        Ok(())
    }

    /// Finds changed table candidates using the committed page index when it is available.
    ///
    /// This mirrors Git's index/stat fast path: hash the worktree sequentially in coarse chunks,
    /// then compare individual pages only inside chunks whose content hash changed. Falling back
    /// to the authoritative page-by-page comparison preserves correctness when the index is
    /// missing or unreadable.
    pub(super) fn cached_changed_table_candidates(
        &self,
        runtime: &Runtime,
        repo: &Repository,
        key: &str,
        expected_state: &CommitFileState,
        expected: &dyn VolumeRead,
    ) -> Result<Option<BTreeSet<String>>, ErrCtx> {
        let probe = self.cached_diff_probe(runtime, repo, key, expected_state, expected)?;
        Ok(probe.table_candidates)
    }

    fn read_page_chunk(
        &self,
        first_page: u32,
        chunk_pages: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), ErrCtx> {
        let page_size = PAGESIZE.as_usize();
        let total_bytes = chunk_pages * page_size;
        out.clear();
        out.resize(total_bytes, 0);
        let page_count = self.page_count().to_u32();
        let main_db_pages = self
            .wal_overlay
            .as_ref()
            .map_or(page_count, |w| w.main_db_pages.min(page_count));
        let main_pages_in_chunk = if first_page <= main_db_pages {
            ((main_db_pages - first_page + 1) as usize).min(chunk_pages)
        } else {
            0
        };
        let main_bytes = main_pages_in_chunk * page_size;
        if main_bytes > 0 {
            let mut input = self.input.lock();
            input.seek(SeekFrom::Start(
                u64::from(first_page - 1) * page_size as u64,
            ))?;
            input.read_exact(&mut out[..main_bytes])?;
        }
        if let Some(overlay) = self.wal_overlay.as_ref()
            && let Some(wal_file) = overlay.wal_file.as_ref()
        {
            let mut wf = wal_file.lock();
            for offset_idx in 0..chunk_pages {
                let page_no = first_page + offset_idx as u32;
                if let Some(&wal_offset) = overlay.page_offsets.get(&page_no) {
                    let start = offset_idx * page_size;
                    wf.seek(SeekFrom::Start(wal_offset))?;
                    wf.read_exact(&mut out[start..start + page_size])?;
                }
            }
        }
        Ok(())
    }

    fn collect_changed_pages_against_state(
        &self,
        expected_state: &CommitFileState,
        expected: &dyn VolumeRead,
        cached_hashes: Option<&[[u8; PAGE_HASH_BYTES]]>,
    ) -> Result<BTreeSet<u32>, ErrCtx> {
        let mut changed_pages = BTreeSet::new();
        if let Some(overlay) = self.wal_overlay.as_ref()
            && let Some(candidates) =
                wal_candidate_pages_if_main_unchanged(&self.path, expected_state, overlay)
        {
            for page_number in candidates {
                graft::repo::cancellation_checkpoint()?;
                if page_number > self.page_count().to_u32() {
                    if page_number <= expected.page_count().to_u32() {
                        changed_pages.insert(page_number);
                    }
                    continue;
                }
                let pageidx = PageIdx::try_from(page_number).map_err(|error| {
                    ErrCtx::InvalidCommand(
                        format!("invalid SQLite page index {page_number}: {error}").into(),
                    )
                })?;
                let current_page = self.read_page(pageidx)?;
                let unchanged = expected.page_count().contains(pageidx)
                    && sqlite_page_bytes_equal(
                        page_number,
                        expected.read_page(pageidx)?.as_ref(),
                        current_page.as_ref(),
                    );
                if !unchanged {
                    changed_pages.insert(page_number);
                }
            }
            return Ok(changed_pages);
        }
        let expected_pages = expected.page_count().to_u32();
        let current_pages = self.page_count().to_u32();
        #[cfg(unix)]
        if self.wal_overlay.is_none()
            && let Some(hashes) = cached_hashes
            && current_pages >= 512
        {
            use std::os::unix::fs::FileExt;
            let num_chunks = page_hash_chunk_count(current_pages as usize);
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 8)
                .min(num_chunks);
            if workers >= 2 {
                let file = File::open(&self.snapshot_path)?;
                let file_ref = &file;
                let chunks_per_worker = num_chunks.div_ceil(workers);
                type ChunkDiffBatch = Result<Vec<(u32, Vec<u8>)>, ErrCtx>;
                let cancel_ctx = graft::repo::CancellationContext::current();
                let mismatched: Vec<ChunkDiffBatch> = std::thread::scope(|scope| {
                    (0..num_chunks)
                        .step_by(chunks_per_worker)
                        .map(|start_chunk| {
                            let end_chunk = (start_chunk + chunks_per_worker).min(num_chunks);
                            let cancel_ctx = cancel_ctx.clone();
                            scope.spawn(move || {
                                cancel_ctx.run(|| {
                                    let mut buf = vec![0_u8; PAGE_HASH_CHUNK_BYTES];
                                    let mut diffs = Vec::new();
                                    let page_size = PAGESIZE.as_usize();
                                    for chunk_idx in start_chunk..end_chunk {
                                        graft::repo::cancellation_checkpoint()?;
                                        let first_page =
                                            (chunk_idx * PAGE_HASH_CHUNK_PAGES) as u32 + 1;
                                        let chunk_pages = ((current_pages - first_page + 1)
                                            as usize)
                                            .min(PAGE_HASH_CHUNK_PAGES);
                                        let byte_len = chunk_pages * page_size;
                                        file_ref.read_exact_at(
                                            &mut buf[..byte_len],
                                            u64::from(first_page - 1) * page_size as u64,
                                        )?;
                                        let last_page = first_page + chunk_pages as u32 - 1;
                                        let matches = last_page <= expected_pages
                                            && hashes.get(chunk_idx).is_some_and(|exp| {
                                                exp == sqlite_page_chunk_hash(
                                                    first_page,
                                                    &buf[..byte_len],
                                                )
                                                .as_bytes()
                                            });
                                        if !matches {
                                            diffs.push((first_page, buf[..byte_len].to_vec()));
                                        }
                                    }
                                    Ok(diffs)
                                })
                            })
                        })
                        .collect::<Vec<_>>()
                        .into_iter()
                        .map(|h| h.join().expect("sqlite chunk hash worker panicked"))
                        .collect()
                });
                for part in mismatched {
                    for (first_page, chunk_bytes) in part? {
                        for (page_offset, page_bytes) in
                            chunk_bytes.chunks_exact(PAGESIZE.as_usize()).enumerate()
                        {
                            let page_number = first_page + page_offset as u32;
                            let pageidx = PageIdx::try_from(page_number).map_err(|error| {
                                ErrCtx::InvalidCommand(
                                    format!("invalid SQLite page index {page_number}: {error}")
                                        .into(),
                                )
                            })?;
                            let unchanged = expected.page_count().contains(pageidx)
                                && sqlite_page_bytes_equal(
                                    page_number,
                                    expected.read_page(pageidx)?.as_ref(),
                                    page_bytes,
                                );
                            if !unchanged {
                                changed_pages.insert(page_number);
                            }
                        }
                    }
                }
                for page_number in (current_pages + 1)..=expected_pages {
                    changed_pages.insert(page_number);
                }
                return Ok(changed_pages);
            }
        }
        self.visit_page_chunks(|first_page, chunk_bytes| {
            let chunk_index = (first_page - 1) as usize / PAGE_HASH_CHUNK_PAGES;
            if let Some(hashes) = cached_hashes {
                let chunk_page_count = chunk_bytes.len() / PAGESIZE.as_usize();
                let last_page = first_page + chunk_page_count as u32 - 1;
                if last_page <= expected_pages
                    && hashes.get(chunk_index).is_some_and(|expected_hash| {
                        expected_hash == sqlite_page_chunk_hash(first_page, chunk_bytes).as_bytes()
                    })
                {
                    return Ok(());
                }
            }
            for (page_offset, page_bytes) in
                chunk_bytes.chunks_exact(PAGESIZE.as_usize()).enumerate()
            {
                let page_number = first_page + page_offset as u32;
                let pageidx = PageIdx::try_from(page_number).map_err(|error| {
                    ErrCtx::InvalidCommand(
                        format!("invalid SQLite page index {page_number}: {error}").into(),
                    )
                })?;
                let unchanged = expected.page_count().contains(pageidx)
                    && sqlite_page_bytes_equal(
                        page_number,
                        expected.read_page(pageidx)?.as_ref(),
                        page_bytes,
                    );
                if !unchanged {
                    changed_pages.insert(page_number);
                }
            }
            Ok(())
        })?;
        for page_number in (self.page_count().to_u32() + 1)..=expected_pages {
            changed_pages.insert(page_number);
        }
        Ok(changed_pages)
    }

    /// Returns a conservative set of changed page numbers between `expected` and this physical
    /// reader when either a WAL overlay (with unchanged main DB), an in-memory verified probe, or
    /// a verified page-hash index is available. Returns `None` when no fast page index is available.
    pub(super) fn changed_page_candidates_for_state(
        &self,
        repo: &Repository,
        key: &str,
        expected_state: &CommitFileState,
        expected: &dyn VolumeRead,
    ) -> Result<Option<BTreeSet<u32>>, ErrCtx> {
        if let Some(overlay) = self.wal_overlay.as_ref()
            && let Some(candidates) =
                wal_candidate_pages_if_main_unchanged(&self.path, expected_state, overlay)
        {
            return Ok(Some(candidates));
        }
        if self.snapshot_path != self.path {
            return Ok(None);
        }
        let cache = SqlitePageHashCache::new(repo, key);
        if let Ok(identity) = worktree_diff_probe_identity(&self.path, &cache, expected_state)
            && let Some(probe) = load_worktree_diff_probe(&identity)
            && let Some(pages) = probe.changed_pages
        {
            return Ok(Some(pages));
        }
        let Some(expected_hashes) = cache.load(expected_state)? else {
            return Ok(None);
        };
        let changed = self.collect_changed_pages_against_state(
            expected_state,
            expected,
            Some(&expected_hashes),
        )?;
        Ok(Some(changed))
    }

    /// Reuses the physical worktree as a fast staged-snapshot reader only when every byte still
    /// matches the staged state. While validating that invariant, collect pages changed from the
    /// previous commit so checkpoint summaries can avoid scanning unrelated large tables.
    pub(super) fn staged_table_candidates(
        &self,
        staged: &dyn VolumeRead,
        previous: &dyn VolumeRead,
    ) -> Result<Option<BTreeSet<String>>, ErrCtx> {
        if self.page_count() != staged.page_count() {
            return Ok(None);
        }

        let max_page_count = self
            .page_count()
            .to_u32()
            .max(previous.page_count().to_u32());
        let mut changed_pages = BTreeSet::new();
        for page_number in 1..=max_page_count {
            if page_number.is_multiple_of(1_024) {
                graft::repo::cancellation_checkpoint()?;
            }
            let pageidx = PageIdx::try_from(page_number).map_err(|error| {
                ErrCtx::InvalidCommand(
                    format!("invalid SQLite page index {page_number}: {error}").into(),
                )
            })?;
            let physical_page = self.read_page(pageidx)?;
            if page_number <= self.page_count().to_u32()
                && !sqlite_page_bytes_equal(
                    page_number,
                    physical_page.as_ref(),
                    staged.read_page(pageidx)?.as_ref(),
                )
            {
                return Ok(None);
            }
            if !sqlite_page_bytes_equal(
                page_number,
                physical_page.as_ref(),
                previous.read_page(pageidx)?.as_ref(),
            ) {
                changed_pages.insert(page_number);
            }
        }
        self.table_candidates_for_changed_pages(&changed_pages, Some(previous), None)
    }

    fn table_candidates_for_changed_pages(
        &self,
        changed_pages: &BTreeSet<u32>,
        expected: Option<&dyn VolumeRead>,
        expected_ownership: Option<&SqlitePageOwnershipIndex>,
    ) -> Result<Option<BTreeSet<String>>, ErrCtx> {
        if changed_pages.is_empty() {
            return Ok(Some(BTreeSet::new()));
        }
        let expected_tables = expected_ownership.map(|index| {
            changed_pages
                .iter()
                .filter_map(|page| index.table_for_page(*page).map(str::to_owned))
                .collect::<BTreeSet<_>>()
        });
        let Some(current_owners) =
            self.dbstat_page_owners(Some(changed_pages), expected_tables.as_ref())?
        else {
            return Ok(None);
        };
        let current_freelist = sqlite_freelist_pages(self)?;
        let expected_freelist = expected.map(sqlite_freelist_pages).transpose()?.flatten();
        let mut tables = BTreeSet::new();
        for page_number in changed_pages {
            let current_owner = current_owners.get(page_number);
            let expected_owner =
                expected_ownership.and_then(|index| index.table_for_page(*page_number));
            if let Some(table) = current_owner {
                tables.insert(table.clone());
            }
            if let Some(table) = expected_owner {
                tables.insert(table.to_string());
            }
            if *page_number == 1 {
                continue;
            }
            let absent_now = *page_number > self.page_count().to_u32();
            let absent_before =
                expected.is_some_and(|reader| *page_number > reader.page_count().to_u32());
            let free_now = absent_now
                || current_freelist
                    .as_ref()
                    .is_some_and(|pages| pages.contains(page_number));
            let free_before = absent_before
                || expected_freelist
                    .as_ref()
                    .is_some_and(|pages| pages.contains(page_number));
            if expected_ownership.is_some() {
                let schema_changed = changed_pages.contains(&1);
                let schema_owned_allocation = schema_changed && free_before;
                if (current_owner.is_none() && !free_now && !schema_owned_allocation)
                    || (expected_owner.is_none() && !free_before)
                {
                    return Ok(None);
                }
                continue;
            }
            let free_on_both_sides = current_freelist
                .as_ref()
                .is_some_and(|pages| pages.contains(page_number))
                && (absent_before
                    || expected_freelist
                        .as_ref()
                        .is_some_and(|pages| pages.contains(page_number)));
            if current_owner.is_none() && !free_on_both_sides {
                return Ok(None);
            }
        }
        Ok(Some(tables))
    }

    /// Pure-Rust interior-page-only B-tree page ownership derivation.
    ///
    /// Returns `Ok(Some(owners))` only when `auto_vacuum == 0`, page size is 4096, and the union
    /// of page 1, `sqlite_master`, all `sqlite_master` B-trees, and freelist pages accounts for
    /// 100% of `1..=page_count` (proving zero overflow pages exist). Otherwise returns `Ok(None)`
    /// so the caller falls back to `SQLite`'s `dbstat` virtual table.
    fn fast_btree_page_owners(
        &self,
        filter: Option<&BTreeSet<u32>>,
        tables: Option<&BTreeSet<String>>,
    ) -> Result<Option<BTreeMap<u32, String>>, ErrCtx> {
        let page_count = self.page_count().to_u32();
        if page_count == 0 || page_count >= 262_145 {
            return Ok(None);
        }
        let page1 = self.read_page(PageIdx::FIRST)?;
        let header = page1.as_ref();
        if header.len() < 100 || &header[..16] != SQLITE_DATABASE_MAGIC {
            return Ok(None);
        }
        let page_size = u16::from_be_bytes([header[16], header[17]]);
        let auto_vacuum = u32::from_be_bytes([header[52], header[53], header[54], header[55]]);
        if page_size != PAGESIZE.as_u32() as u16 || auto_vacuum != 0 {
            return Ok(None);
        }
        let Some(freelist) = sqlite_freelist_pages(self)? else {
            return Ok(None);
        };
        let Ok(scanner) = crate::sqlite_parse::TableScanner::new(self) else {
            return Ok(None);
        };
        let Ok(master) = scanner.read_master_table() else {
            return Ok(None);
        };
        let Ok(master_pages) = scanner.btree_all_pages(1) else {
            return Ok(None);
        };
        let mut covered = BTreeSet::new();
        covered.insert(1);
        covered.extend(master_pages);
        covered.extend(freelist);

        let mut owners = BTreeMap::new();
        for entry in &master {
            if entry.root_page == 0 {
                continue;
            }
            let Ok(pages) = scanner.btree_all_pages(entry.root_page) else {
                return Ok(None);
            };
            let include_table = !entry.table_name.starts_with("sqlite_")
                && tables.is_none_or(|allowed| allowed.contains(&entry.table_name));
            for page_no in pages {
                if page_no == 0 || page_no > page_count {
                    return Ok(None);
                }
                covered.insert(page_no);
                if include_table && filter.is_none_or(|wanted| wanted.contains(&page_no)) {
                    owners.insert(page_no, entry.table_name.clone());
                }
            }
        }
        if covered.len() != page_count as usize {
            return Ok(None);
        }
        Ok(Some(owners))
    }

    fn dbstat_page_owners(
        &self,
        filter: Option<&BTreeSet<u32>>,
        tables: Option<&BTreeSet<String>>,
    ) -> Result<Option<BTreeMap<u32, String>>, ErrCtx> {
        if let Some(owners) = self.fast_btree_page_owners(filter, tables)? {
            return Ok(Some(owners));
        }
        let connection = Connection::open_with_flags(
            &self.snapshot_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        if let Some(tables) = tables {
            return dbstat_page_owners_for_tables(&connection, filter, tables);
        }
        let mut statement = match connection.prepare(
            "SELECT d.pageno, COALESCE(m.tbl_name, d.name) \
             FROM dbstat AS d \
             LEFT JOIN sqlite_schema AS m ON m.name = d.name",
        ) {
            Ok(statement) => statement,
            Err(_) => return Ok(None),
        };
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut owners = BTreeMap::new();
        for row in rows {
            let (page_number, table_name) = row?;
            if filter.is_some_and(|pages| !pages.contains(&page_number))
                || table_name.starts_with("sqlite_")
            {
                continue;
            }
            owners.insert(page_number, table_name);
        }
        Ok(Some(owners))
    }

    fn page_ownership_index(&self) -> Result<Option<SqlitePageOwnershipIndex>, ErrCtx> {
        let Some(owners) = self.dbstat_page_owners(None, None)? else {
            return Ok(None);
        };
        Ok(Some(SqlitePageOwnershipIndex {
            page_count: self.page_count().to_u32(),
            ranges: compress_page_ownership_ranges(owners),
        }))
    }

    pub(super) fn matches_state(
        &self,
        runtime: &Runtime,
        expected: &CommitFileState,
    ) -> Result<bool, ErrCtx> {
        if self.page_count() != expected.snapshot.page_count {
            return Ok(false);
        }

        let stored = runtime.snapshot_reader(expected.snapshot.to_snapshot());
        for page_number in 1..=self.page_count().to_u32() {
            graft::repo::cancellation_checkpoint()?;
            let pageidx = PageIdx::try_from(page_number).map_err(|err| {
                ErrCtx::InvalidCommand(
                    format!("invalid SQLite page index {page_number}: {err}").into(),
                )
            })?;
            if !sqlite_page_bytes_equal(
                page_number,
                self.read_page(pageidx)?.as_ref(),
                stored.read_page(pageidx)?.as_ref(),
            ) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Verifies the worktree against an exact committed state using its persisted page index.
    ///
    /// A cache hit turns the comparison into one sequential physical read and avoids both a
    /// worktree clone and random reads from the immutable Graft snapshot. The page hashes are
    /// content-addressed by `expected`; any cache miss or validation failure uses the authoritative
    /// page comparison.
    pub(super) fn matches_cached_state(
        &self,
        runtime: &Runtime,
        repo: &Repository,
        key: &str,
        expected: &CommitFileState,
    ) -> Result<bool, ErrCtx> {
        let expected_reader = runtime.snapshot_reader(expected.snapshot.to_snapshot());
        self.cached_diff_probe(runtime, repo, key, expected, &expected_reader)
            .map(|probe| probe.matches)
    }

    /// Compares against an exact persisted page index without falling back to random snapshot
    /// reads. `None` means the disposable index is unavailable and the caller should use its
    /// authoritative non-cache path.
    fn matches_indexed_state(
        &self,
        repo: &Repository,
        key: &str,
        expected: &CommitFileState,
    ) -> Result<Option<bool>, ErrCtx> {
        if self.page_count() != expected.snapshot.page_count {
            return Ok(Some(false));
        }
        let cache = SqlitePageHashCache::new(repo, key);
        let Some(expected_hashes) = cache.load(expected)? else {
            return Ok(None);
        };
        let mut matches = true;
        self.visit_page_chunks(|first_page, chunk_bytes| {
            let chunk_index = (first_page - 1) as usize / PAGE_HASH_CHUNK_PAGES;
            matches &= expected_hashes
                .get(chunk_index)
                .is_some_and(|expected_hash| {
                    expected_hash == sqlite_page_chunk_hash(first_page, chunk_bytes).as_bytes()
                });
            Ok(())
        })?;
        Ok(Some(matches))
    }

    fn cached_diff_probe(
        &self,
        runtime: &Runtime,
        repo: &Repository,
        key: &str,
        expected_state: &CommitFileState,
        expected: &dyn VolumeRead,
    ) -> Result<WorktreeDiffProbe, ErrCtx> {
        if self.snapshot_path != self.path {
            return Ok(WorktreeDiffProbe {
                matches: self.matches_state(runtime, expected_state)?,
                table_candidates: None,
                changed_pages: None,
            });
        }
        let cache = SqlitePageHashCache::new(repo, key);
        let identity = worktree_diff_probe_identity(&self.path, &cache, expected_state)?;
        if let Some(probe) = load_worktree_diff_probe(&identity) {
            return Ok(probe);
        }
        match cache.load_probe(expected_state, &identity.fingerprint) {
            Ok(Some(probe)) => {
                store_worktree_diff_probe(identity, probe.clone());
                return Ok(probe);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(
                    ?error,
                    "ignoring unreadable persisted SQLite worktree probe"
                );
            }
        }
        let cached_hashes = match cache.load(expected_state) {
            Ok(hashes) => hashes,
            Err(error) => {
                tracing::debug!(?error, "ignoring unreadable SQLite page-index cache");
                None
            }
        };

        let changed_pages = self.collect_changed_pages_against_state(
            expected_state,
            expected,
            cached_hashes.as_deref(),
        )?;
        let expected_ownership = match cache.load_ownership(expected_state) {
            Ok(index) => index,
            Err(error) => {
                tracing::debug!(?error, "ignoring unreadable SQLite page-ownership cache");
                None
            }
        };
        let table_candidates = self.table_candidates_for_changed_pages(
            &changed_pages,
            Some(expected),
            expected_ownership.as_ref(),
        )?;
        tracing::debug!(
            changed_pages = changed_pages.len(),
            page_ownership_cache_hit = expected_ownership.is_some(),
            candidate_resolution = if table_candidates.is_some() {
                "exact"
            } else {
                "fallback"
            },
            candidate_tables = ?table_candidates,
            "classified SQLite worktree page changes"
        );
        let probe = WorktreeDiffProbe {
            matches: changed_pages.is_empty(),
            table_candidates,
            changed_pages: Some(changed_pages),
        };
        if worktree_file_fingerprint_for_path(&self.path).ok().as_ref()
            == Some(&identity.fingerprint)
        {
            if probe.matches {
                let wal_pages = self
                    .wal_overlay
                    .as_ref()
                    .map(|w| w.page_offsets.keys().copied().collect())
                    .unwrap_or_default();
                record_clean_main_db_fingerprint(&self.path, expected_state, wal_pages);
            }
            if let Err(error) = cache.store_probe(expected_state, &identity.fingerprint, &probe) {
                tracing::debug!(?error, "failed to persist SQLite worktree probe");
            }
            store_worktree_diff_probe(identity, probe.clone());
        }
        Ok(probe)
    }
}

fn dbstat_page_owners_for_tables(
    connection: &Connection,
    filter: Option<&BTreeSet<u32>>,
    tables: &BTreeSet<String>,
) -> Result<Option<BTreeMap<u32, String>>, ErrCtx> {
    if tables.is_empty() {
        return Ok(Some(BTreeMap::new()));
    }
    let mut schema = connection.prepare(
        "SELECT name, tbl_name FROM sqlite_schema WHERE name IS NOT NULL AND tbl_name IS NOT NULL",
    )?;
    let schema_rows = schema.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut objects = Vec::new();
    for row in schema_rows {
        let (object_name, table_name) = row?;
        if tables.contains(&table_name) {
            objects.push((object_name, table_name));
        }
    }
    let mut dbstat = match connection.prepare("SELECT pageno FROM dbstat WHERE name = ?1") {
        Ok(statement) => statement,
        Err(_) => return Ok(None),
    };
    let mut owners = BTreeMap::new();
    for (object_name, table_name) in objects {
        let pages = dbstat.query_map([object_name], |row| row.get::<_, u32>(0))?;
        for page in pages {
            let page_number = page?;
            if filter.is_none_or(|changed| changed.contains(&page_number)) {
                owners.insert(page_number, table_name.clone());
            }
        }
    }
    Ok(Some(owners))
}

fn compress_page_ownership_ranges(owners: BTreeMap<u32, String>) -> Vec<SqlitePageOwnershipRange> {
    let mut ranges: Vec<SqlitePageOwnershipRange> = Vec::new();
    for (page_number, table) in owners {
        if let Some(last) = ranges.last_mut()
            && last.last_page.checked_add(1) == Some(page_number)
            && last.table == table
        {
            last.last_page = page_number;
            continue;
        }
        ranges.push(SqlitePageOwnershipRange {
            first_page: page_number,
            last_page: page_number,
            table,
        });
    }
    ranges
}

fn sqlite_freelist_pages(reader: &dyn VolumeRead) -> Result<Option<BTreeSet<u32>>, ErrCtx> {
    if reader.page_count().to_u32() == 0 {
        return Ok(Some(BTreeSet::new()));
    }
    let header = reader.read_page(PageIdx::try_from(1_u32).map_err(|error| {
        ErrCtx::InvalidCommand(format!("invalid SQLite header page: {error}").into())
    })?)?;
    let raw_page_size = u16::from_be_bytes([header.as_ref()[16], header.as_ref()[17]]);
    let page_size = if raw_page_size == 1 {
        65_536
    } else {
        raw_page_size as u32
    };
    if page_size != PAGESIZE.as_u32() {
        return Ok(None);
    }
    let mut trunk_page = sqlite_u32(header.as_ref(), 32);
    let declared_count = sqlite_u32(header.as_ref(), 36) as usize;
    if (trunk_page == 0) != (declared_count == 0) {
        return Ok(None);
    }
    let mut pages = BTreeSet::new();
    while trunk_page != 0 {
        if trunk_page > reader.page_count().to_u32() || !pages.insert(trunk_page) {
            return Ok(None);
        }
        let page = reader.read_page(PageIdx::try_from(trunk_page).map_err(|error| {
            ErrCtx::InvalidCommand(
                format!("invalid SQLite freelist page {trunk_page}: {error}").into(),
            )
        })?)?;
        let leaf_count = sqlite_u32(page.as_ref(), 4) as usize;
        if leaf_count > (PAGESIZE.as_usize() - 8) / 4 {
            return Ok(None);
        }
        for leaf_index in 0..leaf_count {
            let leaf_page = sqlite_u32(page.as_ref(), 8 + leaf_index * 4);
            if leaf_page == 0
                || leaf_page > reader.page_count().to_u32()
                || !pages.insert(leaf_page)
            {
                return Ok(None);
            }
        }
        trunk_page = sqlite_u32(page.as_ref(), 0);
    }
    Ok((pages.len() == declared_count).then_some(pages))
}

fn sqlite_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("validated SQLite page offset"),
    )
}

fn validate_sqlite_source(path: &Path) -> Result<(), ErrCtx> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(ErrCtx::InvalidCommand(
            format!(
                "path `{}` is not a regular SQLite database file",
                path.display()
            )
            .into(),
        ));
    }

    if metadata.len() < 100 {
        return Err(ErrCtx::InvalidCommand(
            format!("path `{}` is not a SQLite database", path.display()).into(),
        ));
    }

    let mut input = File::open(path)?;
    let mut header = [0_u8; 100];
    input.read_exact(&mut header)?;
    validate_sqlite_header(path, &header)
}

fn validate_sqlite_header(path: &Path, header: &[u8; 100]) -> Result<(), ErrCtx> {
    if &header[..SQLITE_DATABASE_MAGIC.len()] != SQLITE_DATABASE_MAGIC {
        return Err(ErrCtx::InvalidCommand(
            format!("path `{}` is not a SQLite database", path.display()).into(),
        ));
    }

    let sqlite_page_size = sqlite_page_size_from_header(header);
    if !(512..=65_536).contains(&sqlite_page_size) || !sqlite_page_size.is_power_of_two() {
        return Err(ErrCtx::InvalidCommand(
            format!(
                "SQLite database `{}` declares invalid page size {sqlite_page_size}",
                path.display()
            )
            .into(),
        ));
    }
    Ok(())
}

fn backup_sqlite_source(path: &Path, snapshot_path: &Path) -> Result<(), ErrCtx> {
    const BACKUP_TIMEOUT: Duration = Duration::from_secs(30);

    #[cfg(target_os = "macos")]
    if clone_rollback_journal_snapshot(path, snapshot_path, BACKUP_TIMEOUT)? {
        return Ok(());
    }

    backup_sqlite_source_online(path, snapshot_path, BACKUP_TIMEOUT)
}

fn backup_sqlite_source_online(
    path: &Path,
    snapshot_path: &Path,
    backup_timeout: Duration,
) -> Result<(), ErrCtx> {
    const BACKUP_RETRY_DELAY: Duration = Duration::from_millis(10);
    const PAGES_PER_STEP: i32 = 256;

    let source = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    source.busy_timeout(backup_timeout)?;
    let mut destination = Connection::open_with_flags(
        snapshot_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let backup = Backup::new(&source, &mut destination)?;
    let deadline = Instant::now() + backup_timeout;
    loop {
        match backup.step(PAGES_PER_STEP)? {
            rusqlite::backup::StepResult::Done => break,
            // Keep copying immediately while progress is being made. Sleeping after every batch
            // turns a large, uncontended database into an artificial multi-second import.
            rusqlite::backup::StepResult::More => continue,
            rusqlite::backup::StepResult::Busy | rusqlite::backup::StepResult::Locked => {
                if Instant::now() >= deadline {
                    return Err(ErrCtx::InvalidCommand(
                        format!(
                            "timed out waiting for a consistent SQLite snapshot of `{}`",
                            path.display()
                        )
                        .into(),
                    ));
                }
                std::thread::sleep(BACKUP_RETRY_DELAY);
            }
            _ => unreachable!("unknown SQLite backup step result"),
        }
    }
    drop(backup);

    // A backup of a WAL database retains WAL mode in page 1 even though the destination has no
    // WAL or shared-memory sidecars. Normalize the private snapshot so checkout produces a
    // standalone database that can also be opened read-only.
    let journal_mode: String =
        destination.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("delete") {
        destination.query_row("PRAGMA journal_mode=DELETE", [], |_| Ok(()))?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn clone_rollback_journal_snapshot(
    path: &Path,
    snapshot_path: &Path,
    timeout: Duration,
) -> Result<bool, ErrCtx> {
    let source = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    source.busy_timeout(timeout)?;
    let journal_mode: String = source.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("delete") {
        return Ok(false);
    }

    // A read transaction holds SQLite's shared lock while APFS creates the clone. Writers may
    // continue preparing a transaction, but cannot publish an in-place rollback-journal commit
    // until the clone has captured one coherent database image.
    source.execute_batch("BEGIN")?;
    source.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
    let clone_result = clone_file(path, snapshot_path);
    source.execute_batch("ROLLBACK")?;
    match clone_result {
        Ok(()) => Ok(true),
        Err(_) => {
            let _ = std::fs::remove_file(snapshot_path);
            Ok(false)
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) fn clone_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    unsafe extern "C" {
        fn clonefile(source: *const c_char, destination: *const c_char, flags: c_int) -> c_int;
    }

    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: both pointers come from live NUL-terminated `CString`s and flags=0 is the documented
    // clonefile mode. The destination does not exist inside our private temporary directory.
    let result = unsafe { clonefile(source.as_ptr(), destination.as_ptr(), 0) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

impl VolumeRead for PhysicalSqliteReader {
    fn snapshot(&self) -> &graft::snapshot::Snapshot {
        &self.snapshot
    }

    fn page_count(&self) -> PageCount {
        self.snapshot.page_count
    }

    fn read_page(&self, pageidx: PageIdx) -> Result<Page, graft::err::GraftErr> {
        let page_no = pageidx.to_u32();
        if page_no > self.page_count().to_u32() {
            return Ok(Page::EMPTY);
        }
        let mut page_bytes = vec![0_u8; PAGESIZE.as_usize()];
        if let Some(overlay) = self.wal_overlay.as_ref()
            && let Some(&wal_offset) = overlay.page_offsets.get(&page_no)
            && let Some(wal_file) = overlay.wal_file.as_ref()
        {
            let mut wf = wal_file.lock();
            wf.seek(SeekFrom::Start(wal_offset)).map_err(|err| {
                graft::err::LogicalErr::Other(format!(
                    "failed to seek SQLite WAL `{}`: {err}",
                    self.path.display()
                ))
            })?;
            wf.read_exact(&mut page_bytes).map_err(|err| {
                graft::err::LogicalErr::Other(format!(
                    "failed to read SQLite WAL `{}`: {err}",
                    self.path.display()
                ))
            })?;
            return Page::try_from(page_bytes.as_slice()).map_err(|err| {
                graft::err::LogicalErr::Other(format!(
                    "invalid SQLite WAL page in `{}`: {err}",
                    self.path.display()
                ))
                .into()
            });
        }
        let offset = u64::from(page_no - 1) * PAGESIZE.as_u64();
        let mut input = self.input.lock();
        input.seek(SeekFrom::Start(offset)).map_err(|err| {
            graft::err::LogicalErr::Other(format!(
                "failed to seek SQLite database `{}`: {err}",
                self.path.display()
            ))
        })?;
        input.read_exact(&mut page_bytes).map_err(|err| {
            graft::err::LogicalErr::Other(format!(
                "failed to read SQLite database `{}`: {err}",
                self.path.display()
            ))
        })?;
        Page::try_from(page_bytes.as_slice()).map_err(|err| {
            graft::err::LogicalErr::Other(format!(
                "invalid SQLite page in `{}`: {err}",
                self.path.display()
            ))
            .into()
        })
    }
}

pub(crate) fn physical_sqlite_file_matches_state(
    runtime: &Runtime,
    path: &Path,
    expected: &CommitFileState,
) -> Result<bool, ErrCtx> {
    let physical = PhysicalSqliteReader::open(path)?;
    physical.matches_state(runtime, expected)
}

/// Status uses the same exact-state probe as diff. Retain the `SQLite` read lock while checking
/// its fingerprint and content, so an unrelated Markdown edit does not copy and compare every
/// unchanged database again. WAL and missing/invalid caches keep the authoritative fallback.
pub(super) fn physical_sqlite_file_matches_cached_state(
    runtime: &Runtime,
    repo: &Repository,
    key: &str,
    path: &Path,
    expected: &CommitFileState,
) -> Result<bool, ErrCtx> {
    with_consistent_physical_sqlite_reader(path, |physical| {
        physical.matches_cached_state(runtime, repo, key, expected)
    })
}

/// Verifies the on-disk `SQLite` database while an exclusive replacement lock is already held by
/// `preflight_workspace_checkout`, avoiding a second locking connection on the same handle.
/// On success the caller must keep the read descriptor through replacement. On POSIX, closing
/// *any* descriptor for this inode releases this process's `SQLite` record locks.
pub(super) fn verified_locked_sqlite_file(
    runtime: &Runtime,
    repo: &Repository,
    key: &str,
    path: &Path,
    expected: &CommitFileState,
) -> Result<Option<File>, ErrCtx> {
    // open_snapshot validates the header on its own descriptor. open_stable also performs a
    // separate header probe which would release the exclusive lock as soon as that probe closed.
    let physical = match PhysicalSqliteReader::open_snapshot(path, path, None) {
        Ok(physical) => physical,
        Err(ErrCtx::Repo(graft::repo::RepoErr::Cancelled)) => {
            return Err(ErrCtx::Repo(graft::repo::RepoErr::Cancelled));
        }
        Err(error) => {
            tracing::debug!(
                ?error,
                path = %path.display(),
                "treating unreadable locked worktree database as modified"
            );
            return Ok(None);
        }
    };
    let matches = match physical.matches_indexed_state(repo, key, expected)? {
        Some(matches) => matches,
        None => physical.matches_state(runtime, expected)?,
    };
    Ok(matches.then(|| physical.input.into_inner()))
}

/// Verifies an internally copied, stable worktree candidate against an immutable Graft state.
///
/// The content-addressed page index turns the common path into one sequential candidate read.
/// Missing or invalid index data returns `None`, so the caller can discard the copy and retain
/// authoritative snapshot materialization without making this cache a correctness dependency.
pub(super) fn stable_physical_sqlite_matches_indexed_state(
    repo: &Repository,
    key: &str,
    path: &Path,
    expected: &CommitFileState,
) -> Result<Option<bool>, ErrCtx> {
    let physical = PhysicalSqliteReader::open_stable(path)?;
    physical.matches_indexed_state(repo, key, expected)
}

/// Verifies an internally copied, stable worktree candidate against an immutable Graft state and
/// returns its verified chunk hashes when an exact persisted page index matches every chunk.
/// Missing, invalid, or mismatched index data returns `None`, so the caller falls back to full
/// authoritative snapshot materialization without trusting unverified worktree bytes.
pub(super) fn verify_and_load_indexed_state(
    repo: &Repository,
    key: &str,
    path: &Path,
    expected: &CommitFileState,
) -> Result<Option<Vec<[u8; PAGE_HASH_BYTES]>>, ErrCtx> {
    let cache = SqlitePageHashCache::new(repo, key);
    let Some(expected_hashes) = cache.load(expected)? else {
        return Ok(None);
    };
    let physical = match PhysicalSqliteReader::open_stable(path) {
        Ok(physical) => physical,
        Err(ErrCtx::Repo(graft::repo::RepoErr::Cancelled)) => {
            return Err(ErrCtx::Repo(graft::repo::RepoErr::Cancelled));
        }
        Err(error) => {
            tracing::debug!(?error, "discarding unreadable backup candidate");
            return Ok(None);
        }
    };
    if physical.page_count() != expected.snapshot.page_count {
        return Ok(None);
    }
    let mut visited_chunks = 0_usize;
    let mut matches = true;
    physical.visit_page_chunks(|first_page, chunk_bytes| {
        let chunk_index = (first_page - 1) as usize / PAGE_HASH_CHUNK_PAGES;
        matches &= expected_hashes
            .get(chunk_index)
            .is_some_and(|expected_hash| {
                expected_hash == sqlite_page_chunk_hash(first_page, chunk_bytes).as_bytes()
            });
        visited_chunks += 1;
        Ok(())
    })?;
    if matches && visited_chunks == expected_hashes.len() {
        Ok(Some(expected_hashes))
    } else {
        Ok(None)
    }
}

pub(super) fn store_sqlite_page_hash_cache(
    repo: &Repository,
    key: &str,
    state: &CommitFileState,
    hashes: &[[u8; PAGE_HASH_BYTES]],
) {
    if let Err(error) = SqlitePageHashCache::new(repo, key).store(state, hashes) {
        tracing::debug!(?error, "failed to persist checkout SQLite page index");
    }
}

/// Returns whether the disposable exact page index needed to verify a speculative worktree seed
/// is present and valid. A miss keeps candidate construction on the ordinary post-plan path so a
/// rejected merge plan never starts a full snapshot materialization in the background.
pub(super) fn sqlite_page_index_available(
    repo: &Repository,
    key: &str,
    expected: &CommitFileState,
) -> Result<bool, ErrCtx> {
    SqlitePageHashCache::new(repo, key)
        .load(expected)
        .map(|index| index.is_some())
}

/// Prepares an existing worktree database for atomic replacement.
///
/// Physical `SQLite` files are outside Graft's VFS lock manager. We therefore ask `SQLite` for an
/// exclusive lock, fold a stale WAL into the main database, switch the old file back to rollback
/// journal mode, and remove sidecars before rename. A live writer causes the checkout to fail
/// instead of replacing the main file underneath it.
pub(super) struct SqliteReplacementGuard {
    connection: Option<Connection>,
}

impl SqliteReplacementGuard {
    /// Releases Graft's own `SQLite` handle before changing the directory entry on Windows.
    ///
    /// `SQLite`'s Windows VFS does not request delete sharing for database handles, so keeping this
    /// guard open would make `rename` and `remove_file` fail with `ERROR_ACCESS_DENIED`. The
    /// exclusive-lock preflight still rejects an active external transaction. On Unix we retain
    /// the handle through the filesystem operation, preserving the stronger no-writer race guard.
    pub(super) fn release_for_filesystem_change(&mut self) {
        #[cfg(target_os = "windows")]
        if let Some(connection) = self.connection.take() {
            let _ = connection.execute_batch("ROLLBACK");
        }
    }
}

impl Drop for SqliteReplacementGuard {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            let _ = connection.execute_batch("ROLLBACK");
        }
    }
}

pub(super) fn prepare_sqlite_path_for_replacement(
    path: &Path,
) -> Result<SqliteReplacementGuard, ErrCtx> {
    const LOCK_TIMEOUT: Duration = Duration::from_secs(1);

    if !path.exists() {
        remove_sqlite_sidecars(path)?;
        return Ok(SqliteReplacementGuard { connection: None });
    }
    if !is_sqlite_database_path(path)? {
        return Ok(SqliteReplacementGuard { connection: None });
    }

    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(LOCK_TIMEOUT)?;
    match connection.execute_batch("BEGIN EXCLUSIVE; ROLLBACK;") {
        Ok(()) => {}
        Err(rusqlite::Error::SqliteFailure(error, _))
            if matches!(
                error.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) =>
        {
            return Err(ErrCtx::InvalidCommand(
                format!(
                    "cannot replace SQLite database `{}` while another transaction is active",
                    path.display()
                )
                .into(),
            ));
        }
        Err(error) => return Err(error.into()),
    }

    let journal_mode: String =
        connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if journal_mode.eq_ignore_ascii_case("wal") {
        let (busy, log_pages, checkpointed_pages): (i64, i64, i64) =
            connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        if busy != 0 || log_pages != checkpointed_pages {
            return Err(ErrCtx::InvalidCommand(
                format!(
                    "cannot replace SQLite database `{}` while its WAL is in use",
                    path.display()
                )
                .into(),
            ));
        }
        let normalized: String =
            connection.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
        if !normalized.eq_ignore_ascii_case("delete") {
            return Err(ErrCtx::InvalidCommand(
                format!(
                    "could not detach WAL before replacing SQLite database `{}`",
                    path.display()
                )
                .into(),
            ));
        }
    }
    match connection.execute_batch("BEGIN EXCLUSIVE") {
        Ok(()) => {}
        Err(rusqlite::Error::SqliteFailure(error, _))
            if matches!(
                error.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) =>
        {
            return Err(ErrCtx::InvalidCommand(
                format!(
                    "cannot replace SQLite database `{}` while another transaction is active",
                    path.display()
                )
                .into(),
            ));
        }
        Err(error) => return Err(error.into()),
    }
    // OPFS is driven by a single browser worker, so there is no second SQLite
    // process to exclude. WasmFS cannot safely rename an OPFS file while a
    // connection still owns its sync access handle: closing that old handle
    // after the rename can overwrite the replacement. Finish preparation and
    // release the handle before checkout moves the file.
    #[cfg(all(target_arch = "wasm32", target_os = "emscripten"))]
    {
        connection.execute_batch("ROLLBACK")?;
        drop(connection);
        remove_sqlite_sidecars(path)?;
        return Ok(SqliteReplacementGuard { connection: None });
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "emscripten")))]
    {
        remove_sqlite_sidecars(path)?;
        Ok(SqliteReplacementGuard { connection: Some(connection) })
    }
}

pub(super) fn remove_sqlite_sidecars(path: &Path) -> Result<(), ErrCtx> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar = PathBuf::from(sidecar);
        match std::fs::symlink_metadata(&sidecar) {
            Ok(metadata) if metadata.file_type().is_file() => std::fs::remove_file(sidecar)?,
            Ok(_) => {
                return Err(ErrCtx::InvalidCommand(
                    format!(
                        "SQLite sidecar `{}` is not a regular file",
                        sidecar.display()
                    )
                    .into(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Imports a physical `SQLite` worktree file into Graft storage.
///
/// When a staged or committed base exists, unchanged pages remain referenced by the base snapshot
/// and only changed pages produce a new storage commit. The committed repository representation is
/// unchanged: callers still receive a `CommitFileState` containing a Volume and immutable snapshot.
pub(super) fn import_physical_sqlite_file_state(
    runtime: &Runtime,
    path: &Path,
    base: Option<&CommitFileState>,
) -> Result<CommitFileState, ErrCtx> {
    let physical = PhysicalSqliteReader::open(path)?;
    import_sqlite_reader_state(runtime, path, base, &physical, None, None)
        .map(|(state, _, _)| state)
}

#[cfg(test)]
pub(super) fn prepare_physical_sqlite_file_state(
    runtime: &Runtime,
    path: &Path,
    base: Option<&CommitFileState>,
) -> Result<(CommitFileState, PreparedSqliteStage), ErrCtx> {
    prepare_physical_sqlite_file_state_with_cache(runtime, path, base, None)
}

pub(crate) fn prepare_cached_physical_sqlite_file_state(
    runtime: &Runtime,
    repo: &Repository,
    key: &str,
    path: &Path,
    base: Option<&CommitFileState>,
) -> Result<(CommitFileState, PreparedSqliteStage), ErrCtx> {
    if std::fs::metadata(path)?.len() < MIN_PAGE_HASH_CACHE_FILE_BYTES {
        return prepare_physical_sqlite_file_state_with_cache(runtime, path, base, None);
    }
    let cache = SqlitePageHashCache::new(repo, key);
    prepare_physical_sqlite_file_state_with_cache(runtime, path, base, Some(&cache))
}

fn prepare_physical_sqlite_file_state_with_cache(
    runtime: &Runtime,
    path: &Path,
    base: Option<&CommitFileState>,
    cache: Option<&SqlitePageHashCache>,
) -> Result<(CommitFileState, PreparedSqliteStage), ErrCtx> {
    let expected_ownership = match (base, cache) {
        (Some(base), Some(cache)) => match cache.load_ownership(base) {
            Ok(index) => index,
            Err(error) => {
                tracing::debug!(?error, "ignoring unreadable SQLite page-ownership cache");
                None
            }
        },
        _ => None,
    };
    let cached_hashes = match (base, cache) {
        (Some(base), Some(cache)) => match cache.load(base) {
            Ok(hashes) => hashes,
            Err(error) => {
                tracing::debug!(?error, "ignoring unreadable SQLite page-index cache");
                None
            }
        },
        _ => None,
    };
    if let Some(locked) = LockedPhysicalSqliteReader::open(path)? {
        let (state, changed_pages, page_hash_cache_hit) = import_sqlite_reader_state(
            runtime,
            path,
            base,
            &locked.physical,
            cache,
            cached_hashes,
        )?;
        let previous_reader =
            base.map(|state| runtime.snapshot_reader(state.snapshot.to_snapshot()));
        let prepared_table_candidates = Some(
            locked.physical.table_candidates_for_changed_pages(
                &changed_pages,
                previous_reader
                    .as_ref()
                    .map(|reader| reader as &dyn VolumeRead),
                expected_ownership.as_ref(),
            )?,
        );
        let prepared = PreparedSqliteStage {
            physical: None,
            prepared_table_candidates,
            previous: base.cloned(),
            staged: state.clone(),
            changed_pages,
            page_hash_cache_hit,
        };
        return Ok((state, prepared));
    }

    let physical = PhysicalSqliteReader::open(path)?;
    let (state, changed_pages, page_hash_cache_hit) =
        import_sqlite_reader_state(runtime, path, base, &physical, cache, cached_hashes)?;
    let prepared = PreparedSqliteStage {
        physical: Some(physical),
        prepared_table_candidates: None,
        previous: base.cloned(),
        staged: state.clone(),
        changed_pages,
        page_hash_cache_hit,
    };
    Ok((state, prepared))
}

pub(super) fn import_stable_sqlite_file_state(
    runtime: &Runtime,
    path: &Path,
    base: Option<&CommitFileState>,
) -> Result<CommitFileState, ErrCtx> {
    let physical = PhysicalSqliteReader::open_stable(path)?;
    import_sqlite_reader_state(runtime, path, base, &physical, None, None)
        .map(|(state, _, _)| state)
}

/// Imports a stable `SQLite` candidate from a conservative set of physically changed pages.
///
/// Callers must derive `changed_pages` from `SQLite`'s committed WAL frames. Every listed page is
/// still compared with the immutable base before writing, so false positives are harmless. WAL
/// validation failure must use [`import_stable_sqlite_file_state`] instead of calling this helper.
pub(super) fn import_stable_sqlite_file_state_from_changed_pages(
    runtime: &Runtime,
    path: &Path,
    base: &CommitFileState,
    changed_pages: &BTreeSet<u32>,
) -> Result<CommitFileState, ErrCtx> {
    let physical = PhysicalSqliteReader::open_stable(path)?;
    let base_reader = runtime.snapshot_reader(base.snapshot.to_snapshot());
    let mut target = None;
    for &page_number in changed_pages {
        graft::repo::cancellation_checkpoint()?;
        if page_number == 0 || page_number > physical.page_count().to_u32() {
            continue;
        }
        let pageidx = PageIdx::try_from(page_number).map_err(|error| {
            ErrCtx::InvalidCommand(
                format!(
                    "invalid SQLite WAL page index in `{}`: {error}",
                    path.display()
                )
                .into(),
            )
        })?;
        let page = physical.read_page(pageidx)?;
        let unchanged = base_reader.page_count().contains(pageidx)
            && sqlite_page_bytes_equal(
                page_number,
                base_reader.read_page(pageidx)?.as_ref(),
                page.as_ref(),
            );
        if unchanged {
            continue;
        }
        ensure_import_target(runtime, Some(base), &mut target)?
            .writer
            .write_page(pageidx, page)?;
    }

    if base.snapshot.page_count != physical.page_count() {
        ensure_import_target(runtime, Some(base), &mut target)?
            .writer
            .soft_truncate(physical.page_count())?;
    }

    match target {
        Some(target) => target.commit(runtime),
        None => Ok(base.clone()),
    }
}

fn import_sqlite_reader_state(
    runtime: &Runtime,
    path: &Path,
    base: Option<&CommitFileState>,
    physical: &PhysicalSqliteReader,
    cache: Option<&SqlitePageHashCache>,
    cached_hashes: Option<Vec<[u8; PAGE_HASH_BYTES]>>,
) -> Result<(CommitFileState, BTreeSet<u32>, bool), ErrCtx> {
    let page_hash_cache_hit = cached_hashes.is_some();
    let base_reader = base.map(|state| runtime.snapshot_reader(state.snapshot.to_snapshot()));
    let mut target = None;
    let mut changed_pages = BTreeSet::new();
    let page_count = physical.page_count().to_u32() as usize;
    let mut current_hashes = Vec::new();
    let mut used_wal_fast_path = false;

    let probe_candidates = if let (Some(base_state), Some(cache), Some(hashes)) =
        (base, cache, cached_hashes.as_ref())
        && physical.snapshot_path == physical.path
        && physical.page_count() == base_state.snapshot.page_count
        && hashes.len() == page_hash_chunk_count(page_count)
        && let Ok(identity) = worktree_diff_probe_identity(path, cache, base_state)
        && let Some(probe) = load_worktree_diff_probe(&identity)
    {
        probe.changed_pages
    } else {
        None
    };

    if let (Some(base_state), Some(overlay)) = (base, physical.wal_overlay.as_ref())
        && let Some(candidates) = wal_candidate_pages_if_main_unchanged(path, base_state, overlay)
    {
        used_wal_fast_path = true;
        for page_number in candidates {
            graft::repo::cancellation_checkpoint()?;
            if page_number > physical.page_count().to_u32() {
                continue;
            }
            let pageidx = PageIdx::try_from(page_number).map_err(|error| {
                ErrCtx::InvalidCommand(
                    format!("invalid SQLite page index in `{}`: {error}", path.display()).into(),
                )
            })?;
            let current_page = physical.read_page(pageidx)?;
            let unchanged = match &base_reader {
                Some(reader) if reader.page_count().contains(pageidx) => sqlite_page_bytes_equal(
                    page_number,
                    reader.read_page(pageidx)?.as_ref(),
                    current_page.as_ref(),
                ),
                _ => false,
            };
            if unchanged {
                continue;
            }
            changed_pages.insert(page_number);
            let target = ensure_import_target(runtime, base, &mut target)?;
            target.writer.write_page(pageidx, current_page)?;
        }
    } else if let Some(candidates) = probe_candidates {
        current_hashes = cached_hashes.expect("verified cached hashes");
        let mut dirty_chunks = BTreeSet::new();
        for page_number in candidates {
            graft::repo::cancellation_checkpoint()?;
            if page_number == 0 || page_number > physical.page_count().to_u32() {
                continue;
            }
            let pageidx = PageIdx::try_from(page_number).map_err(|error| {
                ErrCtx::InvalidCommand(
                    format!("invalid SQLite page index in `{}`: {error}", path.display()).into(),
                )
            })?;
            let current_page = physical.read_page(pageidx)?;
            let unchanged = match &base_reader {
                Some(reader) if reader.page_count().contains(pageidx) => sqlite_page_bytes_equal(
                    page_number,
                    reader.read_page(pageidx)?.as_ref(),
                    current_page.as_ref(),
                ),
                _ => false,
            };
            if unchanged {
                continue;
            }
            changed_pages.insert(page_number);
            dirty_chunks.insert((page_number - 1) as usize / PAGE_HASH_CHUNK_PAGES);
            let target = ensure_import_target(runtime, base, &mut target)?;
            target.writer.write_page(pageidx, current_page)?;
        }
        let total_pages = physical.page_count().to_u32();
        let mut chunk_buf = Vec::with_capacity(PAGE_HASH_CHUNK_BYTES);
        for chunk_idx in dirty_chunks {
            let first_page = (chunk_idx * PAGE_HASH_CHUNK_PAGES) as u32 + 1;
            let chunk_pages = ((total_pages - first_page + 1) as usize).min(PAGE_HASH_CHUNK_PAGES);
            physical.read_page_chunk(first_page, chunk_pages, &mut chunk_buf)?;
            current_hashes[chunk_idx] = *sqlite_page_chunk_hash(first_page, &chunk_buf).as_bytes();
        }
    } else {
        current_hashes.reserve(page_hash_chunk_count(page_count));
        physical.visit_page_chunks(|first_page, chunk_bytes| {
            let current_hash = *sqlite_page_chunk_hash(first_page, chunk_bytes).as_bytes();
            current_hashes.push(current_hash);
            let chunk_index = (first_page - 1) as usize / PAGE_HASH_CHUNK_PAGES;
            if cached_hashes
                .as_ref()
                .and_then(|hashes| hashes.get(chunk_index))
                .is_some_and(|expected| expected == &current_hash)
            {
                return Ok(());
            }

            for (page_offset, page_bytes) in
                chunk_bytes.chunks_exact(PAGESIZE.as_usize()).enumerate()
            {
                let page_number = first_page + page_offset as u32;
                let pageidx = PageIdx::try_from(page_number).map_err(|error| {
                    ErrCtx::InvalidCommand(
                        format!("invalid SQLite page index in `{}`: {error}", path.display())
                            .into(),
                    )
                })?;
                let unchanged = match &base_reader {
                    Some(reader) if reader.page_count().contains(pageidx) => {
                        sqlite_page_bytes_equal(
                            page_number,
                            reader.read_page(pageidx)?.as_ref(),
                            page_bytes,
                        )
                    }
                    _ => false,
                };
                if unchanged {
                    continue;
                }
                changed_pages.insert(page_number);
                let target = ensure_import_target(runtime, base, &mut target)?;
                let page = Page::try_from(page_bytes).map_err(|error| {
                    ErrCtx::InvalidCommand(
                        format!("invalid SQLite page in `{}`: {error}", path.display()).into(),
                    )
                })?;
                target.writer.write_page(pageidx, page)?;
            }
            Ok(())
        })?;
    }

    if base.is_none_or(|state| state.snapshot.page_count != physical.page_count()) {
        if let Some(base) = base {
            for page_number in
                (physical.page_count().to_u32() + 1)..=base.snapshot.page_count.to_u32()
            {
                changed_pages.insert(page_number);
            }
        }
        let target = ensure_import_target(runtime, base, &mut target)?;
        target.writer.soft_truncate(physical.page_count())?;
    }

    let state = match target {
        Some(target) => target.commit(runtime)?,
        None => base
            .cloned()
            .expect("an unchanged import must have a base snapshot"),
    };
    if physical.snapshot_path == physical.path {
        let wal_pages = physical
            .wal_overlay
            .as_ref()
            .map(|w| w.page_offsets.keys().copied().collect())
            .unwrap_or_default();
        record_clean_main_db_fingerprint(path, &state, wal_pages);
    }
    if !used_wal_fast_path
        && let Some(cache) = cache
        && let Err(error) = cache.store(&state, &current_hashes)
    {
        tracing::debug!(?error, "failed to persist SQLite page-index cache");
    }
    if let Some(cache) = cache {
        match physical.page_ownership_index() {
            Ok(Some(index)) => {
                if let Err(error) = cache.store_ownership(&state, index) {
                    tracing::debug!(?error, "failed to persist SQLite page ownership");
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(?error, "failed to derive SQLite page ownership");
            }
        }
    }
    tracing::debug!(
        path = %path.display(),
        page_count,
        chunks_hashed = current_hashes.len(),
        changed_pages = changed_pages.len(),
        page_hash_cache_hit,
        "prepared physical SQLite state"
    );
    Ok((state, changed_pages, page_hash_cache_hit))
}

struct ImportTarget {
    vid: VolumeId,
    writer: VolumeWriter,
    cleanup_on_error: bool,
    inherited: Option<RepoSnapshot>,
}

impl ImportTarget {
    fn open(runtime: &Runtime, base: Option<&CommitFileState>) -> Result<Self, ErrCtx> {
        if let Some(base) = base {
            let snapshot = base.snapshot.to_snapshot();
            if runtime.volume_exists(&base.volume)?
                && runtime.snapshot_is_latest(&base.volume, &snapshot)?
            {
                return Ok(Self {
                    vid: base.volume.clone(),
                    writer: runtime.volume_writer(base.volume.clone())?,
                    cleanup_on_error: false,
                    inherited: None,
                });
            }

            if !runtime.snapshot_commits_resident(&snapshot)? {
                // A lazy checkout retains only visible pages. Forking its old
                // storage commits would require hashing hidden historical pages
                // that may be unavailable offline. Seed one new checkpoint from
                // the visible snapshot instead; repository history is untouched.
                // This runs only after an actual worktree change is detected.
                let volume = runtime.volume_open(None, None, None)?;
                let seed = (|| -> Result<_, ErrCtx> {
                    let reader = runtime.snapshot_reader(snapshot);
                    let mut writer = runtime.volume_writer(volume.vid.clone())?;
                    for page in reader.page_count().iter() {
                        writer.write_page(page, reader.read_page(page)?)?;
                    }
                    Ok(writer)
                })();
                return match seed {
                    Ok(writer) => Ok(Self {
                        vid: volume.vid,
                        writer,
                        cleanup_on_error: true,
                        inherited: None,
                    }),
                    Err(error) => {
                        let _ = runtime.volume_delete(&volume.vid);
                        Err(error)
                    }
                };
            }
            let volume = runtime.volume_from_snapshot(&snapshot)?;
            return Ok(Self {
                writer: runtime.volume_writer(volume.vid.clone())?,
                vid: volume.vid,
                cleanup_on_error: true,
                inherited: base
                    .snapshot
                    .ranges
                    .iter()
                    .all(|range| !range.commits.is_empty())
                    .then(|| base.snapshot.clone()),
            });
        }

        let volume = runtime.volume_open(None, None, None)?;
        Ok(Self {
            writer: runtime.volume_writer(volume.vid.clone())?,
            vid: volume.vid,
            cleanup_on_error: true,
            inherited: None,
        })
    }

    fn commit(mut self, runtime: &Runtime) -> Result<CommitFileState, ErrCtx> {
        let writer = self.writer;
        let reader = match writer.commit() {
            Ok(reader) => reader,
            Err(err) => {
                if self.cleanup_on_error {
                    let _ = runtime.volume_delete(&self.vid);
                }
                return Err(err.into());
            }
        };
        self.cleanup_on_error = false;
        let snapshot = if let Some(base) = self.inherited {
            // A local fork rewrites its log IDs for independent writers. Only
            // its new commit changed pages. Keep the parent's immutable storage
            // identities in the repository snapshot for the inherited bytes.
            let snapshot = reader.snapshot();
            let (log, lsn) = snapshot
                .head()
                .ok_or_else(|| ErrCtx::InvalidCommand("missing committed SQLite delta".into()))?;
            let delta = graft::snapshot::Snapshot::new(log.clone(), lsn..=lsn, snapshot.page_count);
            let mut result = repo_snapshot_with_commit_hashes(runtime, &delta)?;
            result.ranges.extend(base.ranges);
            result
        } else {
            repo_snapshot_with_commit_hashes(runtime, reader.snapshot())?
        };
        Ok(CommitFileState { volume: self.vid, snapshot })
    }
}

fn ensure_import_target<'a>(
    runtime: &Runtime,
    base: Option<&CommitFileState>,
    target: &'a mut Option<ImportTarget>,
) -> Result<&'a mut ImportTarget, ErrCtx> {
    if target.is_none() {
        *target = Some(ImportTarget::open(runtime, base)?);
    }
    Ok(target.as_mut().expect("import target was initialized"))
}

pub(super) fn sqlite_page_size_from_header(header: &[u8; 100]) -> u32 {
    let raw = u16::from_be_bytes([header[16], header[17]]);
    if raw == 1 { 65_536 } else { raw as u32 }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use graft::setup::setup_graft_temporary;
    use rusqlite::params;
    use std::io::Write;

    use super::*;

    fn test_runtime() -> Runtime {
        setup_graft_temporary(RemoteConfig::Memory, None).unwrap()
    }

    #[test]
    fn editing_a_fork_publishes_only_the_new_sqlite_commit() {
        let runtime = test_runtime();
        let volume = runtime.volume_open(None, None, None).unwrap();
        let page =
            |value| Page::from_buf(bytes::Bytes::from(vec![value; PAGESIZE.as_usize()])).unwrap();
        let mut writer = runtime.volume_writer(volume.vid.clone()).unwrap();
        for number in 1..=3 {
            writer
                .write_page(PageIdx::try_new(number).unwrap(), page(1))
                .unwrap();
        }
        let snapshot = writer.commit().unwrap().snapshot().clone();
        let base = CommitFileState {
            volume: volume.vid.clone(),
            snapshot: repo_snapshot_with_commit_hashes(&runtime, &snapshot).unwrap(),
        };
        // A different writer advances the local volume. Fork the exact base.
        let mut other = runtime.volume_writer(volume.vid).unwrap();
        other
            .write_page(PageIdx::try_new(1).unwrap(), page(9))
            .unwrap();
        other.commit().unwrap();
        let mut fork = ImportTarget::open(&runtime, Some(&base)).unwrap();
        fork.writer
            .write_page(PageIdx::try_new(3).unwrap(), page(2))
            .unwrap();
        let result = fork.commit(&runtime).unwrap();
        let delta = repo_file_delta_snapshot(&result, std::slice::from_ref(&base));
        assert_eq!(delta.expected_commit_count(), 1);
        let reader = runtime.snapshot_reader(result.snapshot.to_snapshot());
        assert_eq!(
            reader.read_page(PageIdx::try_new(1).unwrap()).unwrap(),
            page(1)
        );
        assert_eq!(
            reader.read_page(PageIdx::try_new(3).unwrap()).unwrap(),
            page(2)
        );
    }

    #[test]
    fn lazy_import_seeds_visible_pages_without_fetching_hidden_history() {
        let directory = tempfile::tempdir().unwrap();
        let config = RemoteConfig::Fs {
            root: directory.path().to_string_lossy().into_owned(),
        };
        let remote = Arc::new(config.clone().build().unwrap());
        let source = setup_graft_temporary(config, None).unwrap();
        let volume = source.volume_open(None, None, None).unwrap();
        let page =
            |value| Page::from_buf(bytes::Bytes::from(vec![value; PAGESIZE.as_usize()])).unwrap();
        let mut writer = source.volume_writer(volume.vid.clone()).unwrap();
        for number in 1..=140 {
            writer
                .write_page(PageIdx::try_new(number).unwrap(), page(1))
                .unwrap();
        }
        writer.commit().unwrap();
        let mut writer = source.volume_writer(volume.vid.clone()).unwrap();
        for number in 1..=70 {
            writer
                .write_page(PageIdx::try_new(number).unwrap(), page(2))
                .unwrap();
        }
        let snapshot = writer.commit().unwrap().snapshot().clone();
        let base = CommitFileState {
            volume: volume.vid,
            snapshot: repo_snapshot_with_commit_hashes(&source, &snapshot).unwrap(),
        };
        source
            .snapshot_push_to(snapshot.clone(), remote.clone())
            .unwrap();
        let target = test_runtime();
        target
            .snapshot_hydrate_from(snapshot.clone(), remote)
            .unwrap();
        assert!(target.snapshot_hydration_cached(&snapshot).unwrap());
        assert!(!target.snapshot_commits_resident(&snapshot).unwrap());
        // The target has no configured source and must remain editable offline.
        let mut imported = ImportTarget::open(&target, Some(&base)).unwrap();
        imported
            .writer
            .write_page(PageIdx::try_new(140).unwrap(), page(3))
            .unwrap();
        let state = imported.commit(&target).unwrap();
        assert_eq!(state.snapshot.ranges.len(), 1);
        assert_eq!(state.snapshot.ranges[0].commits.len(), 1);
        assert!(
            target
                .snapshot_commits_resident(&state.snapshot.to_snapshot())
                .unwrap()
        );
        let reader = target.snapshot_reader(state.snapshot.to_snapshot());
        for (number, value) in [(1, 2), (100, 1), (140, 3)] {
            assert_eq!(
                reader.read_page(PageIdx::try_new(number).unwrap()).unwrap(),
                page(value)
            );
        }
        assert!(!target.snapshot_commits_resident(&snapshot).unwrap());
    }

    fn create_database(path: &Path, journal_mode: &str) -> Connection {
        let mut connection = Connection::open(path).unwrap();
        connection
            .pragma_update(None, "page_size", PAGESIZE.as_u32())
            .unwrap();
        let actual_mode: String = connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        if !actual_mode.eq_ignore_ascii_case(journal_mode) {
            let sql = format!("PRAGMA journal_mode={journal_mode}");
            connection.query_row(&sql, [], |_| Ok(())).unwrap();
        }
        if journal_mode.eq_ignore_ascii_case("wal") {
            connection
                .pragma_update(None, "wal_autocheckpoint", 0)
                .unwrap();
        }
        connection
            .execute_batch("CREATE TABLE records(id INTEGER PRIMARY KEY, payload BLOB NOT NULL);")
            .unwrap();
        let transaction = connection.transaction().unwrap();
        for id in 1..=64_i64 {
            transaction
                .execute(
                    "INSERT INTO records(id, payload) VALUES (?1, ?2)",
                    params![id, vec![id as u8; 3_000]],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
        connection
    }

    fn create_freelist_database(path: &Path) -> Connection {
        let mut connection = Connection::open(path).unwrap();
        connection
            .pragma_update(None, "page_size", PAGESIZE.as_u32())
            .unwrap();
        connection
            .execute_batch(
                "CREATE TABLE views(id TEXT PRIMARY KEY, layout_json TEXT NOT NULL) WITHOUT ROWID;
                 CREATE TABLE unrelated(id INTEGER PRIMARY KEY, payload BLOB NOT NULL);
                 INSERT INTO views(id, layout_json) VALUES ('grid', '{}');",
            )
            .unwrap();
        let transaction = connection.transaction().unwrap();
        for id in 1..=2_048_i64 {
            transaction
                .execute(
                    "INSERT INTO unrelated(id, payload) VALUES (?1, ?2)",
                    params![id, vec![id as u8; 3_000]],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
        connection
            .execute("DELETE FROM unrelated WHERE id <= 1024", [])
            .unwrap();
        let freelist_count: u32 = connection
            .pragma_query_value(None, "freelist_count", |row| row.get(0))
            .unwrap();
        assert!(freelist_count > 1);
        connection
    }

    fn next_random(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    fn create_randomized_without_rowid_database(path: &Path) -> Connection {
        let mut connection = Connection::open(path).unwrap();
        connection
            .pragma_update(None, "page_size", PAGESIZE.as_u32())
            .unwrap();
        connection
            .execute_batch(
                "CREATE TABLE records(
                    id TEXT PRIMARY KEY COLLATE BINARY,
                    payload BLOB NOT NULL,
                    marker INTEGER NOT NULL
                 ) STRICT, WITHOUT ROWID;",
            )
            .unwrap();

        let mut seed = 0x5EED_CAFE_F00D_BAAD_u64;
        let transaction = connection.transaction().unwrap();
        for index in 0..768_u32 {
            let payload_len = if index % 41 == 0 {
                9_000
            } else {
                128 + (next_random(&mut seed) % 1_700) as usize
            };
            transaction
                .execute(
                    "INSERT INTO records(id, payload, marker) VALUES (?1, ?2, ?3)",
                    params![
                        format!("base-{index:04}"),
                        vec![(next_random(&mut seed) & 0xff) as u8; payload_len],
                        next_random(&mut seed) as i64,
                    ],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
        connection
    }

    fn prepare_with_forced_page_cache(
        runtime: &Runtime,
        repo: &Repository,
        key: &str,
        path: &Path,
        base: Option<&CommitFileState>,
    ) -> Result<(CommitFileState, PreparedSqliteStage), ErrCtx> {
        let cache = SqlitePageHashCache::new(repo, key);
        prepare_physical_sqlite_file_state_with_cache(runtime, path, base, Some(&cache))
    }

    #[test]
    fn page_index_ignores_sqlite_volatile_header_fields() {
        let original = vec![0_u8; PAGESIZE.as_usize()];
        let mut header_changed = original.clone();
        header_changed[SQLITE_FILE_CHANGE_COUNTER_OFFSET..SQLITE_FILE_CHANGE_COUNTER_OFFSET + 4]
            .copy_from_slice(&17_u32.to_be_bytes());
        header_changed[SQLITE_SCHEMA_COOKIE_OFFSET..SQLITE_SCHEMA_COOKIE_OFFSET + 4]
            .copy_from_slice(&19_u32.to_be_bytes());
        header_changed[SQLITE_VERSION_VALID_FOR_OFFSET..SQLITE_VERSION_VALID_FOR_OFFSET + 4]
            .copy_from_slice(&23_u32.to_be_bytes());
        header_changed[SQLITE_LIBRARY_VERSION_OFFSET..SQLITE_LIBRARY_VERSION_OFFSET + 4]
            .copy_from_slice(&3_053_001_u32.to_be_bytes());

        assert!(sqlite_page_bytes_equal(1, &original, &header_changed));
        assert_eq!(
            sqlite_page_chunk_hash(1, &original),
            sqlite_page_chunk_hash(1, &header_changed)
        );

        let mut content_changed = header_changed;
        content_changed[100] = 1;
        assert!(!sqlite_page_bytes_equal(1, &original, &content_changed));
        assert_ne!(
            sqlite_page_chunk_hash(1, &original),
            sqlite_page_chunk_hash(1, &content_changed)
        );
    }

    #[test]
    fn online_backup_header_metadata_changes_do_not_dirty_database() {
        let temp = tempfile::tempdir().unwrap();
        let source_path = temp.path().join("source.sqlite");
        let snapshot_path = temp.path().join("snapshot.sqlite");
        drop(create_database(&source_path, "delete"));

        let mut source = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&source_path)
            .unwrap();
        source
            .seek(SeekFrom::Start(SQLITE_LIBRARY_VERSION_OFFSET as u64))
            .unwrap();
        source.write_all(&1_u32.to_be_bytes()).unwrap();
        source
            .seek(SeekFrom::Start(SQLITE_SCHEMA_COOKIE_OFFSET as u64))
            .unwrap();
        source.write_all(&17_u32.to_be_bytes()).unwrap();
        source.sync_all().unwrap();
        drop(source);

        backup_sqlite_source_online(&source_path, &snapshot_path, Duration::from_secs(5)).unwrap();

        let source = std::fs::read(&source_path).unwrap();
        let snapshot = std::fs::read(&snapshot_path).unwrap();
        assert_ne!(
            &source[SQLITE_SCHEMA_COOKIE_OFFSET
                ..SQLITE_SCHEMA_COOKIE_OFFSET + SQLITE_VOLATILE_HEADER_FIELD_BYTES],
            &snapshot[SQLITE_SCHEMA_COOKIE_OFFSET
                ..SQLITE_SCHEMA_COOKIE_OFFSET + SQLITE_VOLATILE_HEADER_FIELD_BYTES]
        );
        assert_ne!(
            &source[SQLITE_LIBRARY_VERSION_OFFSET
                ..SQLITE_LIBRARY_VERSION_OFFSET + SQLITE_VOLATILE_HEADER_FIELD_BYTES],
            &snapshot[SQLITE_LIBRARY_VERSION_OFFSET
                ..SQLITE_LIBRARY_VERSION_OFFSET + SQLITE_VOLATILE_HEADER_FIELD_BYTES]
        );
        assert!(sqlite_page_bytes_equal(
            1,
            &source[..PAGESIZE.as_usize()],
            &snapshot[..PAGESIZE.as_usize()]
        ));
    }

    #[test]
    fn unchanged_import_reuses_snapshot_and_changed_import_is_incremental() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "delete");
        let runtime = test_runtime();

        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();
        let commits_before = runtime.volume_log(&initial.volume).unwrap().len();
        let unchanged = import_physical_sqlite_file_state(&runtime, &path, Some(&initial)).unwrap();
        assert_eq!(unchanged, initial);
        assert_eq!(
            runtime.volume_log(&initial.volume).unwrap().len(),
            commits_before
        );

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 32",
                [vec![0xA5_u8; 3_000]],
            )
            .unwrap();
        let updated = import_physical_sqlite_file_state(&runtime, &path, Some(&initial)).unwrap();
        assert_eq!(updated.volume, initial.volume);
        assert_ne!(updated.snapshot, initial.snapshot);

        let latest = runtime.volume_log(&updated.volume).unwrap().remove(0);
        assert!(latest.changed_pages > 0);
        assert!(latest.changed_pages < updated.snapshot.page_count.to_u32() as usize);
    }

    #[test]
    fn sparse_page_candidates_match_authoritative_diff_across_randomized_btree_changes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("randomized-without-rowid.sqlite");
        let mut connection = create_randomized_without_rowid_database(&path);
        let runtime = test_runtime();
        let mut previous = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();
        let mut seed = 0xA11C_E5E1_5A7E_2026_u64;

        for round in 0..6_u32 {
            let transaction = connection.transaction().unwrap();

            // Update stable keys with both inline and overflow payloads.
            for update in 0..48_u32 {
                let index = 256 + (next_random(&mut seed) % 384) as u32;
                let payload_len = if update % 7 == 0 {
                    12_000 + (next_random(&mut seed) % 4_000) as usize
                } else {
                    64 + (next_random(&mut seed) % 2_400) as usize
                };
                transaction
                    .execute(
                        "UPDATE records SET payload = ?1, marker = ?2 WHERE id = ?3",
                        params![
                            vec![(next_random(&mut seed) & 0xff) as u8; payload_len],
                            next_random(&mut seed) as i64,
                            format!("base-{index:04}"),
                        ],
                    )
                    .unwrap();
            }

            // Delete a disjoint key range while inserts force repeated page splits.
            for deletion in 0..20_u32 {
                let index = round * 20 + deletion;
                transaction
                    .execute(
                        "DELETE FROM records WHERE id = ?1",
                        [format!("base-{index:04}")],
                    )
                    .unwrap();
            }
            for insertion in 0..96_u32 {
                let payload_len = if insertion % 11 == 0 {
                    10_000
                } else {
                    96 + (next_random(&mut seed) % 2_000) as usize
                };
                transaction
                    .execute(
                        "INSERT INTO records(id, payload, marker) VALUES (?1, ?2, ?3)",
                        params![
                            format!("round-{round:02}-{insertion:04}"),
                            vec![(next_random(&mut seed) & 0xff) as u8; payload_len],
                            next_random(&mut seed) as i64,
                        ],
                    )
                    .unwrap();
            }
            transaction.commit().unwrap();

            let current =
                import_physical_sqlite_file_state(&runtime, &path, Some(&previous)).unwrap();
            let from = previous.snapshot.to_snapshot();
            let to = current.snapshot.to_snapshot();
            let candidates = runtime
                .snapshot_changed_page_candidates(&from, &to)
                .unwrap();
            assert!(
                !candidates.is_empty(),
                "round {round} produced no candidates"
            );

            let authoritative =
                crate::row_level_diff::row_level_diff_snapshots(&runtime, &from, &to).unwrap();
            let sparse = crate::row_level_diff::row_level_diff_snapshots_with_page_candidates(
                &runtime,
                &from,
                &to,
                &candidates,
            )
            .unwrap();

            assert_eq!(sparse.analysis, authoritative.analysis, "round {round}");
            assert_eq!(
                sparse.schema_changes, authoritative.schema_changes,
                "round {round}"
            );
            assert_eq!(
                sparse.table_changes, authoritative.table_changes,
                "round {round}"
            );
            assert_eq!(
                sparse.opaque_changes, authoritative.opaque_changes,
                "round {round}"
            );
            previous = current;
        }
    }

    #[test]
    fn staged_candidates_require_an_exact_worktree_match() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "delete");
        let runtime = test_runtime();
        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 32",
                [vec![0xA5_u8; 3_000]],
            )
            .unwrap();
        let updated = import_physical_sqlite_file_state(&runtime, &path, Some(&initial)).unwrap();
        let previous_reader = runtime.snapshot_reader(initial.snapshot.to_snapshot());
        let staged_reader = runtime.snapshot_reader(updated.snapshot.to_snapshot());
        let physical = PhysicalSqliteReader::open(&path).unwrap();
        assert_eq!(
            physical
                .staged_table_candidates(&staged_reader, &previous_reader)
                .unwrap(),
            Some(BTreeSet::from(["records".to_string()]))
        );

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 48",
                [vec![0x5A_u8; 3_000]],
            )
            .unwrap();
        let changed_after_stage = PhysicalSqliteReader::open(&path).unwrap();
        assert_eq!(
            changed_after_stage
                .staged_table_candidates(&staged_reader, &previous_reader)
                .unwrap(),
            None
        );
    }

    #[test]
    fn prepared_stage_keeps_candidates_after_worktree_moves_on() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "delete");
        let runtime = test_runtime();
        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 32",
                [vec![0xA5_u8; 3_000]],
            )
            .unwrap();
        let (staged, prepared) =
            prepare_physical_sqlite_file_state(&runtime, &path, Some(&initial)).unwrap();

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 48",
                [vec![0x5A_u8; 3_000]],
            )
            .unwrap();

        assert!(prepared.matches(&initial, &staged));
        assert_eq!(
            prepared.table_candidates().unwrap(),
            Some(BTreeSet::from(["records".to_string()]))
        );
    }

    #[test]
    fn cached_stage_reuses_persisted_page_hashes_for_the_exact_base() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "delete");
        let runtime = test_runtime();
        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 32",
                [vec![0xA5_u8; 3_000]],
            )
            .unwrap();
        let (first, first_prepared) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, Some(&initial))
                .unwrap();
        assert!(!first_prepared.page_hash_cache_hit());

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 48",
                [vec![0x5A_u8; 3_000]],
            )
            .unwrap();
        let (second, second_prepared) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, Some(&first))
                .unwrap();
        assert!(second_prepared.page_hash_cache_hit());
        assert!(second_prepared.physical.is_none());
        assert!(second_prepared.prepared_table_candidates.is_some());
        assert_ne!(second.snapshot, first.snapshot);

        let unchanged =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, Some(&second))
                .unwrap();
        assert!(unchanged.1.page_hash_cache_hit());
        assert_eq!(unchanged.0, second);
        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 1",
                [vec![0xC3_u8; 3_000]],
            )
            .expect("the indexed read lock must be released before stage returns");
    }

    #[test]
    fn cached_stage_detects_repeated_updates_to_the_same_pages() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "delete");
        let runtime = test_runtime();
        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 32",
                [vec![0xA5_u8; 3_000]],
            )
            .unwrap();
        let (first, _) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, Some(&initial))
                .unwrap();
        assert_ne!(first.snapshot, initial.snapshot);

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 32",
                [vec![0x5A_u8; 3_000]],
            )
            .unwrap();
        let (second, prepared) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, Some(&first))
                .unwrap();

        assert!(prepared.page_hash_cache_hit());
        assert_ne!(second.snapshot, first.snapshot);
    }

    #[test]
    fn small_database_skips_the_persistent_page_hash_cache() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("small.sqlite");
        let connection = create_database(&path, "delete");
        assert!(std::fs::metadata(&path).unwrap().len() < MIN_PAGE_HASH_CACHE_FILE_BYTES);
        let runtime = test_runtime();
        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 32",
                [vec![0xA5_u8; 3_000]],
            )
            .unwrap();
        let (_, prepared) = prepare_cached_physical_sqlite_file_state(
            &runtime,
            &repo,
            "small.sqlite",
            &path,
            Some(&initial),
        )
        .unwrap();

        assert!(!prepared.page_hash_cache_hit());
        assert!(!repo.graft_dir().join("cache").join("sqlite-pages").exists());
    }

    #[test]
    fn cached_changed_table_candidates_reuses_the_committed_page_index() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "delete");
        let runtime = test_runtime();
        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 32",
                [vec![0xA5_u8; 3_000]],
            )
            .unwrap();
        let (committed, _) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, Some(&initial))
                .unwrap();

        let matches_committed = with_consistent_physical_sqlite_reader(&path, |physical| {
            physical.matches_cached_state(&runtime, &repo, "app.sqlite", &committed)
        })
        .unwrap();
        assert!(matches_committed);

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 48",
                [vec![0x5A_u8; 3_000]],
            )
            .unwrap();
        let expected = runtime.snapshot_reader(committed.snapshot.to_snapshot());
        let candidates = with_consistent_physical_sqlite_reader(&path, |physical| {
            physical.cached_changed_table_candidates(
                &runtime,
                &repo,
                "app.sqlite",
                &committed,
                &expected,
            )
        })
        .unwrap();

        assert_eq!(candidates, Some(BTreeSet::from(["records".to_string()])));
        let cache = SqlitePageHashCache::new(&repo, "app.sqlite");
        assert!(cache.probe_path_for_state(&committed).unwrap().is_file());
        WORKTREE_DIFF_PROBES
            .get_or_init(|| Mutex::new(VecDeque::new()))
            .lock()
            .clear();
        let matches_changed = with_consistent_physical_sqlite_reader(&path, |physical| {
            physical.matches_cached_state(&runtime, &repo, "app.sqlite", &committed)
        })
        .unwrap();
        assert!(!matches_changed);
    }

    #[test]
    fn cached_status_detects_external_writes_with_and_without_wal() {
        for journal in ["delete", "wal"] {
            let temp = tempfile::tempdir().unwrap();
            let repo = Repository::init(temp.path()).unwrap();
            let path = temp.path().join("app.sqlite");
            let connection = create_database(&path, journal);
            let runtime = test_runtime();
            let expected = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();
            let matches = || {
                physical_sqlite_file_matches_cached_state(
                    &runtime,
                    &repo,
                    "app.sqlite",
                    &path,
                    &expected,
                )
                .unwrap()
            };
            assert!(matches());
            assert!(matches());
            // Same-size external writes must invalidate a warm probe, including WAL-only writes.
            connection
                .execute(
                    "UPDATE records SET payload = ?1 WHERE id = 48",
                    [vec![0x5A_u8; 3_000]],
                )
                .unwrap();
            assert!(!matches());
            assert!(!matches());
        }
    }

    #[test]
    fn overflow_allocation_from_freelist_keeps_exact_table_candidates() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_freelist_database(&path);
        let runtime = test_runtime();
        let (baseline, _) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, None).unwrap();
        let cache = SqlitePageHashCache::new(&repo, "app.sqlite");
        let ownership = cache.load_ownership(&baseline).unwrap().unwrap();
        assert_eq!(ownership.table_for_page(1), None);
        assert!(cache.ownership_path_for_state(&baseline).unwrap().is_file());

        connection
            .execute(
                "UPDATE views SET layout_json = ?1 WHERE id = 'grid'",
                ["x".repeat(3_000)],
            )
            .unwrap();
        let overflow_pages: u32 = connection
            .query_row(
                "SELECT count(*) FROM dbstat WHERE name = 'views' AND pagetype = 'overflow'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(overflow_pages > 0);

        let expected = runtime.snapshot_reader(baseline.snapshot.to_snapshot());
        let candidates = with_consistent_physical_sqlite_reader(&path, |physical| {
            physical.cached_changed_table_candidates(
                &runtime,
                &repo,
                "app.sqlite",
                &baseline,
                &expected,
            )
        })
        .unwrap();
        assert_eq!(candidates, Some(BTreeSet::from(["views".to_string()])));
    }

    #[test]
    fn overflow_release_to_freelist_uses_baseline_page_ownership() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_freelist_database(&path);
        connection
            .execute(
                "UPDATE views SET layout_json = ?1 WHERE id = 'grid'",
                ["x".repeat(3_000)],
            )
            .unwrap();
        let runtime = test_runtime();
        let (baseline, _) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, None).unwrap();

        connection
            .execute("UPDATE views SET layout_json = '{}' WHERE id = 'grid'", [])
            .unwrap();
        let expected = runtime.snapshot_reader(baseline.snapshot.to_snapshot());
        let candidates = with_consistent_physical_sqlite_reader(&path, |physical| {
            physical.cached_changed_table_candidates(
                &runtime,
                &repo,
                "app.sqlite",
                &baseline,
                &expected,
            )
        })
        .unwrap();
        assert_eq!(candidates, Some(BTreeSet::from(["views".to_string()])));
    }

    #[test]
    fn bounded_consistent_reader_uses_the_live_rollback_journal_image() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "delete");

        let read_live_image =
            with_consistent_physical_sqlite_reader(
                &path,
                |reader| Ok(reader.snapshot_path == path),
            )
            .unwrap();

        assert!(read_live_image);
        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 1",
                [vec![0xC3_u8; 3_000]],
            )
            .expect("the bounded read lock must be released after the callback");
    }

    #[test]
    fn corrupted_page_hash_cache_falls_back_to_authoritative_comparison() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "delete");
        let runtime = test_runtime();
        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 32",
                [vec![0xA5_u8; 3_000]],
            )
            .unwrap();
        let (first, _) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, Some(&initial))
                .unwrap();
        let cache = SqlitePageHashCache::new(&repo, "app.sqlite");
        std::fs::write(cache.path_for_state(&first).unwrap(), b"corrupted").unwrap();

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 48",
                [vec![0x5A_u8; 3_000]],
            )
            .unwrap();
        let (second, prepared) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, Some(&first))
                .unwrap();
        assert!(!prepared.page_hash_cache_hit());
        assert_ne!(second.snapshot, first.snapshot);
    }

    #[test]
    fn cached_wal_stage_retains_the_online_backup_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "wal");
        let runtime = test_runtime();
        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();

        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 32",
                [vec![0xA5_u8; 3_000]],
            )
            .unwrap();
        let (first, _) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, Some(&initial))
                .unwrap();
        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 48",
                [vec![0x5A_u8; 3_000]],
            )
            .unwrap();
        let (second, prepared) =
            prepare_with_forced_page_cache(&runtime, &repo, "app.sqlite", &path, Some(&first))
                .unwrap();

        assert!(prepared.page_hash_cache_hit());
        assert!(prepared.physical.is_none());
        assert!(prepared.prepared_table_candidates.is_some());
        assert_ne!(second.snapshot, first.snapshot);
    }

    #[test]
    fn wal_overlay_matches_online_backup_and_releases_lock_after_stage() {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("wal_overlay.sqlite");
        let connection = create_database(&path, "wal");
        connection
            .execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        let runtime = test_runtime();
        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();

        // Grow DB with committed WAL frames
        connection
            .execute(
                "INSERT INTO records (id, payload) VALUES (9999, ?1)",
                [vec![0xAB_u8; 3_000]],
            )
            .unwrap();
        // Verify overlay matches online backup on every single page
        let backup = PhysicalSqliteReader::open(&path).unwrap();
        let locked = LockedPhysicalSqliteReader::open(&path)
            .unwrap()
            .expect("WAL overlay should open under shared read lock");
        assert_eq!(locked.physical.page_count(), backup.page_count());
        for p in 1..=backup.page_count().to_u32() {
            let pidx = PageIdx::try_from(p).unwrap();
            assert!(
                sqlite_page_bytes_equal(
                    p,
                    locked.physical.read_page(pidx).unwrap().as_ref(),
                    backup.read_page(pidx).unwrap().as_ref(),
                ),
                "page {p} mismatch between WAL overlay and online backup"
            );
        }
        drop(locked);

        // Staging must succeed via overlay and release its read lock immediately
        let (staged, prepared) = prepare_cached_physical_sqlite_file_state(
            &runtime,
            &repo,
            "wal_overlay.sqlite",
            &path,
            Some(&initial),
        )
        .unwrap();
        assert!(prepared.physical.is_none());
        assert_ne!(staged.snapshot, initial.snapshot);

        // Subsequent write on live connection must not be blocked
        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 9999",
                [vec![0xCD_u8; 3_000]],
            )
            .expect("WAL stage must release read lock immediately");
    }

    #[test]
    fn wal_import_reads_committed_state_without_checkpointing_source() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "wal");
        let wal_path = PathBuf::from(format!("{}-wal", path.display()));
        assert!(wal_path.exists());
        let runtime = test_runtime();

        let initial = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();
        connection
            .execute(
                "UPDATE records SET payload = ?1 WHERE id = 17",
                [vec![0x5A_u8; 3_000]],
            )
            .unwrap();
        let updated = import_physical_sqlite_file_state(&runtime, &path, Some(&initial)).unwrap();
        assert!(
            wal_path.exists(),
            "import must not checkpoint or remove the source WAL"
        );

        let materialized = temp.path().join("materialized.sqlite");
        write_repo_file_state_to_path(&runtime, &updated, &materialized).unwrap();
        let restored =
            Connection::open_with_flags(&materialized, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let payload: Vec<u8> = restored
            .query_row("SELECT payload FROM records WHERE id = 17", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(payload, vec![0x5A_u8; 3_000]);
    }

    #[test]
    fn materialization_refuses_a_live_writer_and_cleans_stale_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app.sqlite");
        let connection = create_database(&path, "wal");
        let runtime = test_runtime();
        let state = import_physical_sqlite_file_state(&runtime, &path, None).unwrap();

        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        let error = write_repo_file_state_to_path(&runtime, &state, &path).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("while another transaction is active"),
            "{error}"
        );
        connection.execute_batch("ROLLBACK").unwrap();
        drop(connection);

        write_repo_file_state_to_path(&runtime, &state, &path).unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!PathBuf::from(format!("{}{}", path.display(), suffix)).exists());
        }
        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    }

    #[test]
    fn replacement_guard_blocks_new_writers_until_it_is_dropped() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app.sqlite");
        drop(create_database(&path, "delete"));

        let guard = prepare_sqlite_path_for_replacement(&path).unwrap();
        let contender = Connection::open(&path).unwrap();
        contender.busy_timeout(Duration::ZERO).unwrap();
        let error = contender.execute_batch("BEGIN IMMEDIATE").unwrap_err();
        assert!(matches!(
            error,
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code: ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked,
                    ..
                },
                _
            )
        ));

        drop(guard);
        contender
            .execute_batch("BEGIN IMMEDIATE; ROLLBACK")
            .unwrap();
    }

    #[test]
    fn incremental_fast_forward_checkout_matches_full_materialization_and_records_probe() {
        let temp = tempfile::tempdir().unwrap();
        let desktop_dir = temp.path().join("desktop");
        let phone_dir = temp.path().join("phone");
        let remote_dir = temp.path().join("remote");
        std::fs::create_dir_all(&desktop_dir).unwrap();
        std::fs::create_dir_all(&phone_dir).unwrap();
        std::fs::create_dir_all(&remote_dir).unwrap();
        let remote_url = format!("file://{}", remote_dir.to_string_lossy());

        let db_name = "data.eidos";
        let desktop_db = desktop_dir.join(db_name);
        let connection = create_database(&desktop_db, "delete");
        drop(connection);

        let desktop = Repository::init(&desktop_dir).unwrap();
        desktop
            .remote_add(
                "origin",
                RemoteConfig::Fs {
                    root: remote_dir.to_string_lossy().into_owned(),
                },
            )
            .unwrap();
        let desktop_runtime = test_runtime();
        let phone_runtime = test_runtime();

        let mut desktop_file = RepositorySessionContext::new(
            desktop_runtime.clone(),
            desktop_dir
                .join("__control.sqlite")
                .to_string_lossy()
                .into_owned(),
            None,
            Some(desktop.clone()),
            Arc::new(crate::session::RepoRuntimeRegistry::new(
                desktop_runtime.clone(),
            )),
            None,
        )
        .unwrap();
        run_repo_add(
            &desktop_runtime,
            &mut desktop_file,
            &RepoAddSpec {
                all: true,
                path: None,
                force: false,
                expected_head: None,
                kind: None,
                with_status: false,
            },
        )
        .unwrap();
        run_repo_commit(&desktop_runtime, &mut desktop_file, "initial".into()).unwrap();
        super::repo_sync::run_repo_push(
            &desktop_runtime,
            &desktop,
            Some("origin".into()),
            Some("main".into()),
            None,
            false,
            false,
        )
        .unwrap();

        let phone = Repository::init(&phone_dir).unwrap();
        phone
            .remote_add(
                "origin",
                RemoteConfig::Fs {
                    root: remote_dir.to_string_lossy().into_owned(),
                },
            )
            .unwrap();
        let phone_db = phone.worktree().join(db_name);
        let mut phone_file = RepositorySessionContext::new(
            phone_runtime.clone(),
            phone_dir
                .join("__control.sqlite")
                .to_string_lossy()
                .into_owned(),
            None,
            Some(phone.clone()),
            Arc::new(crate::session::RepoRuntimeRegistry::new(
                phone_runtime.clone(),
            )),
            None,
        )
        .unwrap();
        super::repo_sync::run_repo_pull(
            &phone_runtime,
            &mut phone_file,
            Some("origin".into()),
            Some("main".into()),
            None,
            false,
        )
        .unwrap();
        let _ = remote_url;

        // Round 1: single-row edit on desktop
        let conn = Connection::open(&desktop_db).unwrap();
        conn.execute(
            "UPDATE records SET payload = ?1 WHERE id = 25",
            [vec![0x7B_u8; 3_000]],
        )
        .unwrap();
        drop(conn);
        run_repo_add(
            &desktop_runtime,
            &mut desktop_file,
            &RepoAddSpec {
                all: true,
                path: None,
                force: false,
                expected_head: None,
                kind: None,
                with_status: false,
            },
        )
        .unwrap();
        run_repo_commit(&desktop_runtime, &mut desktop_file, "edit row 25".into()).unwrap();

        // Round 2: grow database on desktop
        let conn = Connection::open(&desktop_db).unwrap();
        for extra in 5000..5200 {
            conn.execute(
                "INSERT INTO records(id, payload) VALUES (?1, ?2)",
                rusqlite::params![extra, vec![0x3C_u8; 3_000]],
            )
            .unwrap();
        }
        drop(conn);
        run_repo_add(
            &desktop_runtime,
            &mut desktop_file,
            &RepoAddSpec {
                all: true,
                path: None,
                force: false,
                expected_head: None,
                kind: None,
                with_status: false,
            },
        )
        .unwrap();
        run_repo_commit(&desktop_runtime, &mut desktop_file, "grow rows".into()).unwrap();
        super::repo_sync::run_repo_push(
            &desktop_runtime,
            &desktop,
            Some("origin".into()),
            Some("main".into()),
            None,
            false,
            false,
        )
        .unwrap();

        // Phone fetches then fast-forward merges using clean incremental checkout
        phone.fetch("origin", "main").unwrap();
        let outcome =
            super::repo_merge::run_repo_merge(&phone_runtime, &mut phone_file, "origin/main")
                .unwrap();
        assert!(matches!(outcome.outcome, MergeOutcome::FastForward { .. }));

        // Verify byte-for-byte equivalence against full volume rewrite
        let expected_path = temp.path().join("full.sqlite");
        let target_state = phone.head_file(&phone_db).unwrap().unwrap();
        super::repo_checkout::write_repo_file_state_to_path(
            &phone_runtime,
            &target_state,
            &expected_path,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&phone_db).unwrap(),
            std::fs::read(&expected_path).unwrap()
        );

        // Verify WorktreeDiffProbe was recorded synchronously on checkout where supported
        let probe_cache = SqlitePageHashCache::new(&phone, db_name);
        let identity =
            worktree_diff_probe_identity(&phone_db, &probe_cache, &target_state).unwrap();
        #[cfg(not(target_os = "windows"))]
        {
            assert!(load_worktree_diff_probe(&identity).is_some_and(|probe| probe.matches));
            assert!(
                probe_cache
                    .load_probe(&target_state, &identity.fingerprint)
                    .unwrap()
                    .is_some_and(|probe| probe.matches)
            );
        }
        #[cfg(target_os = "windows")]
        {
            assert!(load_worktree_diff_probe(&identity).is_none());
            assert!(
                probe_cache
                    .load_probe(&target_state, &identity.fingerprint)
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            physical_sqlite_file_matches_cached_state(
                &phone_runtime,
                &phone,
                db_name,
                &phone_db,
                &target_state,
            )
            .unwrap()
        );

        // Round 3: shrink database via delete + VACUUM
        let conn = Connection::open(&desktop_db).unwrap();
        conn.execute("DELETE FROM records WHERE id >= 100", [])
            .unwrap();
        conn.execute_batch("VACUUM").unwrap();
        drop(conn);
        run_repo_add(
            &desktop_runtime,
            &mut desktop_file,
            &RepoAddSpec {
                all: true,
                path: None,
                force: false,
                expected_head: None,
                kind: None,
                with_status: false,
            },
        )
        .unwrap();
        run_repo_commit(&desktop_runtime, &mut desktop_file, "shrink vacuum".into()).unwrap();
        super::repo_sync::run_repo_push(
            &desktop_runtime,
            &desktop,
            Some("origin".into()),
            Some("main".into()),
            None,
            false,
            false,
        )
        .unwrap();

        phone.fetch("origin", "main").unwrap();
        let shrink_outcome =
            super::repo_merge::run_repo_merge(&phone_runtime, &mut phone_file, "origin/main")
                .unwrap();
        assert!(matches!(
            shrink_outcome.outcome,
            MergeOutcome::FastForward { .. }
        ));
        let shrink_expected = temp.path().join("full-shrink.sqlite");
        let shrink_state = phone.head_file(&phone_db).unwrap().unwrap();
        super::repo_checkout::write_repo_file_state_to_path(
            &phone_runtime,
            &shrink_state,
            &shrink_expected,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&phone_db).unwrap(),
            std::fs::read(&shrink_expected).unwrap()
        );
    }

    #[test]
    fn incremental_checkout_verifies_backup_and_rejects_equal_length_external_edits() {
        let temp = tempfile::tempdir().unwrap();
        let desktop_dir = temp.path().join("desktop");
        let phone_dir = temp.path().join("phone");
        let remote_dir = temp.path().join("remote");
        std::fs::create_dir_all(&desktop_dir).unwrap();
        std::fs::create_dir_all(&phone_dir).unwrap();
        std::fs::create_dir_all(&remote_dir).unwrap();

        let db_name = "large.eidos";
        let desktop_db = desktop_dir.join(db_name);
        let conn = Connection::open(&desktop_db).unwrap();
        conn.pragma_update(None, "page_size", 4096).unwrap();
        conn.pragma_update(None, "journal_mode", "delete").unwrap();
        conn.execute(
            "CREATE TABLE records(id INTEGER PRIMARY KEY, payload BLOB NOT NULL)",
            [],
        )
        .unwrap();
        // Exceed MIN_PAGE_HASH_CACHE_FILE_BYTES (2 MiB) so checkout writes the exact page index.
        for row in 0..900 {
            conn.execute(
                "INSERT INTO records(id, payload) VALUES (?1, ?2)",
                rusqlite::params![row, vec![0x41_u8; 3_000]],
            )
            .unwrap();
        }
        drop(conn);
        assert!(std::fs::metadata(&desktop_db).unwrap().len() >= MIN_PAGE_HASH_CACHE_FILE_BYTES);

        let desktop = Repository::init(&desktop_dir).unwrap();
        desktop
            .remote_add(
                "origin",
                RemoteConfig::Fs {
                    root: remote_dir.to_string_lossy().into_owned(),
                },
            )
            .unwrap();
        let desktop_runtime = test_runtime();
        let phone_runtime = test_runtime();
        let mut desktop_file = RepositorySessionContext::new(
            desktop_runtime.clone(),
            desktop_dir
                .join("__control.sqlite")
                .to_string_lossy()
                .into_owned(),
            None,
            Some(desktop.clone()),
            Arc::new(crate::session::RepoRuntimeRegistry::new(
                desktop_runtime.clone(),
            )),
            None,
        )
        .unwrap();
        run_repo_add(
            &desktop_runtime,
            &mut desktop_file,
            &RepoAddSpec {
                all: true,
                path: None,
                force: false,
                expected_head: None,
                kind: None,
                with_status: false,
            },
        )
        .unwrap();
        run_repo_commit(&desktop_runtime, &mut desktop_file, "initial large".into()).unwrap();
        super::repo_sync::run_repo_push(
            &desktop_runtime,
            &desktop,
            Some("origin".into()),
            Some("main".into()),
            None,
            false,
            false,
        )
        .unwrap();

        let phone = Repository::init(&phone_dir).unwrap();
        phone
            .remote_add(
                "origin",
                RemoteConfig::Fs {
                    root: remote_dir.to_string_lossy().into_owned(),
                },
            )
            .unwrap();
        let phone_db = phone.worktree().join(db_name);
        let mut phone_file = RepositorySessionContext::new(
            phone_runtime.clone(),
            phone_dir
                .join("__control.sqlite")
                .to_string_lossy()
                .into_owned(),
            None,
            Some(phone.clone()),
            Arc::new(crate::session::RepoRuntimeRegistry::new(
                phone_runtime.clone(),
            )),
            None,
        )
        .unwrap();
        super::repo_sync::run_repo_pull(
            &phone_runtime,
            &mut phone_file,
            Some("origin".into()),
            Some("main".into()),
            None,
            false,
        )
        .unwrap();

        let v1_state = phone.head_file(&phone_db).unwrap().unwrap();
        let phone_key = phone.file_key(&phone_db).unwrap();
        assert!(sqlite_page_index_available(&phone, &phone_key, &v1_state).unwrap());

        // Single-row update on desktop -> v2.
        let conn = Connection::open(&desktop_db).unwrap();
        conn.execute(
            "UPDATE records SET payload = ?1 WHERE id = 10",
            [vec![0x5A_u8; 3_000]],
        )
        .unwrap();
        drop(conn);
        run_repo_add(
            &desktop_runtime,
            &mut desktop_file,
            &RepoAddSpec {
                all: true,
                path: None,
                force: false,
                expected_head: None,
                kind: None,
                with_status: false,
            },
        )
        .unwrap();
        run_repo_commit(&desktop_runtime, &mut desktop_file, "edit row 10".into()).unwrap();
        super::repo_sync::run_repo_push(
            &desktop_runtime,
            &desktop,
            Some("origin".into()),
            Some("main".into()),
            None,
            false,
            false,
        )
        .unwrap();

        phone.fetch("origin", "main").unwrap();
        let outcome =
            super::repo_merge::run_repo_merge(&phone_runtime, &mut phone_file, "origin/main")
                .unwrap();
        assert!(matches!(outcome.outcome, MergeOutcome::FastForward { .. }));
        let v2_state = phone.head_file(&phone_db).unwrap().unwrap();
        assert!(sqlite_page_index_available(&phone, &phone_key, &v2_state).unwrap());

        let expected_v2 = temp.path().join("expected-v2.sqlite");
        super::repo_checkout::write_repo_file_state_to_path(
            &phone_runtime,
            &v2_state,
            &expected_v2,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&phone_db).unwrap(),
            std::fs::read(&expected_v2).unwrap()
        );

        // Simulate an equal-length external edit slipping into the backup of v1 before patching
        // into v2: verify_and_load_indexed_state must detect it and refuse incremental patching.
        let backup = temp.path().join("tampered-v1.sqlite");
        super::repo_checkout::write_repo_file_state_to_path(&phone_runtime, &v1_state, &backup)
            .unwrap();
        let mut tampered_bytes = std::fs::read(&backup).unwrap();
        let flip_offset = tampered_bytes.len() - 128;
        tampered_bytes[flip_offset] ^= 0xFF;
        std::fs::write(&backup, &tampered_bytes).unwrap();
        assert!(
            verify_and_load_indexed_state(&phone, &phone_key, &backup, &v1_state)
                .unwrap()
                .is_none()
        );

        // Even after patching was rejected due to equal-length edit, clean status on phone_db is
        // accurate and modifying phone_db externally afterwards is immediately detected (P1 #2).
        assert!(
            physical_sqlite_file_matches_cached_state(
                &phone_runtime,
                &phone,
                &phone_key,
                &phone_db,
                &v2_state,
            )
            .unwrap()
        );
        let conn = Connection::open(&phone_db).unwrap();
        conn.execute(
            "UPDATE records SET payload = ?1 WHERE id = 200",
            [vec![0x6B_u8; 3_000]],
        )
        .unwrap();
        drop(conn);
        assert!(
            !physical_sqlite_file_matches_cached_state(
                &phone_runtime,
                &phone,
                &phone_key,
                &phone_db,
                &v2_state,
            )
            .unwrap()
        );
    }

    #[test]
    fn checkout_probe_does_not_mask_post_replacement_external_edit() {
        let temp = tempfile::tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let db = repo_dir.join("data.eidos");
        let conn = create_database(&db, "delete");
        drop(conn);

        let repo = Repository::init(&repo_dir).unwrap();
        let runtime = test_runtime();
        let mut file = RepositorySessionContext::new(
            runtime.clone(),
            repo_dir
                .join("__control.sqlite")
                .to_string_lossy()
                .into_owned(),
            None,
            Some(repo.clone()),
            Arc::new(crate::session::RepoRuntimeRegistry::new(runtime.clone())),
            None,
        )
        .unwrap();
        run_repo_add(
            &runtime,
            &mut file,
            &RepoAddSpec {
                all: true,
                path: None,
                force: false,
                expected_head: None,
                kind: None,
                with_status: false,
            },
        )
        .unwrap();
        run_repo_commit(&runtime, &mut file, "v1".into()).unwrap();

        let work_db = repo.worktree().join("data.eidos");
        let key = repo.file_key(&work_db).unwrap();
        let v1_state = repo.head_file(&work_db).unwrap().unwrap();

        // Record a verified fingerprint for v1 before any external modification occurs.
        let clean_fingerprint = worktree_file_fingerprint(&std::fs::metadata(&work_db).unwrap());

        // Now perform an external write on disk before calling record_verified_worktree_diff_probe
        // (simulating an external writer modifying the file during late checkout steps).
        let conn = Connection::open(&work_db).unwrap();
        conn.execute(
            "UPDATE records SET payload = ?1 WHERE id = 1",
            [vec![0x99_u8; 3_000]],
        )
        .unwrap();
        drop(conn);

        record_verified_worktree_diff_probe(&repo, &key, &work_db, &v1_state, clean_fingerprint);
        assert!(
            !physical_sqlite_file_matches_cached_state(&runtime, &repo, &key, &work_db, &v1_state,)
                .unwrap()
        );
    }

    #[test]
    fn merge_aborts_and_preserves_external_sqlite_edit_after_clean_status_check() {
        const WRITER_PATH: &str = "GRAFT_TEST_POST_RECHECK_WRITER_PATH";
        if let Some(path) = std::env::var_os(WRITER_PATH) {
            let writer = Connection::open(path).unwrap();
            writer.busy_timeout(Duration::ZERO).unwrap();
            let err = writer
                .execute(
                    "UPDATE records SET payload = ?1 WHERE id = 15",
                    [vec![0x77_u8; 3_000]],
                )
                .unwrap_err();
            assert_eq!(err.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
            return;
        }
        for use_large_indexed_db in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let desktop_dir = temp.path().join("desktop");
            let phone_dir = temp.path().join("phone");
            let remote_dir = temp.path().join("remote");
            std::fs::create_dir_all(&desktop_dir).unwrap();
            std::fs::create_dir_all(&phone_dir).unwrap();
            std::fs::create_dir_all(&remote_dir).unwrap();

            let db_name = "data.eidos";
            let desktop_db = desktop_dir.join(db_name);
            let conn = Connection::open(&desktop_db).unwrap();
            conn.pragma_update(None, "page_size", 4096).unwrap();
            conn.pragma_update(None, "journal_mode", "delete").unwrap();
            conn.execute(
                "CREATE TABLE records(id INTEGER PRIMARY KEY, payload BLOB NOT NULL)",
                [],
            )
            .unwrap();
            let row_count = if use_large_indexed_db { 900 } else { 20 };
            for row in 0..row_count {
                conn.execute(
                    "INSERT INTO records(id, payload) VALUES (?1, ?2)",
                    rusqlite::params![row, vec![0x41_u8; 3_000]],
                )
                .unwrap();
            }
            drop(conn);

            let desktop = Repository::init(&desktop_dir).unwrap();
            desktop
                .remote_add(
                    "origin",
                    RemoteConfig::Fs {
                        root: remote_dir.to_string_lossy().into_owned(),
                    },
                )
                .unwrap();
            let desktop_runtime = test_runtime();
            let phone_runtime = test_runtime();
            let mut desktop_file = RepositorySessionContext::new(
                desktop_runtime.clone(),
                desktop_dir
                    .join("__control.sqlite")
                    .to_string_lossy()
                    .into_owned(),
                None,
                Some(desktop.clone()),
                Arc::new(crate::session::RepoRuntimeRegistry::new(
                    desktop_runtime.clone(),
                )),
                None,
            )
            .unwrap();
            run_repo_add(
                &desktop_runtime,
                &mut desktop_file,
                &RepoAddSpec {
                    all: true,
                    path: None,
                    force: false,
                    expected_head: None,
                    kind: None,
                    with_status: false,
                },
            )
            .unwrap();
            run_repo_commit(&desktop_runtime, &mut desktop_file, "v1".into()).unwrap();
            super::repo_sync::run_repo_push(
                &desktop_runtime,
                &desktop,
                Some("origin".into()),
                Some("main".into()),
                None,
                false,
                false,
            )
            .unwrap();

            let phone = Repository::init(&phone_dir).unwrap();
            phone
                .remote_add(
                    "origin",
                    RemoteConfig::Fs {
                        root: remote_dir.to_string_lossy().into_owned(),
                    },
                )
                .unwrap();
            let phone_db = phone.worktree().join(db_name);
            let mut phone_file = RepositorySessionContext::new(
                phone_runtime.clone(),
                phone_dir
                    .join("__control.sqlite")
                    .to_string_lossy()
                    .into_owned(),
                None,
                Some(phone.clone()),
                Arc::new(crate::session::RepoRuntimeRegistry::new(
                    phone_runtime.clone(),
                )),
                None,
            )
            .unwrap();
            super::repo_sync::run_repo_pull(
                &phone_runtime,
                &mut phone_file,
                Some("origin".into()),
                Some("main".into()),
                None,
                false,
            )
            .unwrap();

            // Advance desktop to v2 and fetch onto phone.
            let conn = Connection::open(&desktop_db).unwrap();
            conn.execute(
                "UPDATE records SET payload = ?1 WHERE id = 2",
                [vec![0x52_u8; 3_000]],
            )
            .unwrap();
            drop(conn);
            run_repo_add(
                &desktop_runtime,
                &mut desktop_file,
                &RepoAddSpec {
                    all: true,
                    path: None,
                    force: false,
                    expected_head: None,
                    kind: None,
                    with_status: false,
                },
            )
            .unwrap();
            run_repo_commit(&desktop_runtime, &mut desktop_file, "v2".into()).unwrap();
            super::repo_sync::run_repo_push(
                &desktop_runtime,
                &desktop,
                Some("origin".into()),
                Some("main".into()),
                None,
                false,
                false,
            )
            .unwrap();
            phone.fetch("origin", "main").unwrap();

            let phone_v1_head = repo_head_and_branch(&phone).unwrap().0;
            let phone_v1_index = phone.index_files().unwrap();
            let race_db = phone_db.clone();
            super::repo_merge::set_before_merge_preflight_hook(move || {
                // Inject an equal-length external SQLite edit after repo_status_for_file returns
                // clean and before preflight_workspace_checkout acquires its exclusive lock.
                let conn = Connection::open(&race_db).unwrap();
                conn.execute(
                    "UPDATE records SET payload = ?1 WHERE id = 15",
                    [vec![0x77_u8; 3_000]],
                )
                .unwrap();
            });

            let err =
                super::repo_merge::run_repo_merge(&phone_runtime, &mut phone_file, "origin/main")
                    .unwrap_err();
            assert!(err.to_string().contains("staged or unstaged changes"));
            assert_eq!(repo_head_and_branch(&phone).unwrap().0, phone_v1_head);
            assert_eq!(phone.index_files().unwrap(), phone_v1_index);

            let verify_conn = Connection::open(&phone_db).unwrap();
            let preserved: Vec<u8> = verify_conn
                .query_row("SELECT payload FROM records WHERE id = 15", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(preserved, vec![0x77_u8; 3_000]);
            verify_conn
                .execute(
                    "UPDATE records SET payload = ?1 WHERE id = 15",
                    [vec![0x41_u8; 3_000]],
                )
                .unwrap();
            drop(verify_conn);

            // A separate process exercises the OS lock independently of SQLite's process-local
            // lock bookkeeping. Run the same writer after verification, just before HEAD moves.
            let race_db = phone_db.clone();
            let test_name = std::thread::current().name().unwrap().to_owned();
            super::repo_merge::AFTER_MERGE_RECHECK_HOOK.set(Some(Box::new(move || {
                let result = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &test_name])
                    .env(WRITER_PATH, race_db)
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&result.stdout);
                assert!(
                    result.status.success() && stdout.contains("1 passed"),
                    "{stdout}"
                );
            })));
            super::repo_merge::run_repo_merge(&phone_runtime, &mut phone_file, "origin/main")
                .unwrap();
            let conn = Connection::open(&phone_db).unwrap();
            for (id, expected) in [(2, 0x52_u8), (15, 0x41)] {
                let payload: Vec<u8> = conn
                    .query_row("SELECT payload FROM records WHERE id = ?1", [id], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(payload, vec![expected; 3_000]);
            }
        }
    }
}
