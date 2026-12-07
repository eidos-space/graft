use super::*;
use graft::repo::{
    RepoErr, RepoStatusPathState, RepoWorktreeChange,
    index::{IndexEntry, IndexStage},
};
use std::collections::HashMap;

const ADD_EXPECTED_HEAD_MISMATCH: &str = "[graft:add:expected-head-mismatch]";
const ADD_PATH_NO_CHANGES: &str = "[graft:add:path-no-changes]";
const ADD_PATH_CONFLICTED: &str = "[graft:add:path-conflicted]";

struct RepoAddGuard {
    status: Option<RepoStatus>,
    already_staged: bool,
}

pub(super) fn run_repo_add(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    spec: &RepoAddSpec,
) -> Result<Vec<IndexEntry>, ErrCtx> {
    if !file.is_idle() {
        return pragma_err!("cannot add while there is an open transaction");
    }
    let repo = repo_for_file(file)?;
    let guard = validate_repo_add_guard(runtime, file, &repo, spec)?;
    if guard.as_ref().is_some_and(|g| g.already_staged) {
        return Ok(Vec::new());
    }
    if spec.all {
        return stage_repo_add_all(runtime, file, &repo, spec.kind);
    }
    if let Some(path) = spec.path.as_deref() {
        let status = guard.as_ref().and_then(|g| g.status.as_ref());
        return stage_repo_add_path(runtime, file, &repo, path, spec.force, status);
    }
    let state = current_repo_file_state(runtime, file)?;
    let entry = repo.stage_file_state_path(&file.tag, state)?;
    preserve_repo_volume_binding(runtime, &repo, &entry, true)?;
    Ok(vec![entry])
}

fn validate_repo_add_guard(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    spec: &RepoAddSpec,
) -> Result<Option<RepoAddGuard>, ErrCtx> {
    let Some(expected_head) = spec.expected_head.as_ref() else {
        return Ok(None);
    };
    if repo.head_target()?.as_ref() != expected_head.as_ref() {
        return pragma_err!(ADD_EXPECTED_HEAD_MISMATCH);
    }
    let path = spec
        .path
        .as_deref()
        .ok_or_else(|| ErrCtx::InvalidCommand("add --expected-head requires one path".into()))?;
    let path_str = path
        .to_str()
        .ok_or_else(|| RepoErr::NonUtf8Path(path.to_path_buf()))?;
    let filter = repo_path_arg(repo, path_str)?;
    if let Some(already_staged) =
        validate_single_repo_add_path(runtime, file, repo, path, spec.force, &filter)?
    {
        return Ok(Some(RepoAddGuard { status: None, already_staged }));
    }
    let status = repo_status_for_file(runtime, file, repo)?;
    let changes: Vec<_> = status
        .paths
        .iter()
        .filter(|c| repo_key_matches_filter(&c.path, &filter))
        .collect();
    if changes.is_empty() {
        return pragma_err!(ADD_PATH_NO_CHANGES);
    }
    if changes.iter().any(|c| c.conflicted) {
        return pragma_err!(ADD_PATH_CONFLICTED);
    }
    let already_staged = changes.iter().all(|c| {
        c.worktree_status == RepoStatusPathState::None
            && c.index_status != RepoStatusPathState::None
    });
    Ok(Some(RepoAddGuard { status: Some(status), already_staged }))
}

fn validate_single_repo_add_path(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    path: &Path,
    force: bool,
    key: &str,
) -> Result<Option<bool>, ErrCtx> {
    let physical_path = repo_input_path(repo, path);
    let has_file = match std::fs::metadata(&physical_path) {
        Ok(meta) if meta.is_file() => true,
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if !physical_path.parent().is_some_and(Path::exists) {
                return Ok(None);
            }
            false
        }
        Err(err) => return Err(err.into()),
    };
    let index = repo.read_index()?;
    if index
        .entries
        .iter()
        .any(|e| e.path == key && e.stage != IndexStage::Normal)
    {
        return pragma_err!(ADD_PATH_CONFLICTED);
    }
    let staged = index.stage0_entries().find(|e| e.path == key).cloned();
    let had_staged = staged.is_some();
    let (expected_file, expected_artifact) = match staged {
        Some(e) => (e.file, e.artifact),
        None => (
            repo.head_file(&physical_path)?,
            repo.head_artifact(&physical_path)?,
        ),
    };

    let has_change = if let Some(expected) = expected_file.as_ref() {
        if key == repo.file_key(&file.tag)? {
            !repo_file_state_content_eq(
                runtime,
                &current_repo_file_state(runtime, file)?,
                expected,
            )?
        } else if repo_key_uses_volume_binding(repo, key)? {
            match repo_file_state_for_key(runtime, repo, key)? {
                Some(actual) => !repo_file_state_content_eq(runtime, &actual, expected)?,
                None => true,
            }
        } else {
            !(has_file
                && is_sqlite_database_path(&physical_path)?
                && physical_sqlite_file_matches_state(runtime, &physical_path, expected)?)
        }
    } else if let Some(expected) = expected_artifact.as_ref() {
        repo.artifact_path_matches_state(&physical_path, expected)? != Some(true)
    } else {
        has_file
            && (force
                || (repo.path_matches_track_roots(key)?
                    && !repo.is_ignored_worktree_path(&physical_path)?))
    };

    if has_change {
        Ok(Some(false))
    } else if had_staged {
        Ok(Some(true))
    } else {
        pragma_err!(ADD_PATH_NO_CHANGES)
    }
}

