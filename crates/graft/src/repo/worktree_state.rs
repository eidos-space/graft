use super::*;

const COMMIT_TREE_CACHE_MAX_ENTRIES: usize = 16;

type CachedCommitTreeState = Arc<(
    BTreeMap<String, CommitFileState>,
    BTreeMap<String, CommitArtifactState>,
)>;
type CachedTreeObject = Arc<object::TreeObject>;
type RepoStateMaps = (
    BTreeMap<String, CommitFileState>,
    BTreeMap<String, CommitArtifactState>,
);
type RevisionStates = (
    String,
    BTreeMap<String, CommitFileState>,
    BTreeMap<String, CommitArtifactState>,
);
type RevisionStatePair = (RevisionStates, RevisionStates);

static COMMIT_TREE_CACHE: OnceLock<Mutex<HashMap<(PathBuf, String), CachedCommitTreeState>>> =
    OnceLock::new();
static TREE_OBJECT_CACHE: OnceLock<Mutex<HashMap<(PathBuf, String), CachedTreeObject>>> =
    OnceLock::new();

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WorktreeKindFingerprint {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

#[cfg(unix)]
fn worktree_kind_fingerprint(metadata: &fs::Metadata) -> WorktreeKindFingerprint {
    WorktreeKindFingerprint {
        dev: metadata.dev(),
        ino: metadata.ino(),
        len: metadata.len(),
        mtime_sec: metadata.mtime(),
        mtime_nsec: metadata.mtime_nsec(),
        ctime_sec: metadata.ctime(),
        ctime_nsec: metadata.ctime_nsec(),
    }
}

#[cfg(unix)]
static WORKTREE_SQLITE_KIND_CACHE: OnceLock<
    Mutex<HashMap<PathBuf, (WorktreeKindFingerprint, bool)>>,
> = OnceLock::new();

#[cfg(unix)]
fn cached_is_sqlite_database_file(path: &Path, metadata: &fs::Metadata) -> Result<bool> {
    const MAX_ENTRIES: usize = 200_000;
    let fp = worktree_kind_fingerprint(metadata);
    let cache = WORKTREE_SQLITE_KIND_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&(cached_fp, is_sqlite)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(path)
        && cached_fp == fp
    {
        return Ok(is_sqlite);
    }
    let is_sqlite = is_sqlite_database_file(path)?;
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= MAX_ENTRIES {
        guard.clear();
    }
    guard.insert(path.to_path_buf(), (fp, is_sqlite));
    Ok(is_sqlite)
}

#[cfg(not(unix))]
fn cached_is_sqlite_database_file(path: &Path, _metadata: &fs::Metadata) -> Result<bool> {
    is_sqlite_database_file(path)
}

#[derive(Debug, Clone, Copy)]
struct ScannedWorktreePath {
    is_sqlite: bool,
    size: u64,
}

impl Repository {
    pub fn mark_dirty_path(&self, path: impl AsRef<Path>) -> Result<()> {
        let key = self.file_key(path)?;
        self.mark_dirty_key(key)
    }

    pub fn mark_dirty_key(&self, key: impl Into<String>) -> Result<()> {
        let key = key.into();
        self.update_worktree_state_keys(&[], &[key.as_str()], &[])
    }

    pub fn mark_deleted_path(&self, path: impl AsRef<Path>) -> Result<()> {
        let key = self.file_key(path)?;
        self.mark_deleted_key(key)
    }

    pub fn mark_deleted_key(&self, key: impl Into<String>) -> Result<()> {
        let key = key.into();
        self.update_worktree_state_keys(&[], &[], &[key.as_str()])
    }

    pub fn clear_dirty_path(&self, path: impl AsRef<Path>) -> Result<()> {
        let key = self.file_key(path)?;
        self.clear_dirty_key(&key)
    }

    pub fn clear_dirty_key(&self, key: &str) -> Result<()> {
        self.clear_dirty_keys(std::iter::once(key))
    }

    pub fn clear_dirty_keys<'a>(&self, keys: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let clear: Vec<&str> = keys.into_iter().collect();
        self.update_worktree_state_keys(&clear, &[], &[])
    }

    pub fn update_worktree_state_keys(
        &self,
        clear: &[&str],
        mark_dirty: &[&str],
        mark_deleted: &[&str],
    ) -> Result<()> {
        if clear.is_empty() && mark_dirty.is_empty() && mark_deleted.is_empty() {
            return Ok(());
        }
        let clear = clear
            .iter()
            .map(|k| normalize_repo_path_key(k))
            .collect::<Result<BTreeSet<_>>>()?;
        let mark_dirty = mark_dirty
            .iter()
            .map(|k| normalize_repo_path_key(k))
            .collect::<Result<BTreeSet<_>>>()?;
        let mark_deleted = mark_deleted
            .iter()
            .map(|k| normalize_repo_path_key(k))
            .collect::<Result<BTreeSet<_>>>()?;
        let mut state = self.read_worktree_state()?;
        let mut dirty: BTreeSet<String> = state.dirty.into_iter().collect();
        let mut deleted: BTreeSet<String> = state.deleted.into_iter().collect();
        for key in &clear {
            dirty.remove(key);
            deleted.remove(key);
        }
        for key in &mark_dirty {
            deleted.remove(key);
            dirty.insert(key.clone());
        }
        for key in &mark_deleted {
            dirty.remove(key);
            deleted.insert(key.clone());
        }
        state.dirty = dirty.into_iter().collect();
        state.deleted = deleted.into_iter().collect();
        self.write_worktree_state(&state)
    }

    pub fn clear_dirty(&self) -> Result<()> {
        #[cfg(unix)]
        let _mutation = self.mutation_guard()?;
        let path = self.worktree_state_path();
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub fn dirty_paths(&self) -> Result<Vec<String>> {
        let state = self.read_worktree_state()?;
        let mut paths = state.dirty.into_iter().collect::<BTreeSet<_>>();
        paths.extend(state.deleted);
        Ok(paths.into_iter().collect())
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty_paths()
            .map(|paths| !paths.is_empty())
            .unwrap_or(false)
    }

    pub fn has_staged_changes(&self) -> Result<bool> {
        Ok(self.read_index()?.has_staged_changes())
    }

    pub fn has_work_in_progress(&self) -> Result<bool> {
        let index = self.read_index()?;
        Ok(!self.dirty_paths()?.is_empty()
            || index.has_staged_changes()
            || index.has_conflicts()
            || self.merge_head()?.is_some())
    }

    pub fn discard_work_in_progress(&self) -> Result<()> {
        self.clear_index()?;
        self.clear_dirty()?;
        self.clear_merge_state()
    }

    pub fn head_file(&self, path: impl AsRef<Path>) -> Result<Option<CommitFileState>> {
        let key = self.file_key(path)?;
        Ok(match self.head_path_state(&key)? {
            Some(RepoTrackedPathState::File(state)) => Some(state),
            Some(RepoTrackedPathState::Artifact(_)) | None => None,
        })
    }

    pub fn head_artifact(&self, path: impl AsRef<Path>) -> Result<Option<CommitArtifactState>> {
        let key = self.file_key(path)?;
        Ok(match self.head_path_state(&key)? {
            Some(RepoTrackedPathState::Artifact(state)) => Some(state),
            Some(RepoTrackedPathState::File(_)) | None => None,
        })
    }

    pub fn index_file(&self, path: impl AsRef<Path>) -> Result<Option<CommitFileState>> {
        let key = self.file_key(path)?;
        Ok(match self.index_path_state(&key)? {
            Some(RepoTrackedPathState::File(state)) => Some(state),
            Some(RepoTrackedPathState::Artifact(_)) | None => None,
        })
    }

    pub fn index_artifact(&self, path: impl AsRef<Path>) -> Result<Option<CommitArtifactState>> {
        let key = self.file_key(path)?;
        Ok(match self.index_path_state(&key)? {
            Some(RepoTrackedPathState::Artifact(state)) => Some(state),
            Some(RepoTrackedPathState::File(_)) | None => None,
        })
    }

    pub fn index_has_entry(&self, path: impl AsRef<Path>) -> Result<bool> {
        let key = self.file_key(path)?;
        self.index_has_key(key)
    }

    pub fn index_has_key(&self, key: impl Into<String>) -> Result<bool> {
        let key = normalize_repo_path_key(&key.into())?;
        Ok(self
            .read_index()?
            .stage0_entries()
            .any(|entry| entry.path == key))
    }

    pub fn restore_index_path_from_head(&self, path: impl AsRef<Path>) -> Result<String> {
        let key = self.file_key(path)?;
        self.restore_index_key_from_head(key)
    }

    pub fn restore_index_key_from_head(&self, key: impl Into<String>) -> Result<String> {
        let key = normalize_repo_path_key(&key.into())?;
        let mut index = self.read_index()?;
        if index.conflicted_paths().iter().any(|path| path == &key) {
            return Err(RepoErr::UnresolvedConflicts);
        }
        let had_index_entry = index.entries.iter().any(|entry| entry.path == key);
        let is_tracked_at_head =
            self.head_files()?.contains_key(&key) || self.head_artifacts()?.contains_key(&key);
        if !had_index_entry && !is_tracked_at_head {
            return Err(RepoErr::PathNotTracked(key));
        }
        index.remove_path(&key);
        self.write_index(&index)?;
        Ok(key)
    }

    pub fn restore_index_path_from_revision(
        &self,
        rev: &str,
        path: impl AsRef<Path>,
    ) -> Result<String> {
        let key = self.file_key(path)?;
        self.restore_index_key_from_revision(rev, key)
    }

    pub fn restore_index_key_from_revision(
        &self,
        rev: &str,
        key: impl Into<String>,
    ) -> Result<String> {
        let key = normalize_repo_path_key(&key.into())?;
        let target = self.resolve_revision(rev)?;
        let source_commit = self.read_commit(&target)?;
        let source_files = source_commit.files;
        let source_artifacts = source_commit.artifacts;
        let source_state = source_files.get(&key).cloned();
        let source_artifact = source_artifacts.get(&key).cloned();
        let head_files = self.head_files()?;
        let head_artifacts = self.head_artifacts()?;
        let head_state = head_files.get(&key);
        let head_artifact = head_artifacts.get(&key);
        let head_has_path = head_state.is_some() || head_artifact.is_some();
        let mut index = self.read_index()?;
        if index.conflicted_paths().iter().any(|path| path == &key) {
            return Err(RepoErr::UnresolvedConflicts);
        }
        let had_index_entry = index.entries.iter().any(|entry| entry.path == key);

        if source_state.is_none() && source_artifact.is_none() && !head_has_path && !had_index_entry
        {
            return Err(RepoErr::PathNotFoundInRevision { path: key, rev: rev.to_string() });
        }

        index.remove_path(&key);
        if source_state.as_ref() == head_state && source_artifact.as_ref() == head_artifact {
            // Resetting the index to HEAD is represented by the absence of an index entry.
        } else if let Some(file) = source_state {
            index.stage(self.index_entry_for_state(
                key.clone(),
                index::IndexStage::Normal,
                file,
            )?);
        } else if let Some(artifact) = source_artifact {
            index.stage(self.index_entry_for_artifact_state(
                key.clone(),
                index::IndexStage::Normal,
                artifact,
            ));
        } else if head_has_path {
            index.stage(index::IndexEntry {
                path: key.clone(),
                mode: None,
                oid: None,
                stage: index::IndexStage::Normal,
                file: None,
                artifact: None,
            });
        }
        self.write_index(&index)?;
        Ok(key)
    }

    pub fn file_from_revision(
        &self,
        rev: &str,
        path: impl AsRef<Path>,
    ) -> Result<Option<CommitFileState>> {
        let target = self.resolve_revision(rev)?;
        let key = self.file_key(path)?;
        Ok(match self.commit_path_state(&target, &key)? {
            Some(RepoTrackedPathState::File(state)) => Some(state),
            Some(RepoTrackedPathState::Artifact(_)) | None => None,
        })
    }

    pub fn artifact_from_revision(
        &self,
        rev: &str,
        path: impl AsRef<Path>,
    ) -> Result<Option<CommitArtifactState>> {
        let target = self.resolve_revision(rev)?;
        let key = self.file_key(path)?;
        Ok(match self.commit_path_state(&target, &key)? {
            Some(RepoTrackedPathState::Artifact(state)) => Some(state),
            Some(RepoTrackedPathState::File(_)) | None => None,
        })
    }

    pub fn materialize_artifact_state(
        &self,
        path: impl AsRef<Path>,
        state: &CommitArtifactState,
    ) -> Result<()> {
        let key = self.file_key(path)?;
        self.materialize_artifact_key(&key, state)
    }

    pub fn materialize_artifact_key(&self, key: &str, state: &CommitArtifactState) -> Result<()> {
        let path = self.worktree.join(key);
        let bytes = self.artifact_bytes(state)?;
        write_file_atomic(&path, &bytes)?;
        Ok(())
    }

    pub fn verify_artifact_state(&self, state: &CommitArtifactState) -> Result<()> {
        self.artifact_bytes(state).map(|_| ())
    }

    pub fn materialize_artifact_checkout(
        &self,
        artifacts: &BTreeMap<String, CommitArtifactState>,
        previous_artifacts: &BTreeMap<String, CommitArtifactState>,
        replacement_files: &BTreeMap<String, CommitFileState>,
    ) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        if artifacts.len() >= 16 {
            let mut parents = BTreeSet::new();
            for path in artifacts.keys() {
                if let Some(parent) = Path::new(path).parent()
                    && !parent.as_os_str().is_empty()
                {
                    parents.insert(parent);
                }
            }
            for parent in parents {
                fs::create_dir_all(self.worktree.join(parent))?;
            }
            let items: Vec<(&String, &CommitArtifactState)> = artifacts.iter().collect();
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(1, 8)
                .min(items.len());
            let chunk_size = items.len().div_ceil(workers);
            let cancel_ctx = CancellationContext::current();
            std::thread::scope(|scope| -> Result<()> {
                let handles: Vec<_> = items
                    .chunks(chunk_size)
                    .map(|chunk| {
                        let cancel_ctx = cancel_ctx.clone();
                        scope.spawn(move || -> Result<()> {
                            cancel_ctx.run(|| {
                                for &(path, state) in chunk {
                                    cancellation_checkpoint()?;
                                    self.materialize_artifact_key(path, state)?;
                                }
                                Ok(())
                            })
                        })
                    })
                    .collect();
                for handle in handles {
                    handle.join().expect("materialize worker panicked")?;
                }
                Ok(())
            })?;
        } else {
            for (path, state) in artifacts {
                self.materialize_artifact_key(path, state)?;
            }
        }
        #[cfg(target_arch = "wasm32")]
        for (path, state) in artifacts {
            self.materialize_artifact_key(path, state)?;
        }
        for path in previous_artifacts.keys() {
            if artifacts.contains_key(path) || replacement_files.contains_key(path) {
                continue;
            }
            let physical_path = self.worktree.join(path);
            if physical_path.is_file() {
                fs::remove_file(&physical_path)?;
                remove_empty_parent_dirs(physical_path.parent(), &self.worktree)?;
            }
        }
        Ok(())
    }

    pub fn artifact_path_matches_state(
        &self,
        path: impl AsRef<Path>,
        expected: &CommitArtifactState,
    ) -> Result<Option<bool>> {
        let key = self.file_key(path)?;
        artifact_file_matches(&self.worktree.join(key), expected)
    }

    pub fn file_key(&self, path: impl AsRef<Path>) -> Result<String> {
        let path = path.as_ref();
        // Merge and restore paths can have no physical parent after a local
        // directory deletion. Resolve the nearest existing ancestor without
        // creating directories, and still resolve symlinks before confinement.
        let mut ancestor = worktree_for_file(path);
        let mut missing = Vec::new();
        let parent = loop {
            match fs::symlink_metadata(ancestor) {
                Ok(_) => {
                    let mut canonical = fs::canonicalize(ancestor)?;
                    for component in missing.into_iter().rev() {
                        canonical.push(component);
                    }
                    break canonical;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let Some(component) = ancestor.file_name() else {
                        return Err(err.into());
                    };
                    missing.push(component.to_os_string());
                    let Some(parent) = ancestor.parent() else {
                        return Err(err.into());
                    };
                    ancestor = parent;
                }
                Err(err) => return Err(err.into()),
            }
        };
        let Some(file_name) = path.file_name() else {
            return Err(RepoErr::PathOutsideWorktree {
                path: path.to_path_buf(),
                worktree: self.worktree.clone(),
            });
        };
        let absolute = parent.join(file_name);
        let relative =
            absolute
                .strip_prefix(&self.worktree)
                .map_err(|_| RepoErr::PathOutsideWorktree {
                    path: absolute.clone(),
                    worktree: self.worktree.clone(),
                })?;
        let key = relative
            .to_str()
            .ok_or_else(|| RepoErr::NonUtf8Path(relative.to_path_buf()))?;
        normalize_repo_path_key(key)
    }

    pub fn is_ignored_worktree_path(&self, path: impl AsRef<Path>) -> Result<bool> {
        let path = path.as_ref();
        if self.is_internal_worktree_path(path) {
            return Ok(true);
        }
        let key = self.worktree_key_for_path(path)?;
        let is_dir = path.is_dir();
        self.ignore_rules()?.is_ignored(&key, is_dir)
    }

    pub fn ignore_matcher(&self) -> Result<RepoIgnoreMatcher> {
        Ok(self.ignore_rules()?.matcher())
    }

    pub fn is_internal_worktree_path(&self, path: impl AsRef<Path>) -> bool {
        let Ok(relative) = path.as_ref().strip_prefix(&self.worktree) else {
            return false;
        };
        if relative.as_os_str().is_empty() {
            return false;
        }
        if relative
            .components()
            .any(|component| component.as_os_str() == GRAFT_DIR)
        {
            return true;
        }

        // The browser build mounts an in-memory temporary filesystem at `/tmp`
        // alongside its OPFS worktree. It is process state, not repository data.
        #[cfg(all(target_arch = "wasm32", target_os = "emscripten"))]
        if self.worktree == Path::new("/")
            && relative
                .components()
                .next()
                .is_some_and(|root| root.as_os_str() == "tmp")
        {
            return true;
        }

        false
    }

    pub(super) fn worktree_key_for_path(&self, path: &Path) -> Result<String> {
        let relative =
            path.strip_prefix(&self.worktree)
                .map_err(|_| RepoErr::PathOutsideWorktree {
                    path: path.to_path_buf(),
                    worktree: self.worktree.clone(),
                })?;
        let key = relative
            .to_str()
            .ok_or_else(|| RepoErr::NonUtf8Path(relative.to_path_buf()))?;
        normalize_repo_path_key(key)
    }

    pub(super) fn ignore_rules(&self) -> Result<IgnoreRules> {
        IgnoreRules::load(&self.worktree)
    }

    pub(super) fn create_layout(&self) -> Result<()> {
        for dir in [
            DIR_REFS_HEADS,
            DIR_REFS_REMOTES,
            DIR_REFS_TAGS,
            DIR_OBJECTS,
            DIR_OBJECTS_PACK,
            DIR_STORE_FJALL,
            DIR_STORE_FILES,
            DIR_INDEX,
            DIR_LOCKS,
            DIR_TMP,
            DIR_CACHE_REMOTE_OBJECT_PACK_INDEXES,
            DIR_LOGS_REFS,
            DIR_LOGS_HEAD,
        ] {
            fs::create_dir_all(self.graft_dir.join(dir))?;
        }
        Ok(())
    }

    pub(super) fn ensure_supported_format(&self) -> Result<()> {
        let config = self.config()?;
        let actual = config.core.repository_format_version;
        if actual != REPOSITORY_FORMAT_VERSION {
            return Err(RepoErr::UnsupportedFormat {
                expected: REPOSITORY_FORMAT_VERSION,
                actual,
            });
        }
        let actual = config.extensions.object_format;
        if actual != OBJECT_FORMAT {
            return Err(RepoErr::UnsupportedObjectFormat { expected: OBJECT_FORMAT, actual });
        }
        Ok(())
    }

    pub(super) fn config_path(&self) -> PathBuf {
        self.graft_dir.join(CONFIG_FILE)
    }

    pub(super) fn head_path(&self) -> PathBuf {
        self.graft_dir.join(HEAD_FILE)
    }

    pub(super) fn current_head_for_reflog(&self) -> Result<Option<Head>> {
        if !self.head_path().is_file() {
            return Ok(None);
        }
        self.head().map(Some)
    }

    pub(super) fn head_reflog_target(&self, head: &Head) -> Result<Option<String>> {
        match head {
            Head::Branch { name } => self.read_branch_ref(name),
            Head::Detached { commit } => Ok(Some(commit.clone())),
        }
    }

    pub(super) fn merge_head_path(&self) -> PathBuf {
        self.graft_dir.join(MERGE_HEAD_FILE)
    }

    pub(super) fn orig_head_path(&self) -> PathBuf {
        self.graft_dir.join(ORIG_HEAD_FILE)
    }

    pub(super) fn worktree_state_path(&self) -> PathBuf {
        self.graft_dir.join(DIR_INDEX).join("worktree.toml")
    }

    pub(super) fn index_path(&self) -> PathBuf {
        self.graft_dir.join(DIR_INDEX).join("state.toml")
    }

    pub fn head_target(&self) -> Result<Option<String>> {
        match self.head()? {
            Head::Branch { name } => self.read_branch_ref(&name),
            Head::Detached { commit } => Ok(Some(commit)),
        }
    }

    pub(super) fn move_head_to(&self, id: &str, message: &str) -> Result<()> {
        match self.head()? {
            Head::Branch { name } => self.write_branch_ref(&name, id, message)?,
            Head::Detached { .. } => {
                self.write_head_with_message(&Head::Detached { commit: id.to_string() }, message)?
            }
        }
        Ok(())
    }

    pub(super) fn merge_head(&self) -> Result<Option<String>> {
        let path = self.merge_head_path();
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(path)?;
        let target = raw.trim();
        if target.is_empty() {
            return Ok(None);
        }
        Ok(Some(target.to_string()))
    }

    pub(super) fn orig_head(&self) -> Result<Option<String>> {
        let path = self.orig_head_path();
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(path)?;
        let target = raw.trim();
        if target.is_empty() {
            return Ok(None);
        }
        Ok(Some(target.to_string()))
    }

    pub(super) fn write_merge_state(&self, orig_head: &str, merge_head: &str) -> Result<()> {
        #[cfg(unix)]
        let _mutation = self.mutation_guard()?;
        fs::write(self.orig_head_path(), format!("{orig_head}\n"))?;
        fs::write(self.merge_head_path(), format!("{merge_head}\n"))?;
        Ok(())
    }

    pub(super) fn clear_merge_state(&self) -> Result<()> {
        #[cfg(unix)]
        let _mutation = self.mutation_guard()?;
        for path in [self.merge_head_path(), self.orig_head_path()] {
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }

    pub(super) fn commit_parents(&self) -> Result<Vec<String>> {
        let mut parents = Vec::new();
        if let Some(head) = self.head_target()? {
            parents.push(head);
        }
        if let Some(merge_head) = self.merge_head()?
            && !parents.iter().any(|parent| parent == &merge_head)
        {
            parents.push(merge_head);
        }
        Ok(parents)
    }

    pub(super) fn index_path_state(&self, key: &str) -> Result<Option<RepoTrackedPathState>> {
        let key = normalize_repo_path_key(key)?;
        let index = self.read_index()?;
        if index.has_conflicts() {
            return Err(RepoErr::UnresolvedConflicts);
        }
        if let Some(entry) = index.stage0_entries().find(|entry| entry.path == key) {
            return Ok(if let Some(file) = &entry.file {
                Some(RepoTrackedPathState::File(file.clone()))
            } else {
                entry
                    .artifact
                    .as_ref()
                    .cloned()
                    .map(RepoTrackedPathState::Artifact)
            });
        }
        self.head_path_state(&key)
    }

    pub(super) fn head_path_state(&self, key: &str) -> Result<Option<RepoTrackedPathState>> {
        let key = normalize_repo_path_key(key)?;
        let Some(target) = self.head_target()? else {
            return Ok(None);
        };
        self.commit_path_state(&target, &key)
    }

    pub(super) fn revision_states_for_filter(
        &self,
        revision: &str,
        filter: &str,
    ) -> Result<RevisionStates> {
        let target = self.resolve_revision(revision)?;
        let id = object::ObjectId::from_str(&target)?;
        let commit = self
            .read_commit_object(&id)?
            .ok_or_else(|| RepoErr::CommitNotFound(target.clone()))?;
        let tree = self.tree_object_from_object(&commit.tree)?;
        let filter = normalize_repo_path(filter);
        let mut files = BTreeMap::new();
        let mut artifacts = BTreeMap::new();
        for entry in tree
            .entries
            .iter()
            .filter(|entry| repo_path_matches_filter(&entry.path, Some(&filter)))
        {
            cancellation_checkpoint()?;
            match self.tree_entry_state(entry)? {
                RepoTrackedPathState::File(state) => {
                    files.insert(entry.path.clone(), state);
                }
                RepoTrackedPathState::Artifact(state) => {
                    artifacts.insert(entry.path.clone(), state);
                }
            }
        }
        Ok((target, files, artifacts))
    }

    /// Load only the states needed for a filtered revision diff while retaining enough
    /// same-object peers to classify exact path moves consistently with an unfiltered diff.
    /// Tree metadata is cheap to scan and cached; `SQLite` contents are not materialized here.
    pub(super) fn revision_state_pair_for_filter(
        &self,
        from: &str,
        to: &str,
        filter: &str,
    ) -> Result<RevisionStatePair> {
        let from_target = self.resolve_revision(from)?;
        let to_target = self.resolve_revision(to)?;
        let from_tree = self.revision_tree(&from_target)?;
        let to_tree = self.revision_tree(&to_target)?;
        let filter = normalize_repo_path(filter);

        let move_candidate_ids = from_tree
            .entries
            .iter()
            .chain(to_tree.entries.iter())
            .filter(|entry| repo_path_matches_filter(&entry.path, Some(&filter)))
            .map(|entry| entry.oid.clone())
            .collect::<BTreeSet<_>>();
        let mut move_candidate_volumes = self.filtered_sqlite_volumes(&from_tree, &filter)?;
        move_candidate_volumes.extend(self.filtered_sqlite_volumes(&to_tree, &filter)?);

        let (from_files, from_artifacts) = self.filtered_tree_states(
            &from_tree,
            &filter,
            &move_candidate_ids,
            &move_candidate_volumes,
        )?;
        let (to_files, to_artifacts) = self.filtered_tree_states(
            &to_tree,
            &filter,
            &move_candidate_ids,
            &move_candidate_volumes,
        )?;

        Ok((
            (from_target, from_files, from_artifacts),
            (to_target, to_files, to_artifacts),
        ))
    }

    fn revision_tree(&self, target: &str) -> Result<CachedTreeObject> {
        let id = object::ObjectId::from_str(target)?;
        let commit = self
            .read_commit_object(&id)?
            .ok_or_else(|| RepoErr::CommitNotFound(target.to_string()))?;
        self.tree_object_from_object(&commit.tree)
    }

    fn filtered_tree_states(
        &self,
        tree: &object::TreeObject,
        filter: &str,
        move_candidate_ids: &BTreeSet<object::ObjectId>,
        move_candidate_volumes: &BTreeSet<VolumeId>,
    ) -> Result<RepoStateMaps> {
        let mut files = BTreeMap::new();
        let mut artifacts = BTreeMap::new();
        for entry in &tree.entries {
            let include_directly = repo_path_matches_filter(&entry.path, Some(filter))
                || move_candidate_ids.contains(&entry.oid);
            if !include_directly
                && (entry.mode != object::TreeEntryMode::SqliteDatabase
                    || move_candidate_volumes.is_empty())
            {
                continue;
            }
            cancellation_checkpoint()?;
            let state = self.tree_entry_state(entry)?;
            if !include_directly
                && !matches!(
                    &state,
                    RepoTrackedPathState::File(file)
                        if move_candidate_volumes.contains(&file.volume)
                )
            {
                continue;
            }
            match state {
                RepoTrackedPathState::File(state) => {
                    files.insert(entry.path.clone(), state);
                }
                RepoTrackedPathState::Artifact(state) => {
                    artifacts.insert(entry.path.clone(), state);
                }
            }
        }
        Ok((files, artifacts))
    }

    fn filtered_sqlite_volumes(
        &self,
        tree: &object::TreeObject,
        filter: &str,
    ) -> Result<BTreeSet<VolumeId>> {
        let mut volumes = BTreeSet::new();
        for entry in tree.entries.iter().filter(|entry| {
            entry.mode == object::TreeEntryMode::SqliteDatabase
                && repo_path_matches_filter(&entry.path, Some(filter))
        }) {
            cancellation_checkpoint()?;
            if let RepoTrackedPathState::File(state) = self.tree_entry_state(entry)? {
                volumes.insert(state.volume);
            }
        }
        Ok(volumes)
    }

    pub(super) fn commit_path_state(
        &self,
        target: &str,
        key: &str,
    ) -> Result<Option<RepoTrackedPathState>> {
        let id = object::ObjectId::from_str(target)?;
        let commit = self
            .read_commit_object(&id)?
            .ok_or_else(|| RepoErr::CommitNotFound(target.to_string()))?;
        let cache_key = (self.graft_dir.clone(), commit.tree.to_string());
        if let Some(cached) = COMMIT_TREE_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&cache_key)
            .cloned()
        {
            if let Some(file) = cached.0.get(key) {
                return Ok(Some(RepoTrackedPathState::File(file.clone())));
            }
            if let Some(artifact) = cached.1.get(key) {
                return Ok(Some(RepoTrackedPathState::Artifact(artifact.clone())));
            }
            return Ok(None);
        }
        let tree = self.tree_object_from_object(&commit.tree)?;
        let Some(entry) = tree
            .entries
            .binary_search_by(|entry| entry.path.as_str().cmp(key))
            .ok()
            .map(|index| &tree.entries[index])
        else {
            return Ok(None);
        };
        cancellation_checkpoint()?;
        self.tree_entry_state(entry).map(Some)
    }

    fn tree_object_from_object(&self, id: &object::ObjectId) -> Result<CachedTreeObject> {
        let cache_key = (self.graft_dir.clone(), id.to_string());
        let cached = TREE_OBJECT_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&cache_key)
            .cloned();
        if let Some(cached) = cached {
            return Ok(cached);
        }

        let object = self.object_store().read(id)?;
        let object::Object::Tree(tree) = object else {
            return Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                kind: "tree",
                message: format!("object {id} is not a tree"),
            }));
        };
        let tree = Arc::new(tree);
        let cache = TREE_OBJECT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut cache = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.len() >= COMMIT_TREE_CACHE_MAX_ENTRIES && !cache.contains_key(&cache_key) {
            cache.clear();
        }
        cache.insert(cache_key, tree.clone());
        Ok(tree)
    }

    fn tree_entry_state(&self, entry: &object::TreeEntry) -> Result<RepoTrackedPathState> {
        let object = self.object_store().read(&entry.oid)?;
        match (entry.mode, object) {
            (
                object::TreeEntryMode::SqliteDatabase,
                object::Object::Blob(object::BlobObject::SqliteSnapshot(blob)),
            ) => Ok(RepoTrackedPathState::File(
                file_state_from_sqlite_snapshot_blob(blob),
            )),
            (object::TreeEntryMode::Regular, object::Object::Blob(blob)) => Ok(
                RepoTrackedPathState::Artifact(artifact_state_from_blob(entry.oid.clone(), blob)?),
            ),
            (object::TreeEntryMode::SqliteDatabase, _) => {
                Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                    kind: "blob",
                    message: format!("tree entry `{}` is not a sqlite snapshot", entry.path),
                }))
            }
            (object::TreeEntryMode::Regular, _) => {
                Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                    kind: "blob",
                    message: format!("tree entry `{}` is not a blob", entry.path),
                }))
            }
        }
    }

    pub fn read_commit(&self, id: &str) -> Result<CommitObject> {
        let id = object::ObjectId::from_str(id)?;
        let commit = self
            .read_commit_object(&id)?
            .ok_or_else(|| RepoErr::CommitNotFound(id.to_string()))?;
        self.commit_from_object(&id, commit)
    }

    pub(super) fn read_commit_object(
        &self,
        id: &object::ObjectId,
    ) -> Result<Option<object::CommitObject>> {
        let Some(bytes) = self.object_store().read_raw(id)? else {
            return Ok(None);
        };
        let object = object::Object::decode(&bytes)?;
        let actual = object::ObjectId::for_bytes(&bytes);
        if actual != *id {
            return Err(RepoErr::Object(object::ObjectErr::ObjectIdMismatch {
                expected: id.clone(),
                actual,
            }));
        }
        match object {
            object::Object::Commit(commit) => Ok(Some(commit)),
            object => Err(RepoErr::Object(object::ObjectErr::InvalidObject {
                kind: "commit",
                message: format!("object {id} is a {}", object.kind()),
            })),
        }
    }

    pub(super) fn commit_tree_state_arc(&self, id: &str) -> Result<Option<Arc<RepoStateMaps>>> {
        let id = object::ObjectId::from_str(id)?;
        let Some(commit) = self.read_commit_object(&id)? else {
            return Ok(None);
        };
        self.tree_state_from_object_arc(&commit.tree).map(Some)
    }

    /// Returns the cached `HEAD` tree file/artifact maps as a shared `Arc` without cloning.
    #[allow(clippy::type_complexity)]
    pub fn head_tree_state_arc(
        &self,
    ) -> Result<
        Option<
            Arc<(
                BTreeMap<String, CommitFileState>,
                BTreeMap<String, CommitArtifactState>,
            )>,
        >,
    > {
        let Some(target) = self.head_target()? else {
            return Ok(None);
        };
        self.commit_tree_state_arc(&target)?
            .ok_or(RepoErr::CommitNotFound(target))
            .map(Some)
    }

    pub(super) fn commit_from_object(
        &self,
        id: &object::ObjectId,
        commit: object::CommitObject,
    ) -> Result<CommitObject> {
        let parents = commit
            .parents
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let tables = commit.tables;
        let changed_tables = tables.len();
        let (files, artifacts) = self.tree_state_from_object(&commit.tree)?;
        let changes =
            self.commit_changes(parents.first().map(String::as_str), &files, &artifacts)?;
        Ok(CommitObject {
            id: id.to_string(),
            parent: parents.first().cloned(),
            parents,
            tree: Some(commit.tree.to_string()),
            message: commit.message,
            timestamp_ms: commit.committer.timestamp_ms,
            files,
            artifacts,
            changes,
            tables,
            changed_tables,
        })
    }

    pub(super) fn cache_commit_tree_state(
        &self,
        id: &object::ObjectId,
        files: &BTreeMap<String, CommitFileState>,
        artifacts: &BTreeMap<String, CommitArtifactState>,
    ) {
        let cache_key = (self.graft_dir.clone(), id.to_string());
        let state = Arc::new((files.clone(), artifacts.clone()));
        let cache = COMMIT_TREE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut cache = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.len() >= COMMIT_TREE_CACHE_MAX_ENTRIES && !cache.contains_key(&cache_key) {
            cache.clear();
        }
        cache.insert(cache_key, state);
    }

    pub(super) fn tree_state_from_object(
        &self,
        id: &object::ObjectId,
    ) -> Result<(
        BTreeMap<String, CommitFileState>,
        BTreeMap<String, CommitArtifactState>,
    )> {
        let cached = self.tree_state_from_object_arc(id)?;
        Ok((cached.0.clone(), cached.1.clone()))
    }

    pub(super) fn tree_state_from_object_arc(
        &self,
        id: &object::ObjectId,
    ) -> Result<Arc<RepoStateMaps>> {
        let cache_key = (self.graft_dir.clone(), id.to_string());
        let cached = COMMIT_TREE_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&cache_key)
            .cloned();
        if let Some(cached) = cached {
            return Ok(cached);
        }

        let tree = self.tree_object_from_object(id)?;
        let mut files = BTreeMap::new();
        let mut artifacts = BTreeMap::new();
        #[cfg(not(target_arch = "wasm32"))]
        if tree.entries.len() >= 32 {
            cancellation_checkpoint()?;
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(1, 8)
                .min(tree.entries.len());
            let chunk_size = tree.entries.len().div_ceil(workers);
            let cancel_ctx = CancellationContext::current();
            let chunks: Vec<Result<Vec<(String, RepoTrackedPathState)>>> =
                std::thread::scope(|scope| {
                    let handles: Vec<_> = tree
                        .entries
                        .chunks(chunk_size)
                        .map(|chunk| {
                            let cancel_ctx = cancel_ctx.clone();
                            scope.spawn(move || {
                                cancel_ctx.run(|| {
                                    let mut out = Vec::with_capacity(chunk.len());
                                    for entry in chunk {
                                        cancellation_checkpoint()?;
                                        out.push((
                                            entry.path.clone(),
                                            self.tree_entry_state(entry)?,
                                        ));
                                    }
                                    Ok(out)
                                })
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("tree hydrate worker panicked"))
                        .collect()
                });
            cancellation_checkpoint()?;
            for chunk in chunks {
                for (path, state) in chunk? {
                    match state {
                        RepoTrackedPathState::File(s) => {
                            files.insert(path, s);
                        }
                        RepoTrackedPathState::Artifact(s) => {
                            artifacts.insert(path, s);
                        }
                    }
                }
            }
        } else {
            for entry in &tree.entries {
                cancellation_checkpoint()?;
                match self.tree_entry_state(entry)? {
                    RepoTrackedPathState::File(state) => {
                        files.insert(entry.path.clone(), state);
                    }
                    RepoTrackedPathState::Artifact(state) => {
                        artifacts.insert(entry.path.clone(), state);
                    }
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        for entry in &tree.entries {
            cancellation_checkpoint()?;
            match self.tree_entry_state(entry)? {
                RepoTrackedPathState::File(state) => {
                    files.insert(entry.path.clone(), state);
                }
                RepoTrackedPathState::Artifact(state) => {
                    artifacts.insert(entry.path.clone(), state);
                }
            }
        }
        let state = Arc::new((files, artifacts));
        let cache = COMMIT_TREE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut cache = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.len() >= COMMIT_TREE_CACHE_MAX_ENTRIES && !cache.contains_key(&cache_key) {
            cache.clear();
        }
        cache.insert(cache_key, state.clone());
        Ok(state)
    }

    pub fn read_index(&self) -> Result<index::Index> {
        let path = self.index_path();
        if !path.exists() {
            return Ok(index::Index::default());
        }
        let raw = fs::read_to_string(path)?;
        Ok(toml::from_str(&raw)?)
    }

    pub fn index_files(&self) -> Result<BTreeMap<String, CommitFileState>> {
        let index = self.read_index()?;
        if index.has_conflicts() {
            return Err(RepoErr::UnresolvedConflicts);
        }

        let mut files = self.head_files()?;
        for entry in index.stage0_entries() {
            if let Some(file) = &entry.file {
                files.insert(entry.path.clone(), file.clone());
            } else {
                files.remove(&entry.path);
            }
        }
        Ok(files)
    }

    pub fn index_artifacts(&self) -> Result<BTreeMap<String, CommitArtifactState>> {
        let index = self.read_index()?;
        if index.has_conflicts() {
            return Err(RepoErr::UnresolvedConflicts);
        }

        let mut artifacts = self.head_artifacts()?;
        for entry in index.stage0_entries() {
            if let Some(artifact) = &entry.artifact {
                artifacts.insert(entry.path.clone(), artifact.clone());
            } else {
                artifacts.remove(&entry.path);
            }
        }
        Ok(artifacts)
    }

    pub(super) fn files_for_worktree_status(
        &self,
        index: &index::Index,
    ) -> Result<BTreeMap<String, CommitFileState>> {
        let mut files = self.head_files()?;
        for entry in index.stage0_entries() {
            if let Some(file) = &entry.file {
                files.insert(entry.path.clone(), file.clone());
            } else {
                files.remove(&entry.path);
            }
        }
        Ok(files)
    }

    pub(super) fn artifacts_for_worktree_status(
        &self,
        index: &index::Index,
    ) -> Result<BTreeMap<String, CommitArtifactState>> {
        let mut artifacts = self.head_artifacts()?;
        for entry in index.stage0_entries() {
            if let Some(artifact) = &entry.artifact {
                artifacts.insert(entry.path.clone(), artifact.clone());
            } else {
                artifacts.remove(&entry.path);
            }
        }
        Ok(artifacts)
    }

    pub(super) fn staged_changes_for_maps(
        &self,
        head_files: &BTreeMap<String, CommitFileState>,
        head_artifacts: &BTreeMap<String, CommitArtifactState>,
        files: &BTreeMap<String, CommitFileState>,
        artifacts: &BTreeMap<String, CommitArtifactState>,
    ) -> Vec<RepoStagedChange> {
        diff_repo_maps(
            "HEAD",
            "index",
            head_files,
            files,
            head_artifacts,
            artifacts,
            None,
        )
        .paths
        .into_iter()
        .map(|diff| RepoStagedChange {
            path: diff.path,
            previous_path: diff.previous_path,
            change: diff.change,
            kind: diff.kind,
            storage: diff.storage,
        })
        .collect()
    }

    pub(super) fn conflicted_changes_for_index(
        &self,
        index: &index::Index,
    ) -> Vec<RepoConflictChange> {
        fn kind_priority(kind: RepoTrackedPathKind) -> u8 {
            match kind {
                RepoTrackedPathKind::TextFile => 1,
                RepoTrackedPathKind::BinaryFile => 1,
                RepoTrackedPathKind::SqliteDatabase => 3,
            }
        }

        let mut by_path = BTreeMap::<String, (RepoTrackedPathKind, RepoPathStorage)>::new();

        for entry in index
            .entries
            .iter()
            .filter(|entry| entry.stage != index::IndexStage::Normal)
        {
            let (kind, storage) = if entry.file.is_some() {
                (
                    RepoTrackedPathKind::SqliteDatabase,
                    RepoPathStorage::SqliteSnapshot,
                )
            } else if let Some(artifact) = &entry.artifact {
                (
                    artifact_tracked_path_kind(artifact),
                    artifact_tracked_path_storage(artifact),
                )
            } else {
                (RepoTrackedPathKind::BinaryFile, RepoPathStorage::Inline)
            };
            by_path
                .entry(entry.path.clone())
                .and_modify(|existing| {
                    if kind_priority(kind) > kind_priority(existing.0) {
                        *existing = (kind, storage);
                    }
                })
                .or_insert((kind, storage));
        }

        by_path
            .into_iter()
            .map(|(path, (kind, storage))| RepoConflictChange { path, kind, storage })
            .collect()
    }

    pub(super) fn unstaged_changes_for_maps(
        &self,
        tracked: &BTreeMap<String, CommitFileState>,
        tracked_artifacts: &BTreeMap<String, CommitArtifactState>,
    ) -> Result<Vec<RepoWorktreeChange>> {
        let track_roots = self.track_roots()?;
        let state = self.read_worktree_state()?;
        let mut changes = BTreeMap::<
            String,
            (RepoWorktreeChangeKind, RepoTrackedPathKind, RepoPathStorage),
        >::new();
        for path in state.dirty {
            let (change, kind, storage) = if tracked.contains_key(&path) {
                (
                    RepoWorktreeChangeKind::Modified,
                    RepoTrackedPathKind::SqliteDatabase,
                    RepoPathStorage::SqliteSnapshot,
                )
            } else if let Some(artifact) = tracked_artifacts.get(&path) {
                (
                    RepoWorktreeChangeKind::Modified,
                    artifact_tracked_path_kind(artifact),
                    artifact_tracked_path_storage(artifact),
                )
            } else {
                if !track_roots.is_empty() && !config_path_patterns_match(&track_roots, &path) {
                    continue;
                }
                let (kind, storage) = self.worktree_path_descriptor(&path)?;
                (RepoWorktreeChangeKind::Untracked, kind, storage)
            };
            changes.insert(path, (change, kind, storage));
        }
        for path in state.deleted {
            cancellation_checkpoint()?;
            if tracked.contains_key(&path) {
                changes.insert(
                    path,
                    (
                        RepoWorktreeChangeKind::Deleted,
                        RepoTrackedPathKind::SqliteDatabase,
                        RepoPathStorage::SqliteSnapshot,
                    ),
                );
            } else if let Some(artifact) = tracked_artifacts.get(&path) {
                changes.insert(
                    path,
                    (
                        RepoWorktreeChangeKind::Deleted,
                        artifact_tracked_path_kind(artifact),
                        artifact_tracked_path_storage(artifact),
                    ),
                );
            }
        }
        cancellation_checkpoint()?;
        let candidates: Vec<(&String, &CommitArtifactState)> = tracked_artifacts
            .iter()
            .filter(|(path, _)| !changes.contains_key(path.as_str()))
            .collect();
        #[cfg(not(target_arch = "wasm32"))]
        if candidates.len() >= 64 {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(1, 8)
                .min(candidates.len());
            let chunk_size = candidates.len().div_ceil(workers);
            let worktree = &self.worktree;
            let cancel_ctx = CancellationContext::current();
            let partial = std::thread::scope(|scope| -> Result<Vec<_>> {
                let handles: Vec<_> = candidates
                    .chunks(chunk_size)
                    .map(|chunk| {
                        let cancel_ctx = cancel_ctx.clone();
                        scope.spawn(move || {
                            cancel_ctx.run(|| check_tracked_artifacts_chunk(worktree, chunk))
                        })
                    })
                    .collect();
                let mut out = Vec::new();
                for handle in handles {
                    out.extend(handle.join().expect("artifact status worker panicked")?);
                }
                Ok(out)
            })?;
            cancellation_checkpoint()?;
            for (path, change, kind, storage) in partial {
                changes.insert(path, (change, kind, storage));
            }
        } else {
            for (path, change, kind, storage) in
                check_tracked_artifacts_chunk(&self.worktree, &candidates)?
            {
                changes.insert(path, (change, kind, storage));
            }
        }
        #[cfg(target_arch = "wasm32")]
        for (path, change, kind, storage) in
            check_tracked_artifacts_chunk(&self.worktree, &candidates)?
        {
            changes.insert(path, (change, kind, storage));
        }
        for path in
            self.configured_untracked_paths_for_maps(tracked, tracked_artifacts, &track_roots)?
        {
            cancellation_checkpoint()?;
            changes.entry(path.path).or_insert((
                RepoWorktreeChangeKind::Untracked,
                path.kind,
                path.storage,
            ));
        }
        Ok(changes
            .into_iter()
            .map(|(path, (change, kind, storage))| RepoWorktreeChange {
                path,
                change,
                kind,
                storage,
            })
            .collect())
    }

    pub(super) fn configured_untracked_paths_for_maps(
        &self,
        tracked: &BTreeMap<String, CommitFileState>,
        tracked_artifacts: &BTreeMap<String, CommitArtifactState>,
        roots: &[String],
    ) -> Result<Vec<RepoTrackedPath>> {
        let paths = self.untracked_paths_for_maps(tracked, tracked_artifacts)?;
        if roots.is_empty() {
            return Ok(paths);
        }
        Ok(paths
            .into_iter()
            .filter(|path| config_path_patterns_match(roots, &path.path))
            .collect())
    }

    pub(super) fn untracked_paths_for_index(
        &self,
        index: &index::Index,
    ) -> Result<Vec<RepoTrackedPath>> {
        let tracked = self.files_for_worktree_status(index)?;
        let tracked_artifacts = self.artifacts_for_worktree_status(index)?;
        self.untracked_paths_for_maps(&tracked, &tracked_artifacts)
    }

    pub(super) fn untracked_paths_for_maps(
        &self,
        tracked: &BTreeMap<String, CommitFileState>,
        tracked_artifacts: &BTreeMap<String, CommitArtifactState>,
    ) -> Result<Vec<RepoTrackedPath>> {
        let file_config = self.file_config()?;
        let mut paths = Vec::new();

        for (path, scanned) in self.scan_untracked_worktree_files(tracked, tracked_artifacts)? {
            cancellation_checkpoint()?;
            let (kind, storage) = if scanned.is_sqlite {
                (
                    RepoTrackedPathKind::SqliteDatabase,
                    RepoPathStorage::SqliteSnapshot,
                )
            } else {
                let kind = classify_artifact_path(&self.worktree.join(&path))?;
                let storage = artifact_storage_for_path(&path, kind, scanned.size, &file_config);
                (kind, storage)
            };
            paths.push(RepoTrackedPath {
                path,
                kind,
                storage,
                size: Some(scanned.size),
                page_count: None,
            });
        }

        Ok(paths)
    }

    pub(super) fn worktree_path_descriptor(
        &self,
        key: &str,
    ) -> Result<(RepoTrackedPathKind, RepoPathStorage)> {
        let path = self.worktree.join(key);
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok((RepoTrackedPathKind::BinaryFile, RepoPathStorage::External));
            }
            Err(err) => return Err(err.into()),
        };
        if is_sqlite_database_file(&path)? {
            return Ok((
                RepoTrackedPathKind::SqliteDatabase,
                RepoPathStorage::SqliteSnapshot,
            ));
        }
        let kind = classify_artifact_path(&path)?;
        let storage = artifact_storage_for_path(key, kind, metadata.len(), &self.file_config()?);
        Ok((kind, storage))
    }

    fn maybe_record_untracked_file(
        &self,
        entry: &fs::DirEntry,
        path: &Path,
        matchers: &[ignore::gitignore::Gitignore],
        tracked: &BTreeMap<String, CommitFileState>,
        tracked_artifacts: &BTreeMap<String, CommitArtifactState>,
        out: &mut BTreeMap<String, ScannedWorktreePath>,
    ) -> Result<()> {
        let key = self.worktree_key_for_path(path)?;
        if tracked.contains_key(&key)
            || tracked_artifacts.contains_key(&key)
            || IgnoreRules::matches(matchers, path, false)
        {
            return Ok(());
        }
        let metadata = entry.metadata()?;
        let is_sqlite = cached_is_sqlite_database_file(path, &metadata)?;
        if !is_sqlite && is_sqlite_sidecar_file(path) {
            return Ok(());
        }
        out.insert(key, ScannedWorktreePath { is_sqlite, size: metadata.len() });
        Ok(())
    }

    fn scan_untracked_worktree_files(
        &self,
        tracked: &BTreeMap<String, CommitFileState>,
        tracked_artifacts: &BTreeMap<String, CommitArtifactState>,
    ) -> Result<BTreeMap<String, ScannedWorktreePath>> {
        let mut paths = BTreeMap::new();
        let ignore = self.ignore_rules()?;
        let root_matcher = ignore.root();
        if !self.worktree.is_dir() {
            return Ok(paths);
        }

        let mut root_subdirs = Vec::new();
        let root_matchers = vec![root_matcher.clone()];
        for entry in fs::read_dir(&self.worktree)? {
            cancellation_checkpoint()?;
            let entry = entry?;
            let path = entry.path();
            if self.is_internal_worktree_path(&path) {
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                if !IgnoreRules::matches(&root_matchers, &path, true) {
                    root_subdirs.push(path);
                }
            } else if file_type.is_file() {
                self.maybe_record_untracked_file(
                    &entry,
                    &path,
                    &root_matchers,
                    tracked,
                    tracked_artifacts,
                    &mut paths,
                )?;
            }
        }

        let mut work_dirs: Vec<(PathBuf, Vec<ignore::gitignore::Gitignore>)> = Vec::new();
        for dir in root_subdirs {
            let mut matchers = vec![root_matcher.clone(), ignore.rules_for_directory(&dir)?];
            for entry in fs::read_dir(&dir)? {
                cancellation_checkpoint()?;
                let entry = entry?;
                let path = entry.path();
                if self.is_internal_worktree_path(&path) {
                    continue;
                }
                let file_type = entry.file_type()?;
                if file_type.is_dir() {
                    if !IgnoreRules::matches(&matchers, &path, true) {
                        work_dirs.push((path, matchers.clone()));
                    }
                } else if file_type.is_file() {
                    self.maybe_record_untracked_file(
                        &entry,
                        &path,
                        &matchers,
                        tracked,
                        tracked_artifacts,
                        &mut paths,
                    )?;
                }
            }
            let _ = &mut matchers;
        }

        if work_dirs.len() < 4 {
            for (dir, mut matchers) in work_dirs {
                matchers.push(ignore.rules_for_directory(&dir)?);
                self.collect_untracked_worktree_files(
                    &dir,
                    &ignore,
                    &mut matchers,
                    tracked,
                    tracked_artifacts,
                    &mut paths,
                )?;
            }
            return Ok(paths);
        }

        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8)
            .min(work_dirs.len());
        let chunk_size = work_dirs.len().div_ceil(workers);
        let cancel_ctx = CancellationContext::current();
        let partial_results: Vec<Result<BTreeMap<String, ScannedWorktreePath>>> =
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for chunk in work_dirs.chunks(chunk_size) {
                    let ignore_ref = &ignore;
                    let cancel_ctx = cancel_ctx.clone();
                    handles.push(scope.spawn(move || {
                        cancel_ctx.run(|| {
                            let mut local = BTreeMap::new();
                            for (dir, base_matchers) in chunk {
                                let mut matchers = base_matchers.clone();
                                matchers.push(ignore_ref.rules_for_directory(dir)?);
                                self.collect_untracked_worktree_files(
                                    dir,
                                    ignore_ref,
                                    &mut matchers,
                                    tracked,
                                    tracked_artifacts,
                                    &mut local,
                                )?;
                            }
                            Ok(local)
                        })
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("worktree scan worker panicked"))
                    .collect()
            });

        for partial in partial_results {
            paths.extend(partial?);
        }
        Ok(paths)
    }

    fn collect_untracked_worktree_files(
        &self,
        dir: &Path,
        ignore: &IgnoreRules,
        matchers: &mut Vec<ignore::gitignore::Gitignore>,
        tracked: &BTreeMap<String, CommitFileState>,
        tracked_artifacts: &BTreeMap<String, CommitArtifactState>,
        out: &mut BTreeMap<String, ScannedWorktreePath>,
    ) -> Result<()> {
        if !dir.is_dir() {
            return Ok(());
        }

        for entry in fs::read_dir(dir)? {
            cancellation_checkpoint()?;
            let entry = entry?;
            let path = entry.path();
            if self.is_internal_worktree_path(&path) {
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                if IgnoreRules::matches(matchers, &path, true) {
                    continue;
                }
                matchers.push(ignore.rules_for_directory(&path)?);
                let result = self.collect_untracked_worktree_files(
                    &path,
                    ignore,
                    matchers,
                    tracked,
                    tracked_artifacts,
                    out,
                );
                matchers.pop();
                result?;
            } else if file_type.is_file() {
                self.maybe_record_untracked_file(
                    &entry,
                    &path,
                    matchers,
                    tracked,
                    tracked_artifacts,
                    out,
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn files_for_commit(
        &self,
        id: Option<&str>,
    ) -> Result<BTreeMap<String, CommitFileState>> {
        id.map(|id| self.read_commit(id).map(|commit| commit.files))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    pub(super) fn artifacts_for_commit(
        &self,
        id: Option<&str>,
    ) -> Result<BTreeMap<String, CommitArtifactState>> {
        id.map(|id| self.read_commit(id).map(|commit| commit.artifacts))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    pub(super) fn checkout_plan_for_target(&self, target: Option<String>) -> Result<CheckoutPlan> {
        let files = self.files_for_commit(target.as_deref())?;
        let artifacts = self.artifacts_for_commit(target.as_deref())?;
        Ok(CheckoutPlan { target, files, artifacts })
    }

    pub(super) fn stage_merge_conflict(
        &self,
        key: &str,
        base: Option<&CommitFileState>,
        ours: Option<&CommitFileState>,
        theirs: Option<&CommitFileState>,
        index: &mut index::Index,
    ) -> Result<()> {
        index.remove_path(key);
        for (stage, state) in [
            (index::IndexStage::Base, base),
            (index::IndexStage::Ours, ours),
            (index::IndexStage::Theirs, theirs),
        ] {
            if let Some(state) = state {
                index.stage(self.index_entry_for_state(key.to_string(), stage, state.clone())?);
            }
        }
        Ok(())
    }

    pub(super) fn stage_merge_artifact_conflict(
        &self,
        key: &str,
        base: Option<&CommitArtifactState>,
        ours: Option<&CommitArtifactState>,
        theirs: Option<&CommitArtifactState>,
        index: &mut index::Index,
    ) {
        index.remove_path(key);
        for (stage, state) in [
            (index::IndexStage::Base, base),
            (index::IndexStage::Ours, ours),
            (index::IndexStage::Theirs, theirs),
        ] {
            if let Some(state) = state {
                index.stage(self.index_entry_for_artifact_state(
                    key.to_string(),
                    stage,
                    state.clone(),
                ));
            }
        }
    }

    pub(super) fn write_index(&self, index: &index::Index) -> Result<()> {
        #[cfg(unix)]
        let _mutation = self.mutation_guard()?;
        let path = self.index_path();
        let encoded = toml::to_string_pretty(index)?;
        write_file_atomic(&path, encoded.as_bytes())
    }

    pub(super) fn clear_index(&self) -> Result<()> {
        #[cfg(unix)]
        let _mutation = self.mutation_guard()?;
        let path = self.index_path();
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub(super) fn read_worktree_state(&self) -> Result<WorktreeState> {
        let path = self.worktree_state_path();
        if !path.exists() {
            return Ok(WorktreeState::default());
        }
        let raw = fs::read_to_string(path)?;
        let mut state: WorktreeState = toml::from_str(&raw)?;
        let dirty = state.dirty.into_iter().collect::<BTreeSet<_>>();
        state.dirty = dirty.into_iter().collect();
        let deleted = state.deleted.into_iter().collect::<BTreeSet<_>>();
        state.deleted = deleted.into_iter().collect();
        Ok(state)
    }

    pub(super) fn write_worktree_state(&self, state: &WorktreeState) -> Result<()> {
        #[cfg(unix)]
        let _mutation = self.mutation_guard()?;
        let path = self.worktree_state_path();
        if state.dirty.is_empty() && state.deleted.is_empty() {
            if path.exists() {
                fs::remove_file(path)?;
            }
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_file_atomic(&path, toml::to_string_pretty(state)?.as_bytes())
    }
}