pub(super) fn json_staged_entry_path_with_head(
    head: Option<&CommitObject>,
    entry: &IndexEntry,
) -> crate::json::JsonRepoPathDiff {
    let (kind, storage, change) = staged_entry_kind_storage_and_change(head, entry);
    crate::json::JsonRepoPathDiff {
        path: entry.path.clone(),
        previous_path: None,
        change: repo_file_change_label(change).to_string(),
        kind: repo_tracked_path_kind_json_label(kind).to_string(),
        storage: repo_path_storage_json_label(storage).to_string(),
    }
}

pub(super) fn json_staged_entry_paths(
    repo: &Repository,
    entries: &[IndexEntry],
) -> Result<Vec<crate::json::JsonRepoPathDiff>, ErrCtx> {
    let head = repo_head_commit(repo)?;
    Ok(entries
        .iter()
        .map(|e| json_staged_entry_path_with_head(head.as_ref(), e))
        .collect())
}

macro_rules! filter_by_kind_fn {
    ($name:ident, $ty:ty) => {
        pub(super) fn $name(paths: Vec<$ty>, kind: Option<RepoTrackedPathKind>) -> Vec<$ty> {
            match kind {
                Some(k) => paths.into_iter().filter(|p| p.kind == k).collect(),
                None => paths,
            }
        }
    };
}
filter_by_kind_fn!(filter_tracked_paths_by_kind, RepoTrackedPath);
filter_by_kind_fn!(filter_tracked_path_details_by_kind, RepoTrackedPathDetail);
filter_by_kind_fn!(filter_tracked_path_entries_by_kind, RepoTrackedPathEntry);

pub(super) fn filter_repo_status_by_kind(
    mut status: RepoStatus,
    kind: Option<RepoTrackedPathKind>,
) -> RepoStatus {
    let Some(k) = kind else { return status };
    status.unstaged_changes.retain(|c| c.kind == k);
    status.staged_changes.retain(|c| c.kind == k);
    status.conflicted_changes.retain(|c| c.kind == k);
    status.unstaged = status
        .unstaged_changes
        .iter()
        .map(|c| c.path.clone())
        .collect();
    status.staged = status
        .staged_changes
        .iter()
        .map(|c| c.path.clone())
        .collect();
    status.conflicted = status
        .conflicted_changes
        .iter()
        .map(|c| c.path.clone())
        .collect();
    status.refresh_summary_flags();
    status
}

pub(super) fn repo_head_commit(repo: &Repository) -> Result<Option<CommitObject>, ErrCtx> {
    match repo.show_revision("HEAD") {
        Ok(commit) => Ok(Some(commit)),
        Err(RepoErr::UnbornHead) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn repo_head_and_branch(
    repo: &Repository,
) -> Result<(Option<String>, Option<String>), ErrCtx> {
    Ok((repo.head_target()?, repo.current_branch()?))
}

pub(super) fn staged_entry_kind_storage_and_change(
    head: Option<&CommitObject>,
    entry: &IndexEntry,
) -> (RepoTrackedPathKind, RepoPathStorage, RepoFileChange) {
    let in_head_files = head.is_some_and(|c| c.files.contains_key(&entry.path));
    let mod_or_add = |in_head| {
        if in_head {
            RepoFileChange::Modified
        } else {
            RepoFileChange::Added
        }
    };
    if entry.file.is_some() {
        (
            RepoTrackedPathKind::SqliteDatabase,
            RepoPathStorage::SqliteSnapshot,
            mod_or_add(in_head_files),
        )
    } else if let Some(art) = &entry.artifact {
        let in_head_art = head.is_some_and(|c| c.artifacts.contains_key(&entry.path));
        (
            artifact_checkout_path_kind(art),
            artifact_checkout_path_storage(art),
            mod_or_add(in_head_art),
        )
    } else if in_head_files {
        (
            RepoTrackedPathKind::SqliteDatabase,
            RepoPathStorage::SqliteSnapshot,
            RepoFileChange::Deleted,
        )
    } else if let Some(art) = head.and_then(|c| c.artifacts.get(&entry.path)) {
        (
            artifact_checkout_path_kind(art),
            artifact_checkout_path_storage(art),
            RepoFileChange::Deleted,
        )
    } else {
        (
            RepoTrackedPathKind::BinaryFile,
            RepoPathStorage::Inline,
            RepoFileChange::Deleted,
        )
    }
}

fn push_staged_file(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    current_key: &str,
    key: &str,
    physical_path: &Path,
    entries: &mut Vec<IndexEntry>,
) -> Result<(), ErrCtx> {
    entries.extend(stage_repo_add_topology_removals(repo, key)?);
    entries.push(stage_repo_add_file(
        runtime,
        file,
        repo,
        current_key,
        key,
        physical_path,
    )?);
    Ok(())
}

pub(super) fn stage_repo_add_path(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    path: &Path,
    force: bool,
    status: Option<&RepoStatus>,
) -> Result<Vec<IndexEntry>, ErrCtx> {
    if !path.is_absolute()
        && let Some(p) = path.to_str()
    {
        graft::repo::validate_repo_path_identity(p)?;
    }
    let physical_path = repo_input_path(repo, path);
    let metadata = match std::fs::metadata(&physical_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let (key, _) = repo_restore_path_arg(repo, path)?;
            if repo_key_uses_volume_binding(repo, &key)?
                && repo_file_state_for_key(runtime, repo, &key)?.is_some()
            {
                let current_key = repo.file_key(&file.tag)?;
                let mut entries = Vec::new();
                push_staged_file(
                    runtime,
                    file,
                    repo,
                    &current_key,
                    &key,
                    &physical_path,
                    &mut entries,
                )?;
                return Ok(entries);
            }
            let tracked = tracked_repo_keys_under_directory(repo, &key)?;
            if tracked.is_empty() {
                return Err(ErrCtx::Repo(RepoErr::PathNotTracked(key)));
            }
            return tracked
                .into_iter()
                .filter_map(|k| stage_repo_add_deletion(repo, &k).transpose())
                .collect();
        }
        Err(err) => return Err(err.into()),
    };
    let current_key = repo.file_key(&file.tag)?;

    if metadata.is_dir() {
        let (directory, directory_key) = canonical_repo_dir(repo, &physical_path)?;
        if !force {
            if repo.is_ignored_worktree_path(&directory)?
                && tracked_repo_keys_under_directory(repo, &directory_key)?.is_empty()
            {
                return ignored_add_path_error(repo, &directory);
            }
            let owned_status;
            let status = match status {
                Some(s) => s,
                None => {
                    owned_status = repo_status_for_file(runtime, file, repo)?;
                    &owned_status
                }
            };
            let changes = status
                .unstaged_changes
                .iter()
                .filter(|c| repo_key_is_under_directory(&c.path, &directory_key))
                .cloned()
                .collect();
            return stage_repo_add_changes(runtime, file, repo, changes);
        }

        let mut paths = BTreeSet::new();
        collect_repo_add_directory_files(repo, &directory, force, &mut paths)?;
        let tracked = tracked_repo_keys_under_directory(repo, &directory_key)?;
        let mut entries = Vec::with_capacity(paths.len() + tracked.len());
        for key in tracked {
            if !repo.worktree().join(&key).is_file()
                && let Some(entry) = stage_repo_add_deletion(repo, &key)?
            {
                entries.push(entry);
            }
        }
        for key in paths {
            let physical_path = repo.worktree().join(&key);
            push_staged_file(
                runtime,
                file,
                repo,
                &current_key,
                &key,
                &physical_path,
                &mut entries,
            )?;
        }
        return Ok(entries);
    }

    if !metadata.is_file() {
        return pragma_err!(format!(
            "path `{}` is not a regular file or directory",
            physical_path.display()
        ));
    }

    let (key, physical_path) = repo_physical_path_arg(repo, path)?;
    let is_tracked =
        repo.index_files()?.contains_key(&key) || repo.index_artifacts()?.contains_key(&key);
    if !force && !is_tracked && repo.is_ignored_worktree_path(&physical_path)? {
        return ignored_add_path_error(repo, &physical_path);
    }
    let mut entries = Vec::new();
    push_staged_file(
        runtime,
        file,
        repo,
        &current_key,
        &key,
        &physical_path,
        &mut entries,
    )?;
    Ok(entries)
}

pub(super) fn stage_repo_add_topology_removals(
    repo: &Repository,
    key: &str,
) -> Result<Vec<IndexEntry>, ErrCtx> {
    let mut keys: BTreeSet<String> = repo.index_files()?.into_keys().collect();
    keys.extend(repo.index_artifacts()?.into_keys());
    let head = repo_head_commit(repo)?;
    let mut removals = Vec::new();
    for conflict in keys.into_iter().filter(|c| {
        c != key && (repo_key_is_under_directory(c, key) || repo_key_is_under_directory(key, c))
    }) {
        graft::repo::cancellation_checkpoint()?;
        if head
            .as_ref()
            .is_some_and(|c| c.files.contains_key(&conflict) || c.artifacts.contains_key(&conflict))
        {
            removals.push(repo.stage_file_removal_key(conflict)?);
        } else if repo.index_has_key(&conflict)? {
            repo.restore_index_key_from_head(conflict)?;
        }
    }
    Ok(removals)
}

pub(super) fn stage_repo_add_all(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    kind: Option<RepoTrackedPathKind>,
) -> Result<Vec<IndexEntry>, ErrCtx> {
    let changes = repo_status_for_file(runtime, file, repo)?
        .unstaged_changes
        .into_iter()
        .filter(|c| kind.is_none_or(|k| c.kind == k))
        .collect();
    stage_repo_add_changes(runtime, file, repo, changes)
}

pub(super) fn stage_repo_add_changes(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    changes: Vec<RepoWorktreeChange>,
) -> Result<Vec<IndexEntry>, ErrCtx> {
    let current_key = repo.file_key(&file.tag)?;
    let index_files = repo.index_files()?;
    let head_files = repo_head_commit(repo)?.map(|c| c.files).unwrap_or_default();

    let (mut entries, mut prepared_entries) = (
        Vec::with_capacity(changes.len()),
        Vec::with_capacity(changes.len()),
    );
    let (mut volume_bound, mut batch_keys, mut other) = (BTreeSet::new(), Vec::new(), Vec::new());
    let materialize_sqlite = repo.config()?.worktree.materialize_sqlite;
    let dirty_paths: BTreeSet<String> = if materialize_sqlite {
        repo.dirty_paths()?.into_iter().collect()
    } else {
        BTreeSet::new()
    };

    for change in changes {
        graft::repo::cancellation_checkpoint()?;
        let uses_volume_binding = !materialize_sqlite
            || (dirty_paths.contains(&change.path)
                && repo.worktree().join(&change.path).try_exists()?);
        let is_current_sqlite = change.change == RepoWorktreeChangeKind::Modified
            && is_sqlite_database_path(&repo.worktree().join(&change.path))?;
        let is_fast_artifact = matches!(
            change.change,
            RepoWorktreeChangeKind::Modified | RepoWorktreeChangeKind::Untracked
        ) && change.kind != RepoTrackedPathKind::SqliteDatabase
            && !is_current_sqlite
            && change.path != current_key
            && !index_files.contains_key(&change.path)
            && !head_files.contains_key(&change.path)
            && !uses_volume_binding;
        if is_fast_artifact {
            batch_keys.push(change.path);
        } else {
            other.push(change);
        }
    }

    if !batch_keys.is_empty() {
        let batch = repo.prepare_artifact_keys_batch(&batch_keys)?;
        prepared_entries.extend(batch.iter().cloned());
        entries.extend(batch);
    }

    for change in other {
        graft::repo::cancellation_checkpoint()?;
        match change.change {
            RepoWorktreeChangeKind::Modified | RepoWorktreeChangeKind::Untracked => {
                let phys = repo.worktree().join(&change.path);
                let (entry, preserve) =
                    prepare_repo_add_file(runtime, file, repo, &current_key, &change.path, &phys)?;
                if preserve {
                    volume_bound.insert(entry.path.clone());
                }
                prepared_entries.push(entry.clone());
                entries.push(entry);
            }
            RepoWorktreeChangeKind::Deleted => {
                let entry = stage_repo_add_deletion(repo, &change.path)?;
                if change.path == current_key {
                    let volume = runtime.volume_open(None, None, None)?;
                    file.switch_volume(&volume.vid)?;
                }
                if let Some(entry) = entry {
                    entries.push(entry);
                }
            }
        }
    }

    repo.stage_index_entries(&prepared_entries)?;
    for entry in &prepared_entries {
        let is_bound = volume_bound.contains(&entry.path);
        if entry.file.is_some() || is_bound {
            preserve_repo_volume_binding(runtime, repo, entry, is_bound)?;
        }
    }
    Ok(entries)
}

fn json_add_outcome_value(
    current_head: &Option<String>,
    current_branch: &Option<String>,
    head: Option<&CommitObject>,
    entries: &[IndexEntry],
) -> Result<serde_json::Value, ErrCtx> {
    let outcome = JsonAddOutcome {
        operation: "add",
        current_head: current_head.clone(),
        current_branch: current_branch.clone(),
        kind: None,
        paths: entries
            .iter()
            .map(|e| json_staged_entry_path_with_head(head, e))
            .collect(),
        status: None,
    };
    serde_json::to_value(&outcome).map_err(|e| ErrCtx::InvalidCommand(e.to_string().into()))
}

fn load_index_stage_maps(
    repo: &Repository,
) -> Result<(HashMap<String, IndexEntry>, BTreeSet<String>), ErrCtx> {
    let index = repo.read_index()?;
    let stage0 = index
        .stage0_entries()
        .map(|e| (e.path.clone(), e.clone()))
        .collect();
    let conflicted = index
        .entries
        .iter()
        .filter(|e| e.stage != IndexStage::Normal)
        .map(|e| e.path.clone())
        .collect();
    Ok((stage0, conflicted))
}

/// Stages an explicit batch of normalized repository-relative paths in one repository transaction.
///
/// Ordinary artifacts are validated against the pre-loaded index/HEAD/ignore state, hashed/stored
/// in parallel, and committed in a single `stage_index_entries` write. Directories, `SQLite`
/// databases, volume-bound paths, and conflicted/edge-case paths flush pending entries and
/// delegate to the existing single-path `run_repo_add` logic to preserve exact semantics.
pub(crate) fn run_repo_add_paths_batch(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    paths: &[String],
    expected_head: Option<&str>,
    force: bool,
) -> Result<Vec<(String, serde_json::Value)>, ErrCtx> {
    if !file.is_idle() {
        return pragma_err!("cannot add while there is an open transaction");
    }
    let repo = repo_for_file(file)?;
    let (current_head, current_branch) = repo_head_and_branch(&repo)?;
    if let Some(expected) = expected_head
        && current_head.as_deref() != Some(expected)
    {
        return pragma_err!(format!(
            "cannot stage because HEAD changed: expected {expected}, found {}",
            current_head.as_deref().unwrap_or("unborn")
        ));
    }

    let current_key = repo.file_key(&file.tag)?;
    let (mut stage0_by_path, mut conflicted_paths) = load_index_stage_maps(&repo)?;
    let head_commit = repo_head_commit(&repo)?;

    enum PathPlan {
        AlreadyStaged(String),
        BatchArtifact(String),
        BatchDeletion(String, IndexEntry),
        ImmediateResult(String, serde_json::Value),
    }

    let mut plans = Vec::with_capacity(paths.len());
    let (mut batch_keys, mut pending_removals) = (Vec::new(), Vec::new());

    let flush_pending = |batch_keys: &mut Vec<String>,
                         removals: &mut Vec<IndexEntry>,
                         plans: &mut [PathPlan]|
     -> Result<(), ErrCtx> {
        if batch_keys.is_empty() && removals.is_empty() {
            return Ok(());
        }
        let prepared = repo.prepare_artifact_keys_batch(batch_keys)?;
        let mut all = Vec::with_capacity(prepared.len() + removals.len());
        all.extend(prepared.iter().cloned());
        all.extend(removals.iter().cloned());
        repo.stage_index_entries(&all)?;

        let mut prepared_iter = prepared.into_iter();
        for plan in plans.iter_mut() {
            let (path, entry) = match plan {
                PathPlan::BatchArtifact(p) => (
                    p.clone(),
                    prepared_iter
                        .next()
                        .expect("batch artifact entry count matches plan"),
                ),
                PathPlan::BatchDeletion(p, e) => (p.clone(), e.clone()),
                _ => continue,
            };
            let value = json_add_outcome_value(
                &current_head,
                &current_branch,
                head_commit.as_ref(),
                std::slice::from_ref(&entry),
            )?;
            *plan = PathPlan::ImmediateResult(path, value);
        }
        batch_keys.clear();
        removals.clear();
        Ok(())
    };

    for path in paths {
        graft::repo::cancellation_checkpoint()?;
        let physical_path = repo.worktree().join(path);
        let metadata = match std::fs::symlink_metadata(&physical_path) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        let staged_entry = stage0_by_path.get(path);
        let in_head_files = head_commit
            .as_ref()
            .is_some_and(|c| c.files.contains_key(path));
        let in_head_arts = head_commit
            .as_ref()
            .is_some_and(|c| c.artifacts.contains_key(path));
        let is_plain_candidate = !conflicted_paths.contains(path)
            && !in_head_files
            && staged_entry.is_none_or(|e| e.file.is_none())
            && path != &current_key;

        if is_plain_candidate
            && metadata.as_ref().is_some_and(|m| m.file_type().is_file())
            && !repo_key_uses_volume_binding(&repo, path)?
            && !is_sqlite_database_path(&physical_path)?
        {
            if let Some(expected_art) = staged_entry.and_then(|s| s.artifact.as_ref())
                && repo.artifact_path_matches_state(&physical_path, expected_art)? == Some(true)
            {
                plans.push(PathPlan::AlreadyStaged(path.clone()));
                continue;
            }
            if !(in_head_arts || staged_entry.is_some() || force) {
                if !repo.path_matches_track_roots(path)? {
                    return pragma_err!(format!("path `{path}` is outside configured track roots"));
                }
                if repo.is_ignored_worktree_path(&physical_path)? {
                    return pragma_err!(format!(
                        "path `{path}` is ignored by .gitignore; pass --force to stage it"
                    ));
                }
            }
            batch_keys.push(path.clone());
            plans.push(PathPlan::BatchArtifact(path.clone()));
            continue;
        }

        if is_plain_candidate
            && metadata.is_none()
            && in_head_arts
            && !repo_key_uses_volume_binding(&repo, path)?
        {
            if staged_entry.is_some_and(|s| s.file.is_none() && s.artifact.is_none()) {
                plans.push(PathPlan::AlreadyStaged(path.clone()));
                continue;
            }
            let entry = IndexEntry {
                path: path.clone(),
                mode: None,
                oid: None,
                stage: IndexStage::Normal,
                file: None,
                artifact: None,
            };
            pending_removals.push(entry.clone());
            plans.push(PathPlan::BatchDeletion(path.clone(), entry));
            continue;
        }

        // Fallback for SQLite files, directories, conflicts, volume-bound, or untracked deletions.
        flush_pending(&mut batch_keys, &mut pending_removals, &mut plans)?;
        let spec = RepoAddSpec {
            all: false,
            force,
            with_status: false,
            expected_head: None,
            kind: None,
            path: Some(PathBuf::from(path)),
        };
        let entries = run_repo_add(runtime, file, &spec)?;
        let value = json_add_outcome_value(
            &current_head,
            &current_branch,
            head_commit.as_ref(),
            &entries,
        )?;
        plans.push(PathPlan::ImmediateResult(path.clone(), value));
        (stage0_by_path, conflicted_paths) = load_index_stage_maps(&repo)?;
    }

    flush_pending(&mut batch_keys, &mut pending_removals, &mut plans)?;

    Ok(plans
        .into_iter()
        .map(|plan| match plan {
            PathPlan::AlreadyStaged(p) => (p, serde_json::json!({ "already_staged": true })),
            PathPlan::ImmediateResult(p, v) => (p, v),
            _ => unreachable!("flush_pending resolves all batch plans"),
        })
        .collect())
}

pub(super) fn stage_repo_add_deletion(
    repo: &Repository,
    key: &str,
) -> Result<Option<IndexEntry>, ErrCtx> {
    if repo_head_commit(repo)?
        .as_ref()
        .is_some_and(|c| c.files.contains_key(key) || c.artifacts.contains_key(key))
    {
        return Ok(Some(repo.stage_file_removal_key(key)?));
    }
    if repo.index_has_key(key)? {
        repo.restore_index_key_from_head(key)?;
        repo.clear_dirty_key(key)?;
        return Ok(None);
    }
    Err(ErrCtx::Repo(RepoErr::PathNotTracked(key.to_string())))
}

pub(super) fn stage_repo_add_file(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    current_key: &str,
    key: &str,
    physical_path: &Path,
) -> Result<IndexEntry, ErrCtx> {
    let (entry, preserve_binding) =
        prepare_repo_add_file(runtime, file, repo, current_key, key, physical_path)?;
    repo.stage_index_entries(std::slice::from_ref(&entry))?;
    preserve_repo_volume_binding(runtime, repo, &entry, preserve_binding)?;
    Ok(entry)
}

fn preserve_repo_volume_binding(
    runtime: &Runtime,
    repo: &Repository,
    entry: &IndexEntry,
    preserve: bool,
) -> Result<(), ErrCtx> {
    if preserve
        && let (Some(expected), Some(bound)) = (
            entry.file.as_ref(),
            repo_file_state_for_key(runtime, repo, &entry.path)?,
        )
        && repo_file_state_content_eq(runtime, &bound, expected)?
    {
        // Keep the volume binding authoritative after a non-materializing checkpoint.
        repo.mark_dirty_key(entry.path.clone())?;
    }
    Ok(())
}

pub(super) fn prepare_repo_add_file(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    current_key: &str,
    key: &str,
    physical_path: &Path,
) -> Result<(IndexEntry, bool), ErrCtx> {
    if key == current_key {
        let state = current_repo_file_state(runtime, file)?;
        return Ok((repo.prepare_file_state_path(&file.tag, state)?, true));
    }
    let key_path = repo.worktree().join(key);
    if repo_key_uses_volume_binding(repo, key)?
        && let Some(state) = repo_file_state_for_key(runtime, repo, key)?
    {
        return Ok((repo.prepare_file_state_path(key_path, state)?, true));
    }
    let base = repo
        .index_files()?
        .get(key)
        .cloned()
        .or(repo.head_file(physical_path)?);
    let is_sqlite = is_sqlite_database_path(physical_path)?;
    if base.is_some() && !is_sqlite {
        return pragma_err!(format!(
            "[graft:add:sqlite-analysis-failed] tracked SQLite path `{key}` is corrupt or contains non-SQLite content; the index was not changed"
        ));
    }
    if is_sqlite {
        let (state, prepared) = prepare_cached_physical_sqlite_file_state(
            runtime,
            repo,
            key,
            physical_path,
            base.as_ref(),
        )?;
        tracing::debug!(
            key,
            page_hash_cache_hit = prepared.page_hash_cache_hit(),
            "prepared repository SQLite stage"
        );
        file.cache_prepared_sqlite_stage(key.to_string(), prepared);
        Ok((repo.prepare_file_state_path(key_path, state)?, false))
    } else if let Some(state) = repo_file_state_for_key(runtime, repo, key)? {
        Ok((repo.prepare_file_state_path(key_path, state)?, true))
    } else {
        Ok((repo.prepare_artifact_path(physical_path)?, false))
    }
}

pub(super) fn collect_repo_add_directory_files(
    repo: &Repository,
    dir: &Path,
    force: bool,
    out: &mut BTreeSet<String>,
) -> Result<(), ErrCtx> {
    for entry in std::fs::read_dir(dir)? {
        graft::repo::cancellation_checkpoint()?;
        let entry = entry?;
        let path = entry.path();
        if repo.is_internal_worktree_path(&path) {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_dir() && (force || !repo.is_ignored_worktree_path(&path)?) {
            collect_repo_add_directory_files(repo, &path, force, out)?;
        } else if ft.is_file()
            && (force || !repo.is_ignored_worktree_path(&path)?)
            && !is_sqlite_sidecar_path(&path)
        {
            out.insert(repo.file_key(&path)?);
        }
    }
    Ok(())
}

pub(super) fn ignored_add_path_error<T>(repo: &Repository, path: &Path) -> Result<T, ErrCtx> {
    pragma_err!(format!(
        "path `{}` is ignored; use `--force` to add it",
        repo.file_key(path)?
    ))
}

fn format_verb_paths<'a>(verb: &str, mut paths: impl ExactSizeIterator<Item = &'a str>) -> String {
    let len = paths.len();
    if len == 1 {
        return format!("{verb} {}", paths.next().unwrap());
    }
    let mut output = format!("{verb} {len} paths");
    for path in paths {
        output.push_str("\n  ");
        output.push_str(path);
    }
    output
}

pub(super) fn format_added_entries(entries: &[IndexEntry]) -> String {
    format_verb_paths("Added", entries.iter().map(|e| e.path.as_str()))
}

pub(super) fn run_repo_remove(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    spec: &RepoRemoveSpec,
) -> Result<Vec<JsonPathAction>, ErrCtx> {
    if !file.is_idle() {
        return pragma_err!("cannot remove while there is an open transaction");
    }
    let repo = repo_for_file(file)?;
    if let Some(path) = spec.path.as_deref() {
        stage_repo_remove_path(runtime, file, &repo, path, spec.cached)
    } else {
        let key = repo.file_key(&file.tag)?;
        Ok(vec![stage_repo_remove_key(
            runtime,
            file,
            &repo,
            &key,
            spec.cached,
        )?])
    }
}

pub(super) fn stage_repo_remove_path(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    path: &Path,
    cached: bool,
) -> Result<Vec<JsonPathAction>, ErrCtx> {
    let physical_path = repo_input_path(repo, path);
    match std::fs::symlink_metadata(&physical_path) {
        Ok(meta) if meta.is_dir() => {
            let dir_key = repo_directory_key(repo, &physical_path)?;
            let removed = stage_repo_remove_directory(runtime, file, repo, &dir_key, cached)?;
            if removed.is_empty() {
                let display = if dir_key.is_empty() {
                    ".".to_string()
                } else {
                    dir_key
                };
                Err(ErrCtx::Repo(RepoErr::PathNotTracked(display)))
            } else {
                Ok(removed)
            }
        }
        Ok(meta) if meta.is_file() => {
            let (key, _) = repo_physical_path_arg(repo, path)?;
            Ok(vec![stage_repo_remove_key(
                runtime, file, repo, &key, cached,
            )?])
        }
        Ok(_) => pragma_err!(format!(
            "path `{}` is not a regular file or directory",
            physical_path.display()
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let key = repo.file_key(&physical_path)?;
            Ok(vec![stage_repo_remove_key(
                runtime, file, repo, &key, cached,
            )?])
        }
        Err(err) => Err(err.into()),
    }
}

pub(super) fn stage_repo_remove_directory(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    directory_key: &str,
    cached: bool,
) -> Result<Vec<JsonPathAction>, ErrCtx> {
    tracked_repo_keys_under_directory(repo, directory_key)?
        .into_iter()
        .map(|key| stage_repo_remove_key(runtime, file, repo, &key, cached))
        .collect()
}

pub(super) fn tracked_repo_keys_under_directory(
    repo: &Repository,
    directory_key: &str,
) -> Result<Vec<String>, ErrCtx> {
    let keys: BTreeSet<String> = repo
        .index_files()?
        .into_keys()
        .chain(repo.index_artifacts()?.into_keys())
        .filter(|key| repo_key_is_under_directory(key, directory_key))
        .collect();
    Ok(keys.into_iter().collect())
}

pub(super) fn repo_key_is_under_directory(key: &str, directory_key: &str) -> bool {
    directory_key.is_empty()
        || key == directory_key
        || key
            .strip_prefix(directory_key)
            .is_some_and(|s| s.starts_with('/'))
}

fn canonical_repo_dir(repo: &Repository, path: &Path) -> Result<(PathBuf, String), ErrCtx> {
    let directory = std::fs::canonicalize(path)?;
    let relative = directory.strip_prefix(repo.worktree()).map_err(|_| {
        ErrCtx::Repo(RepoErr::PathOutsideWorktree {
            path: directory.clone(),
            worktree: repo.worktree().to_path_buf(),
        })
    })?;
    let key = relative
        .to_str()
        .map(|p| p.replace('\\', "/"))
        .ok_or_else(|| ErrCtx::Repo(RepoErr::NonUtf8Path(relative.to_path_buf())))?;
    Ok((directory, key))
}

pub(super) fn repo_directory_key(repo: &Repository, path: &Path) -> Result<String, ErrCtx> {
    Ok(canonical_repo_dir(repo, path)?.1)
}

fn remove_key_action(
    repo: &Repository,
    key: &str,
    target: &Path,
    physical_path: &Path,
    cached: bool,
    remove_physical: bool,
) -> Result<JsonPathAction, ErrCtx> {
    let stage_removal = || {
        if cached {
            repo.stage_file_removal_key(key)
        } else {
            repo.stage_file_removal(target)
        }
    };
    if repo.head_file(target)?.is_some() {
        if remove_physical {
            remove_physical_sqlite_file(repo, key, physical_path)?;
        }
        let entry = stage_removal()?;
        return Ok(json_path_action(
            entry.path,
            RepoTrackedPathKind::SqliteDatabase,
            RepoPathStorage::SqliteSnapshot,
            "staged",
        ));
    }
    if let Some(art) = repo.head_artifact(target)? {
        if remove_physical {
            remove_physical_artifact_file(physical_path)?;
        }
        let entry = stage_removal()?;
        return Ok(json_path_action(
            entry.path,
            artifact_checkout_path_kind(&art),
            artifact_checkout_path_storage(&art),
            "staged",
        ));
    }
    let has_index = if cached {
        repo.index_has_key(key)?
    } else {
        repo.index_has_entry(physical_path)?
    };
    if has_index {
        let (kind, storage) = index_path_descriptor(repo, key)?;
        if remove_physical {
            remove_physical_artifact_file(physical_path)?;
        }
        let path = if cached {
            repo.restore_index_key_from_head(key)?
        } else {
            repo.restore_index_path_from_head(physical_path)?
        };
        return Ok(json_path_action(path, kind, storage, "removed"));
    }
    Err(ErrCtx::Repo(RepoErr::PathNotTracked(key.to_string())))
}

pub(super) fn stage_repo_remove_key(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    key: &str,
    cached: bool,
) -> Result<JsonPathAction, ErrCtx> {
    if cached {
        return stage_repo_remove_cached_key(repo, key);
    }
    let is_current = key == repo.file_key(&file.tag)?;
    let physical_path = repo.worktree().join(key);
    let target: &Path = if is_current {
        Path::new(&file.tag)
    } else {
        &physical_path
    };
    let action = remove_key_action(repo, key, target, &physical_path, false, !is_current)?;
    if is_current {
        let volume = runtime.volume_open(None, None, None)?;
        file.switch_volume(&volume.vid)?;
        repo.clear_dirty_key(key)?;
    }
    Ok(action)
}

pub(super) fn stage_repo_remove_cached_key(
    repo: &Repository,
    key: &str,
) -> Result<JsonPathAction, ErrCtx> {
    let physical_path = repo.worktree().join(key);
    remove_key_action(repo, key, &physical_path, &physical_path, true, false)
}

pub(super) fn index_path_descriptor(
    repo: &Repository,
    key: &str,
) -> Result<(RepoTrackedPathKind, RepoPathStorage), ErrCtx> {
    if repo.index_files()?.contains_key(key) {
        return Ok((
            RepoTrackedPathKind::SqliteDatabase,
            RepoPathStorage::SqliteSnapshot,
        ));
    }
    if let Some(art) = repo.index_artifacts()?.get(key) {
        return Ok((
            artifact_checkout_path_kind(art),
            artifact_checkout_path_storage(art),
        ));
    }
    Ok((RepoTrackedPathKind::BinaryFile, RepoPathStorage::Inline))
}

pub(super) fn format_removed_paths(paths: &[JsonPathAction]) -> String {
    format_verb_paths("Removed", paths.iter().map(|p| p.path.as_str()))
}

fn remove_regular_file(path: &Path, is_sqlite: bool) -> Result<(), ErrCtx> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            let kind = if is_sqlite {
                "SQLite database file"
            } else {
                "file"
            };
            pragma_err!(format!("path `{}` is not a regular {kind}", path.display()))
        }
        Ok(_) => {
            if is_sqlite {
                let mut guard = prepare_sqlite_path_for_replacement(path)?;
                guard.release_for_filesystem_change();
            }
            std::fs::remove_file(path)?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn remove_physical_sqlite_file(
    repo: &Repository,
    key: &str,
    path: &Path,
) -> Result<(), ErrCtx> {
    if repo.head_file(path)?.is_none() {
        return Err(ErrCtx::Repo(RepoErr::PathNotTracked(key.to_string())));
    }
    remove_regular_file(path, true)
}

pub(super) fn remove_physical_artifact_file(path: &Path) -> Result<(), ErrCtx> {
    remove_regular_file(path, false)
}
