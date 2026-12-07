use super::*;
use sha2::{Digest, Sha256};

const SQLITE_WRITE_BUFFER_BYTES: usize = 2 * 1024 * 1024;
static CHECKOUT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn json_checkout_outcome(
    repo: &Repository,
    target: String,
    path: Option<String>,
    paths: Vec<String>,
    path_details: Vec<JsonPathDetail>,
) -> Result<JsonCheckoutOutcome, ErrCtx> {
    let (current_head, current_branch) = repo_head_and_branch(repo)?;
    Ok(JsonCheckoutOutcome {
        operation: "checkout",
        current_head: current_head.clone(),
        current_branch: current_branch.clone(),
        head: current_head,
        branch: current_branch,
        target,
        path,
        paths,
        path_details,
    })
}

fn sqlite_path_detail(path: impl Into<String>) -> JsonPathDetail {
    json_path_detail(
        path.into(),
        RepoTrackedPathKind::SqliteDatabase,
        RepoPathStorage::SqliteSnapshot,
    )
}

fn artifact_path_detail(path: impl Into<String>, state: &CommitArtifactState) -> JsonPathDetail {
    json_path_detail(
        path.into(),
        artifact_checkout_path_kind(state),
        artifact_checkout_path_storage(state),
    )
}

fn commit_key_path_detail(commit: &graft::repo::CommitObject, key: &str) -> Option<JsonPathDetail> {
    if commit.files.contains_key(key) {
        Some(sqlite_path_detail(key))
    } else {
        commit
            .artifacts
            .get(key)
            .map(|state| artifact_path_detail(key, state))
    }
}

fn ensure_regular_sqlite_file(path: &Path) -> Result<(), ErrCtx> {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && !metadata.file_type().is_file()
    {
        return Err(ErrCtx::InvalidCommand(
            format!(
                "path `{}` is not a regular SQLite database file",
                path.display()
            )
            .into(),
        ));
    }
    Ok(())
}

fn ensure_parent_dir(path: &Path) -> Result<&Path, ErrCtx> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    Ok(parent)
}

fn next_temp_path(parent: &Path, prefix: &str) -> PathBuf {
    let seq = CHECKOUT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{prefix}-{}-{seq}", std::process::id()))
}

pub(super) fn run_repo_checkout(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    spec: RepoCheckoutSpec,
) -> Result<JsonCheckoutOutcome, ErrCtx> {
    if !file.is_idle() {
        return pragma_err!("cannot checkout while there is an open transaction");
    }
    let repo = repo_for_file(file)?;
    match spec {
        RepoCheckoutSpec::Detach { rev, force } => {
            let plan = repo.plan_detach(&rev)?;
            if repo_has_work_in_progress_for_file(runtime, file, &repo)? {
                if force {
                    repo.discard_work_in_progress()?;
                } else {
                    return pragma_err!("cannot checkout with staged or unstaged changes");
                }
            }
            if !force {
                ensure_checkout_plan_preserves_untracked_paths(runtime, file, &repo, &plan)?;
            }
            verify_repo_checkout_plan(runtime, &plan, None)?;
            let previous_files = current_repo_files_for_checkout(&repo)?;
            let previous_artifacts = current_repo_artifacts_for_checkout(&repo)?;
            let mut guards = preflight_workspace_checkout(&repo, &plan, &previous_files)?;
            let id = repo.apply_detach_plan(&rev, &plan)?;
            release_sqlite_guards_for_filesystem_change(&mut guards);
            checkout_repo_plan(
                runtime,
                file,
                &repo,
                &plan,
                &previous_files,
                &previous_artifacts,
                None,
            )?;
            json_checkout_outcome(&repo, id, None, Vec::new(), Vec::new())
        }
        RepoCheckoutSpec::Path { rev, path } => {
            let path = repo_path_arg(&repo, &path)?;
            checkout_repo_path_from_revision(runtime, file, &repo, &rev, &path)
        }
    }
}

pub(super) fn checkout_repo_path_from_revision(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    rev: &str,
    path: &str,
) -> Result<JsonCheckoutOutcome, ErrCtx> {
    match checkout_repo_key_from_revision(runtime, file, repo, rev, path) {
        Ok((target, detail)) => {
            let path = detail.path.clone();
            json_checkout_outcome(repo, target, Some(path), Vec::new(), vec![detail])
        }
        Err(ErrCtx::Repo(graft::repo::RepoErr::PathNotFoundInRevision { .. })) => {
            let target = repo.resolve_revision(rev)?;
            let commit = repo.read_commit(&target)?;
            let keys = checkout_keys_for_revision_pathspec(repo, &commit, path)?;
            if keys.is_empty() {
                return Err(ErrCtx::Repo(graft::repo::RepoErr::PathNotFoundInRevision {
                    path: path.to_string(),
                    rev: rev.to_string(),
                }));
            }
            let checkout_keys: BTreeSet<String> = keys
                .iter()
                .filter(|k| commit.files.contains_key(*k) || commit.artifacts.contains_key(*k))
                .cloned()
                .collect();
            ensure_checkout_keys_preserve_untracked_paths(runtime, file, repo, &checkout_keys)?;
            let mut checked_out = Vec::with_capacity(keys.len());
            let mut path_details = Vec::with_capacity(keys.len());
            for key in keys {
                let detail = if checkout_keys.contains(&key) {
                    checkout_repo_key_from_revision(runtime, file, repo, rev, &key)?.1
                } else {
                    let detail = current_key_path_detail(repo, &key)?;
                    stage_checkout_deletion_for_key(runtime, file, repo, &key)?;
                    detail
                };
                checked_out.push(detail.path.clone());
                path_details.push(detail);
            }
            json_checkout_outcome(repo, target, None, checked_out, path_details)
        }
        Err(err) => Err(err),
    }
}

pub(super) fn checkout_repo_key_from_revision(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    rev: &str,
    key: &str,
) -> Result<(String, JsonPathDetail), ErrCtx> {
    let current_key = repo.file_key(&file.tag)?;
    match repo.plan_checkout_file_key_from_revision(rev, key.to_string()) {
        Ok(plan) => {
            ensure_checkout_key_preserves_untracked_path(runtime, file, repo, &plan.path)?;
            hydrate_repo_file_state(runtime, &plan.state, None)?;
            let outcome = repo.apply_checkout_file_plan(&plan)?;
            if outcome.path == current_key {
                checkout_repo_file_state(runtime, file, &outcome.state, None)?;
            } else {
                checkout_repo_file_state_to_key(
                    runtime,
                    repo,
                    &outcome.path,
                    &outcome.state,
                    None,
                )?;
            }
            Ok((outcome.target, sqlite_path_detail(outcome.path)))
        }
        Err(graft::repo::RepoErr::PathNotFoundInRevision { .. }) => {
            let plan = repo.plan_checkout_artifact_key_from_revision(rev, key.to_string())?;
            ensure_checkout_key_preserves_untracked_path(runtime, file, repo, &plan.path)?;
            let outcome = repo.apply_checkout_artifact_plan(&plan)?;
            if outcome.path == current_key {
                let volume = runtime.volume_open(None, None, None)?;
                file.switch_volume(&volume.vid)?;
            }
            repo.materialize_artifact_key(&outcome.path, &outcome.state)?;
            Ok((
                outcome.target,
                artifact_path_detail(outcome.path, &outcome.state),
            ))
        }
        Err(err) => Err(err.into()),
    }
}

pub(super) fn json_path_detail(
    path: String,
    kind: RepoTrackedPathKind,
    storage: RepoPathStorage,
) -> JsonPathDetail {
    JsonPathDetail {
        path,
        kind: repo_tracked_path_kind_json_label(kind),
        storage: repo_path_storage_json_label(storage),
    }
}

pub(super) fn artifact_checkout_path_kind(state: &CommitArtifactState) -> RepoTrackedPathKind {
    match state {
        CommitArtifactState::File { kind, .. } | CommitArtifactState::LargeFile { kind, .. } => {
            *kind
        }
    }
}

pub(super) fn artifact_checkout_path_storage(state: &CommitArtifactState) -> RepoPathStorage {
    match state {
        CommitArtifactState::File { .. } => RepoPathStorage::Inline,
        CommitArtifactState::LargeFile { .. } => RepoPathStorage::External,
    }
}

pub(super) fn current_key_path_detail(
    repo: &Repository,
    key: &str,
) -> Result<JsonPathDetail, ErrCtx> {
    if repo.index_files()?.contains_key(key) {
        return Ok(sqlite_path_detail(key));
    }
    if let Some(state) = repo.index_artifacts()?.get(key) {
        return Ok(artifact_path_detail(key, state));
    }
    match repo.show_revision("HEAD") {
        Ok(commit) => {
            if let Some(detail) = commit_key_path_detail(&commit, key) {
                return Ok(detail);
            }
        }
        Err(graft::repo::RepoErr::UnbornHead) => {}
        Err(err) => return Err(err.into()),
    }
    Ok(json_path_detail(
        key.to_string(),
        RepoTrackedPathKind::BinaryFile,
        RepoPathStorage::Inline,
    ))
}

fn checkout_keys_for_revision_pathspec(
    repo: &Repository,
    commit: &graft::repo::CommitObject,
    filter: &str,
) -> Result<Vec<String>, ErrCtx> {
    let mut keys = BTreeSet::new();
    keys.extend(
        commit
            .files
            .keys()
            .chain(commit.artifacts.keys())
            .filter(|k| repo_key_matches_filter(k, filter))
            .cloned(),
    );
    keys.extend(
        repo.index_files()?
            .keys()
            .chain(repo.index_artifacts()?.keys())
            .filter(|k| repo_key_matches_filter(k, filter))
            .cloned(),
    );
    Ok(keys.into_iter().collect())
}

fn stage_checkout_deletion_for_key(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    key: &str,
) -> Result<(), ErrCtx> {
    let is_current = key == repo.file_key(&file.tag)?;
    if !is_current {
        remove_materialized_repo_file(repo, key)?;
    }
    if !head_has_repo_key(repo, key)? && repo.index_has_key(key)? {
        repo.restore_index_key_from_head(key)?;
    } else {
        repo.stage_file_removal_key(key)?;
    }
    if is_current {
        let volume = runtime.volume_open(None, None, None)?;
        file.switch_volume(&volume.vid)?;
    }
    Ok(())
}

fn head_has_repo_key(repo: &Repository, key: &str) -> Result<bool, ErrCtx> {
    match repo.show_revision("HEAD") {
        Ok(commit) => Ok(commit.files.contains_key(key) || commit.artifacts.contains_key(key)),
        Err(graft::repo::RepoErr::UnbornHead) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn format_checkout_outcome(outcome: &JsonCheckoutOutcome) -> String {
    let short = &outcome.target[..outcome.target.len().min(12)];
    match &outcome.path {
        Some(path) => format!("Checked out {path} from {short}"),
        None if !outcome.paths.is_empty() => {
            let mut out = format!("Checked out {} paths from {short}", outcome.paths.len());
            for path in &outcome.paths {
                out.push_str("\n  ");
                out.push_str(path);
            }
            out
        }
        None => format!("HEAD detached at {short}"),
    }
}

pub(super) fn run_repo_reset(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    rev: &str,
    mode: ResetMode,
) -> Result<RepoResetCommandOutcome, ErrCtx> {
    if !file.is_idle() {
        return pragma_err!("cannot reset while there is an open transaction");
    }
    let repo = repo_for_file(file)?;
    let current_state = current_repo_file_state(runtime, file)?;
    let old_head_state = repo.head_file(&file.tag)?;
    let had_staged_changes = repo.has_staged_changes()?;
    let mut plan = repo.plan_reset(rev, mode)?;
    let is_hard = matches!(mode, ResetMode::Hard);

    let (previous_files, previous_artifacts, reset_paths, mut guards) = if is_hard {
        plan.checkout = prepare_repo_checkout_plan_with_hash_policy(
            runtime,
            &plan.checkout,
            None,
            SnapshotHashPolicy::AllowHydratedMismatch,
        )?;
        verify_repo_checkout_plan(runtime, &plan.checkout, None)?;
        let prev_files = current_repo_files_for_checkout(&repo)?;
        let prev_artifacts = current_repo_artifacts_for_checkout(&repo)?;
        let paths = checkout_plan_path_actions(&plan.checkout, &prev_files, &prev_artifacts);
        let guards = preflight_workspace_checkout(&repo, &plan.checkout, &prev_files)?;
        (prev_files, prev_artifacts, paths, Some(guards))
    } else {
        (BTreeMap::new(), BTreeMap::new(), Vec::new(), None)
    };

    let outcome = repo.apply_reset_plan(&plan)?;
    match mode {
        ResetMode::Soft => {
            if !had_staged_changes && let Some(old_head) = &old_head_state {
                if repo.head_file(&file.tag)?.as_ref() != Some(old_head) {
                    repo.stage_file_state_path(&file.tag, old_head.clone())?;
                }
                if &current_state != old_head {
                    repo.mark_dirty_path(&file.tag)?;
                }
            }
        }
        ResetMode::Mixed => {
            if repo.head_file(&file.tag)?.as_ref() == Some(&current_state) {
                repo.clear_dirty_path(&file.tag)?;
            } else {
                repo.mark_dirty_path(&file.tag)?;
            }
        }
        ResetMode::Hard => {
            if let Some(guards) = guards.as_mut() {
                release_sqlite_guards_for_filesystem_change(guards);
            }
            checkout_repo_plan(
                runtime,
                file,
                &repo,
                &plan.checkout,
                &previous_files,
                &previous_artifacts,
                None,
            )?;
        }
    }

    Ok(RepoResetCommandOutcome {
        outcome,
        branch: repo.current_branch()?,
        paths: reset_paths,
    })
}

pub(super) fn checkout_plan_path_actions(
    plan: &CheckoutPlan,
    previous_files: &BTreeMap<String, CommitFileState>,
    previous_artifacts: &BTreeMap<String, CommitArtifactState>,
) -> Vec<JsonPathAction> {
    let mut paths = BTreeMap::new();
    for path in plan.files.keys() {
        paths.insert(
            path.clone(),
            json_path_action(
                path.clone(),
                RepoTrackedPathKind::SqliteDatabase,
                RepoPathStorage::SqliteSnapshot,
                "checked_out",
            ),
        );
    }
    for (path, state) in &plan.artifacts {
        paths.insert(
            path.clone(),
            json_path_action(
                path.clone(),
                artifact_checkout_path_kind(state),
                artifact_checkout_path_storage(state),
                "checked_out",
            ),
        );
    }
    for path in previous_files.keys() {
        if !plan.files.contains_key(path) && !plan.artifacts.contains_key(path) {
            paths.insert(
                path.clone(),
                json_path_action(
                    path.clone(),
                    RepoTrackedPathKind::SqliteDatabase,
                    RepoPathStorage::SqliteSnapshot,
                    "removed",
                ),
            );
        }
    }
    for (path, state) in previous_artifacts {
        if !plan.files.contains_key(path) && !plan.artifacts.contains_key(path) {
            paths.insert(
                path.clone(),
                json_path_action(
                    path.clone(),
                    artifact_checkout_path_kind(state),
                    artifact_checkout_path_storage(state),
                    "removed",
                ),
            );
        }
    }
    paths.into_values().collect()
}

pub(super) fn merge_path_actions(
    repo: &Repository,
    outcome: &MergeOutcome,
    fast_forward_plan: Option<&CheckoutPlan>,
    previous_files: &BTreeMap<String, CommitFileState>,
    previous_artifacts: &BTreeMap<String, CommitArtifactState>,
) -> Result<Vec<JsonPathAction>, ErrCtx> {
    let mut paths = BTreeMap::new();
    match outcome {
        MergeOutcome::FastForward { .. } => {
            if let Some(plan) = fast_forward_plan {
                return Ok(checkout_plan_path_actions(
                    plan,
                    previous_files,
                    previous_artifacts,
                ));
            }
        }
        MergeOutcome::Merged { staged, conflicted, .. } => {
            let materialized = conflicted.is_empty();
            let index = repo.read_index()?;
            let stage0: BTreeMap<_, _> = index
                .stage0_entries()
                .map(|e| (e.path.clone(), e.clone()))
                .collect();
            for path in staged {
                let Some(entry) = stage0.get(path) else {
                    continue;
                };
                let (kind, storage, action) = if entry.file.is_some() {
                    (
                        RepoTrackedPathKind::SqliteDatabase,
                        RepoPathStorage::SqliteSnapshot,
                        if materialized {
                            "checked_out"
                        } else {
                            "staged"
                        },
                    )
                } else if let Some(state) = &entry.artifact {
                    (
                        artifact_checkout_path_kind(state),
                        artifact_checkout_path_storage(state),
                        if materialized {
                            "checked_out"
                        } else {
                            "staged"
                        },
                    )
                } else {
                    let (kind, storage) =
                        previous_path_descriptor(path, previous_files, previous_artifacts);
                    (
                        kind,
                        storage,
                        if materialized { "removed" } else { "staged" },
                    )
                };
                paths.insert(
                    path.clone(),
                    json_path_action(path.clone(), kind, storage, action),
                );
            }
            for path in conflicted {
                paths.insert(
                    path.clone(),
                    json_path_action(
                        path.clone(),
                        conflict_path_kind(repo, path)?,
                        conflict_path_storage(repo, path)?,
                        "conflicted",
                    ),
                );
            }
        }
        MergeOutcome::AlreadyUpToDate { .. } => {}
    }
    Ok(paths.into_values().collect())
}

fn previous_path_descriptor(
    path: &str,
    previous_files: &BTreeMap<String, CommitFileState>,
    previous_artifacts: &BTreeMap<String, CommitArtifactState>,
) -> (RepoTrackedPathKind, RepoPathStorage) {
    if previous_files.contains_key(path) {
        (
            RepoTrackedPathKind::SqliteDatabase,
            RepoPathStorage::SqliteSnapshot,
        )
    } else if let Some(state) = previous_artifacts.get(path) {
        (
            artifact_checkout_path_kind(state),
            artifact_checkout_path_storage(state),
        )
    } else {
        (RepoTrackedPathKind::BinaryFile, RepoPathStorage::Inline)
    }
}

pub(super) fn json_path_action(
    path: String,
    kind: RepoTrackedPathKind,
    storage: RepoPathStorage,
    action: &'static str,
) -> JsonPathAction {
    JsonPathAction {
        path,
        kind: repo_tracked_path_kind_json_label(kind),
        storage: repo_path_storage_json_label(storage),
        action,
    }
}

pub(super) fn checkout_repo_head(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    remote: Option<Arc<Remote>>,
) -> Result<(), ErrCtx> {
    if let Some(state) = repo.head_file(&file.tag)? {
        checkout_repo_file_state(runtime, file, &state, remote)?;
    } else {
        let volume = runtime.volume_open(None, None, None)?;
        file.switch_volume(&volume.vid)?;
    }
    Ok(())
}

pub(super) fn checkout_repo_plan(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    plan: &CheckoutPlan,
    previous_files: &BTreeMap<String, CommitFileState>,
    previous_artifacts: &BTreeMap<String, CommitArtifactState>,
    remote: Option<Arc<Remote>>,
) -> Result<(), ErrCtx> {
    WorkspaceCheckout::new(runtime, file, repo)?.apply(
        plan,
        previous_files,
        previous_artifacts,
        remote,
        false,
    )
}

struct WorkspaceCheckout<'a> {
    runtime: &'a Runtime,
    file: &'a mut RepositorySessionContext,
    repo: &'a Repository,
    current_key: String,
}

impl<'a> WorkspaceCheckout<'a> {
    fn new(
        runtime: &'a Runtime,
        file: &'a mut RepositorySessionContext,
        repo: &'a Repository,
    ) -> Result<Self, ErrCtx> {
        let current_key = repo.file_key(&file.tag)?;
        Ok(Self { runtime, file, repo, current_key })
    }

    fn apply(
        &mut self,
        plan: &CheckoutPlan,
        previous_files: &BTreeMap<String, CommitFileState>,
        previous_artifacts: &BTreeMap<String, CommitArtifactState>,
        remote: Option<Arc<Remote>>,
        clean_previous_worktree: bool,
    ) -> Result<(), ErrCtx> {
        let bindings = prepare_workspace_bindings(self.runtime, plan, remote)?;
        let previous_bindings = self.previous_bindings(plan, previous_files)?;
        let backups = WorkspacePhysicalBackups::stage(self.repo, plan, previous_files)?;

        let materialized = match self.materialize_sqlite_projections(
            plan,
            previous_files,
            &backups,
            clean_previous_worktree,
        ) {
            Ok(m) => m,
            Err(err) => {
                backups.restore();
                return Err(err);
            }
        };
        if let Err(err) = self.repo.materialize_artifact_checkout(
            &plan.artifacts,
            previous_artifacts,
            &plan.files,
        ) {
            backups.restore();
            return Err(err.into());
        }
        if let Err(err) = self.apply_bindings(plan, previous_files, &bindings) {
            if let Err(rb_err) = self.repo.materialize_artifact_checkout(
                previous_artifacts,
                &plan.artifacts,
                previous_files,
            ) {
                tracing::error!("failed to restore workspace artifacts: {rb_err}");
            }
            self.restore_bindings(&previous_bindings);
            backups.restore();
            return Err(err);
        }
        let sqlite_keys = workspace_sqlite_keys(plan, previous_files);
        if !sqlite_keys.is_empty() {
            self.repo
                .clear_dirty_keys(sqlite_keys.iter().map(String::as_str))?;
        }
        for (key, state, file_info) in materialized {
            if let Some(hashes) = file_info.page_hashes {
                store_sqlite_page_hash_cache(self.repo, &key, &state, &hashes);
            }
            if let Some(fingerprint) = file_info.fingerprint {
                record_verified_worktree_diff_probe(
                    self.repo,
                    &key,
                    &self.repo.worktree().join(&key),
                    &state,
                    fingerprint,
                );
            }
        }
        backups.discard();
        Ok(())
    }

    fn materialize_sqlite_projections(
        &self,
        plan: &CheckoutPlan,
        previous_files: &BTreeMap<String, CommitFileState>,
        backups: &WorkspacePhysicalBackups,
        clean_previous_worktree: bool,
    ) -> Result<Vec<(String, CommitFileState, MaterializedSqliteFile)>, ErrCtx> {
        if !self.repo.config()?.worktree.materialize_sqlite {
            return Ok(Vec::new());
        }
        let mut materialized = Vec::with_capacity(plan.files.len());
        for (key, state) in &plan.files {
            let destination = self.repo.worktree().join(key);
            let file_info = if clean_previous_worktree
                && let (Some(previous), Some(backup)) =
                    (previous_files.get(key), backups.backup_for(&destination))
                && let Some(patched) = try_patch_repo_file_state_from_backup(
                    self.runtime,
                    self.repo,
                    key,
                    previous,
                    state,
                    backup,
                    &destination,
                )? {
                patched
            } else {
                write_repo_file_state_to_path_for_checkout(self.runtime, state, &destination)?
            };
            materialized.push((key.clone(), state.clone(), file_info));
        }
        Ok(materialized)
    }

    fn previous_bindings(
        &self,
        plan: &CheckoutPlan,
        previous_files: &BTreeMap<String, CommitFileState>,
    ) -> Result<BTreeMap<String, Option<VolumeId>>, ErrCtx> {
        workspace_sqlite_keys(plan, previous_files)
            .into_iter()
            .map(|key| {
                let tag = workspace_sqlite_tag(self.repo, &key);
                Ok((key, self.runtime.tag_get(&tag)?))
            })
            .collect()
    }

    fn apply_bindings(
        &mut self,
        plan: &CheckoutPlan,
        previous_files: &BTreeMap<String, CommitFileState>,
        bindings: &BTreeMap<String, VolumeId>,
    ) -> Result<(), ErrCtx> {
        for key in workspace_sqlite_keys(plan, previous_files) {
            if let Some(vid) = bindings.get(&key) {
                self.replace_binding(&key, vid)?;
            } else {
                self.remove_binding(&key)?;
            }
        }
        Ok(())
    }

    fn replace_binding(&mut self, key: &str, vid: &VolumeId) -> Result<(), ErrCtx> {
        if key == self.current_key {
            self.file.switch_volume(vid)
        } else {
            self.runtime
                .tag_replace(&workspace_sqlite_tag(self.repo, key), vid.clone())?;
            Ok(())
        }
    }

    fn remove_binding(&mut self, key: &str) -> Result<(), ErrCtx> {
        if key == self.current_key {
            self.file.clear_volume_binding()
        } else {
            self.runtime
                .tag_delete(&workspace_sqlite_tag(self.repo, key))?;
            Ok(())
        }
    }

    fn restore_bindings(&mut self, bindings: &BTreeMap<String, Option<VolumeId>>) {
        for (key, vid) in bindings {
            let result = match vid {
                Some(vid) => self.replace_binding(key, vid),
                None => self.remove_binding(key),
            };
            if let Err(err) = result {
                tracing::error!(
                    path = key,
                    "failed to restore workspace SQLite binding: {err}"
                );
            }
        }
    }
}

fn prepare_workspace_bindings(
    runtime: &Runtime,
    plan: &CheckoutPlan,
    remote: Option<Arc<Remote>>,
) -> Result<BTreeMap<String, VolumeId>, ErrCtx> {
    let mut bindings = BTreeMap::new();
    for (key, state) in &plan.files {
        hydrate_repo_file_state(runtime, state, remote.clone())?;
        bindings.insert(key.clone(), repo_file_state_volume(runtime, state)?);
    }
    Ok(bindings)
}

fn workspace_sqlite_keys(
    plan: &CheckoutPlan,
    previous_files: &BTreeMap<String, CommitFileState>,
) -> BTreeSet<String> {
    plan.files
        .keys()
        .chain(previous_files.keys())
        .cloned()
        .collect()
}

fn workspace_sqlite_tag(repo: &Repository, key: &str) -> String {
    repo.worktree().join(key).to_string_lossy().into_owned()
}

pub(super) fn preflight_workspace_checkout(
    repo: &Repository,
    plan: &CheckoutPlan,
    previous_files: &BTreeMap<String, CommitFileState>,
) -> Result<Vec<SqliteReplacementGuard>, ErrCtx> {
    let mut guards = Vec::new();
    for key in workspace_sqlite_keys(plan, previous_files) {
        let path = repo.worktree().join(&key);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => {
                guards.push(prepare_sqlite_path_for_replacement(&path)?);
            }
            Ok(_) => {
                return pragma_err!(format!(
                    "path `{}` is not a regular SQLite database file",
                    path.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    for state in plan.artifacts.values() {
        repo.verify_artifact_state(state)?;
    }
    Ok(guards)
}

pub(super) fn release_sqlite_guards_for_filesystem_change(guards: &mut [SqliteReplacementGuard]) {
    for guard in guards {
        guard.release_for_filesystem_change();
    }
}

struct WorkspacePhysicalBackups {
    root: Option<PathBuf>,
    entries: Vec<(PathBuf, Option<PathBuf>)>,
}

impl WorkspacePhysicalBackups {
    fn stage(
        repo: &Repository,
        plan: &CheckoutPlan,
        previous_files: &BTreeMap<String, CommitFileState>,
    ) -> Result<Self, ErrCtx> {
        let mut backups = Self { root: None, entries: Vec::new() };
        for key in workspace_sqlite_keys(plan, previous_files) {
            let path = repo.worktree().join(key);
            if !path.is_file() {
                backups.entries.push((path, None));
                continue;
            }
            let root = backups.root(repo)?;
            let backup = root.join(backups.entries.len().to_string());
            if let Err(err) = std::fs::rename(&path, &backup) {
                backups.restore();
                return Err(err.into());
            }
            backups.entries.push((path, Some(backup)));
        }
        Ok(backups)
    }

    fn backup_for(&self, path: &Path) -> Option<&Path> {
        self.entries
            .iter()
            .find(|(p, _)| p == path)
            .and_then(|(_, b)| b.as_deref())
    }

    fn root(&mut self, repo: &Repository) -> Result<PathBuf, ErrCtx> {
        if let Some(root) = &self.root {
            return Ok(root.clone());
        }
        let parent = repo.graft_dir().join("tmp");
        std::fs::create_dir_all(&parent)?;
        let id = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
        let root = parent.join(format!("workspace-checkout-{}-{id}", std::process::id()));
        std::fs::create_dir(&root)?;
        self.root = Some(root.clone());
        Ok(root)
    }

    fn restore(self) {
        for (path, backup) in self.entries.into_iter().rev() {
            if let Some(backup) = backup {
                if let Err(err) = std::fs::rename(&backup, &path) {
                    tracing::error!(path = %path.display(), "failed to restore SQLite projection: {err}");
                }
            } else if let Err(err) = std::fs::remove_file(&path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::error!(path = %path.display(), "failed to remove new SQLite projection: {err}");
            }
        }
        Self::remove_root(self.root.as_deref());
    }

    fn discard(self) {
        Self::remove_root(self.root.as_deref());
    }

    fn remove_root(root: Option<&Path>) {
        if let Some(root) = root
            && let Err(err) = std::fs::remove_dir_all(root)
        {
            tracing::warn!(path = %root.display(), "failed to remove checkout backup: {err}");
        }
    }
}

pub(super) fn current_repo_files_for_checkout(
    repo: &Repository,
) -> Result<BTreeMap<String, CommitFileState>, ErrCtx> {
    match repo.index_files() {
        Ok(files) => Ok(files),
        Err(graft::repo::RepoErr::UnresolvedConflicts) => Ok(BTreeMap::new()),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn current_repo_artifacts_for_checkout(
    repo: &Repository,
) -> Result<BTreeMap<String, CommitArtifactState>, ErrCtx> {
    match repo.index_artifacts() {
        Ok(artifacts) => Ok(artifacts),
        Err(graft::repo::RepoErr::UnresolvedConflicts) => Ok(BTreeMap::new()),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn remove_materialized_repo_file(repo: &Repository, key: &str) -> Result<(), ErrCtx> {
    let path = repo.worktree().join(key);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                return Err(ErrCtx::InvalidCommand(
                    format!("path `{}` is not a regular file", path.display()).into(),
                ));
            }
            std::fs::remove_file(path)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

#[derive(Clone)]
enum RestoredRepoPathState {
    File(CommitFileState),
    Artifact(CommitArtifactState),
}

struct RepoRestoreKeyPlan {
    key: String,
    restored: Option<RestoredRepoPathState>,
    path_detail: JsonPathDetail,
}

fn validate_restore_preconditions(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    expected_head: Option<&str>,
    require_clean: bool,
) -> Result<(), ErrCtx> {
    if let Some(expected_head) = expected_head {
        let current_head = repo.resolve_revision("HEAD")?;
        if current_head != expected_head {
            return pragma_err!(format!(
                "cannot restore because HEAD changed: expected {expected_head}, found {current_head}"
            ));
        }
    }
    if require_clean && repo_has_work_in_progress_for_file(runtime, file, repo)? {
        return pragma_err!(
            "cannot restore because the repository has staged or tracked worktree changes"
        );
    }
    if repo.read_index()?.has_conflicts() {
        return Err(ErrCtx::Repo(graft::repo::RepoErr::UnresolvedConflicts));
    }
    Ok(())
}

pub(super) fn restore_repo_path(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    spec: &RepoRestoreSpec,
) -> Result<JsonRestoreOutcome, ErrCtx> {
    validate_restore_preconditions(
        runtime,
        file,
        repo,
        spec.expected_head.as_deref(),
        spec.require_clean,
    )?;
    if spec.all {
        let status = repo_status_for_file(runtime, file, repo)?;
        let keys = status
            .staged_changes
            .into_iter()
            .filter(|c| spec.kind.is_none_or(|kind| c.kind == kind))
            .map(|c| c.path)
            .collect();
        return restore_repo_keys(runtime, file, repo, spec, keys);
    }

    let path = spec.path.as_deref().ok_or_else(|| {
        ErrCtx::InvalidCommand("restore requires a path unless --staged --all is used".into())
    })?;
    let (key, physical_path) = repo_restore_path_arg(repo, path)?;
    let is_directory =
        std::fs::symlink_metadata(&physical_path).is_ok_and(|m| m.file_type().is_dir());
    let pathspec_keys = restore_keys_for_pathspec(repo, spec, &key)?;
    let changes_topology = pathspec_keys
        .iter()
        .any(|c| c != &key && repo_key_matches_filter(c, &key));
    if is_directory || changes_topology {
        if pathspec_keys.is_empty() {
            return Err(ErrCtx::Repo(graft::repo::RepoErr::PathNotTracked(
                if key.is_empty() { ".".to_string() } else { key },
            )));
        }
        return restore_repo_keys(runtime, file, repo, spec, pathspec_keys);
    }
    restore_repo_keys(runtime, file, repo, spec, vec![key])
}

/// Restores an explicit batch of normalized repository-relative paths under one pre-validated
/// transaction, avoiding repeated index/HEAD/commit reloads and per-path worktree-state writes.
pub(crate) fn restore_repo_paths_batch(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    paths: &[String],
    source: Option<&str>,
    expected_head: Option<&str>,
    require_clean: bool,
) -> Result<Vec<(String, serde_json::Value)>, ErrCtx> {
    if !file.is_idle() {
        return pragma_err!("cannot restore while there is an open transaction");
    }
    let repo = repo_for_file(file)?;
    validate_restore_preconditions(runtime, file, &repo, expected_head, require_clean)?;

    let (current_head, current_branch) = repo_head_and_branch(&repo)?;
    let current_key = repo.file_key(&file.tag)?;
    let index_files = repo.index_files()?;
    let index_artifacts = repo.index_artifacts()?;
    let (source_files, source_artifacts) = match source {
        Some(rev) => {
            let resolved = repo.resolve_revision(rev)?;
            let commit = repo.read_commit(&resolved)?;
            (commit.files, commit.artifacts)
        }
        None => (index_files.clone(), index_artifacts.clone()),
    };

    // A path can denote a directory in the source even when it is a file on disk.
    let index = repo.read_index()?;
    let path_keys: BTreeSet<&str> = source_files
        .keys()
        .chain(source_artifacts.keys())
        .chain(index_files.keys())
        .chain(index_artifacts.keys())
        .map(String::as_str)
        .chain(index.stage0_entries().map(|entry| entry.path.as_str()))
        .collect();
    let mut results = Vec::with_capacity(paths.len());
    let mut keys_to_clear = Vec::new();
    let mut keys_to_mark_dirty = Vec::new();
    let mut keys_to_mark_deleted = Vec::new();
    let mut pending_materializations: Vec<(String, CommitArtifactState)> = Vec::new();

    let flush_materializations = |repo: &Repository,
                                  pending: &mut Vec<(String, CommitArtifactState)>|
     -> Result<(), ErrCtx> {
        if pending.is_empty() {
            return Ok(());
        }
        for (path, _) in pending.iter() {
            prepare_restore_repo_key_target(repo, path)?;
        }
        if pending.len() < 16 {
            for (path, state) in pending.drain(..) {
                repo.materialize_artifact_key(&path, &state)?;
            }
            return Ok(());
        }
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8)
            .min(pending.len());
        let chunk_size = pending.len().div_ceil(workers);
        let cancel_ctx = graft::repo::CancellationContext::current();
        let outcomes: Vec<Result<(), ErrCtx>> = std::thread::scope(|scope| {
            pending
                .chunks(chunk_size)
                .map(|chunk| {
                    let cancel_ctx = cancel_ctx.clone();
                    scope.spawn(move || {
                        cancel_ctx.run(|| {
                            for (path, state) in chunk {
                                graft::repo::cancellation_checkpoint()?;
                                repo.materialize_artifact_key(path, state)?;
                            }
                            Ok(())
                        })
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().expect("restore artifact worker panicked"))
                .collect()
        });
        pending.clear();
        for outcome in outcomes {
            outcome?;
        }
        Ok(())
    };

    let flush_worktree_state = |repo: &Repository,
                                clear: &mut Vec<String>,
                                dirty: &mut Vec<String>,
                                deleted: &mut Vec<String>|
     -> Result<(), ErrCtx> {
        let clear_refs: Vec<&str> = clear.iter().map(String::as_str).collect();
        let dirty_refs: Vec<&str> = dirty.iter().map(String::as_str).collect();
        let deleted_refs: Vec<&str> = deleted.iter().map(String::as_str).collect();
        repo.update_worktree_state_keys(&clear_refs, &dirty_refs, &deleted_refs)?;
        clear.clear();
        dirty.clear();
        deleted.clear();
        Ok(())
    };

    for path in paths {
        graft::repo::cancellation_checkpoint()?;
        preflight_restore_repo_key_path(&repo, path, true, &BTreeSet::new(), &BTreeSet::new())?;
        let prefix = format!("{path}/");
        let has_descendants = path_keys
            .range(prefix.as_str()..)
            .next()
            .is_some_and(|key| key.starts_with(&prefix));
        let physical_path = repo.worktree().join(path);
        let meta = std::fs::symlink_metadata(&physical_path).ok();
        let is_dir = meta.as_ref().is_some_and(|m| m.file_type().is_dir());
        let is_regular_file = meta.as_ref().is_some_and(|m| m.file_type().is_file());
        let is_sqlite = source_files.contains_key(path)
            || index_files.contains_key(path)
            || (is_regular_file && is_sqlite_database_path(&physical_path)?);
        let target_artifact = source_artifacts.get(path);
        let detail_state = target_artifact.or_else(|| index_artifacts.get(path));

        if !has_descendants
            && !is_dir
            && !is_sqlite
            && path != &current_key
            && let Some(detail_state) = detail_state
        {
            if let Some(state) = target_artifact {
                pending_materializations.push((path.clone(), state.clone()));
            } else {
                flush_materializations(&repo, &mut pending_materializations)?;
                remove_materialized_repo_file(&repo, path)?;
            }
            if target_artifact == index_artifacts.get(path) {
                keys_to_clear.push(path.clone());
            } else if target_artifact.is_none() {
                keys_to_mark_deleted.push(path.clone());
            } else {
                keys_to_mark_dirty.push(path.clone());
            }
            let outcome = JsonRestoreOutcome {
                operation: "restore",
                current_head: current_head.clone(),
                current_branch: current_branch.clone(),
                source: source.map(str::to_string),
                staged: false,
                all: false,
                kind: None,
                path: Some(path.clone()),
                paths: Vec::new(),
                path_details: vec![artifact_path_detail(path.clone(), detail_state)],
            };
            let value = serde_json::to_value(&outcome)
                .map_err(|e| ErrCtx::InvalidCommand(e.to_string().into()))?;
            results.push((path.clone(), value));
            continue;
        }

        flush_materializations(&repo, &mut pending_materializations)?;
        flush_worktree_state(
            &repo,
            &mut keys_to_clear,
            &mut keys_to_mark_dirty,
            &mut keys_to_mark_deleted,
        )?;
        let spec = RepoRestoreSpec {
            staged: false,
            all: false,
            source: source.map(str::to_string),
            expected_head: None,
            require_clean: false,
            kind: None,
            path: Some(PathBuf::from(path)),
        };
        let outcome = restore_repo_path(runtime, file, &repo, &spec)?;
        let value = serde_json::to_value(&outcome)
            .map_err(|e| ErrCtx::InvalidCommand(e.to_string().into()))?;
        results.push((path.clone(), value));
    }

    flush_materializations(&repo, &mut pending_materializations)?;
    flush_worktree_state(
        &repo,
        &mut keys_to_clear,
        &mut keys_to_mark_dirty,
        &mut keys_to_mark_deleted,
    )?;
    Ok(results)
}

fn restore_repo_keys(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    spec: &RepoRestoreSpec,
    keys: Vec<String>,
) -> Result<JsonRestoreOutcome, ErrCtx> {
    if spec.staged {
        for key in &keys {
            graft::repo::cancellation_checkpoint()?;
            restore_key_path_detail(repo, spec, key)?;
        }
        let mut restored = Vec::with_capacity(keys.len());
        for key in keys {
            graft::repo::cancellation_checkpoint()?;
            let detail = restore_key_path_detail(repo, spec, &key)?;
            if let Some(source) = &spec.source {
                repo.restore_index_key_from_revision(source, &key)?;
            } else {
                repo.restore_index_key_from_head(&key)?;
            }
            update_worktree_state_after_index_restore_key(runtime, file, repo, &key)?;
            restored.push(detail);
        }
        return json_restore_outcome(repo, spec, restored);
    }

    let plan = plan_restore_repo_keys(repo, spec, keys)?;
    preflight_restore_repo_keys(runtime, file, repo, &plan)?;
    let mut deletions: Vec<_> = plan.iter().filter(|e| e.restored.is_none()).collect();
    deletions.sort_by(|l, r| {
        restore_key_depth(&r.key)
            .cmp(&restore_key_depth(&l.key))
            .then_with(|| l.key.cmp(&r.key))
    });
    for entry in deletions {
        graft::repo::cancellation_checkpoint()?;
        apply_restored_repo_key(runtime, file, repo, &entry.key, None)?;
    }
    let mut restorations: Vec<_> = plan.iter().filter(|e| e.restored.is_some()).collect();
    restorations.sort_by(|l, r| {
        restore_key_depth(&l.key)
            .cmp(&restore_key_depth(&r.key))
            .then_with(|| l.key.cmp(&r.key))
    });
    for entry in restorations {
        graft::repo::cancellation_checkpoint()?;
        prepare_restore_repo_key_target(repo, &entry.key)?;
        apply_restored_repo_key(runtime, file, repo, &entry.key, entry.restored.as_ref())?;
    }
    let index_files = repo.index_files()?;
    let index_artifacts = repo.index_artifacts()?;
    let (mut clear, mut dirty, mut deleted) = (Vec::new(), Vec::new(), Vec::new());
    for entry in &plan {
        graft::repo::cancellation_checkpoint()?;
        let matches_index = match (
            entry.restored.as_ref(),
            index_files.get(&entry.key),
            index_artifacts.get(&entry.key),
        ) {
            (Some(RestoredRepoPathState::File(r)), Some(idx), None) => {
                repo_file_state_content_eq(runtime, r, idx)?
            }
            (Some(RestoredRepoPathState::Artifact(r)), None, Some(idx)) => r == idx,
            (None, None, None) => true,
            _ => false,
        };
        if matches_index {
            clear.push(entry.key.as_str());
        } else if entry.restored.is_none() {
            deleted.push(entry.key.as_str());
        } else {
            dirty.push(entry.key.as_str());
        }
    }
    repo.update_worktree_state_keys(&clear, &dirty, &deleted)?;
    json_restore_outcome(
        repo,
        spec,
        plan.into_iter().map(|e| e.path_detail).collect(),
    )
}

fn plan_restore_repo_keys(
    repo: &Repository,
    spec: &RepoRestoreSpec,
    keys: Vec<String>,
) -> Result<Vec<RepoRestoreKeyPlan>, ErrCtx> {
    let index_files = repo.index_files()?;
    let index_artifacts = repo.index_artifacts()?;
    let index_keys: BTreeSet<String> = repo
        .read_index()?
        .stage0_entries()
        .map(|e| e.path.clone())
        .collect();
    let (source_files, source_artifacts) = if let Some(source) = &spec.source {
        let commit = repo.show_revision(source)?;
        (commit.files, commit.artifacts)
    } else {
        (index_files.clone(), index_artifacts.clone())
    };
    let (head_files, head_artifacts) = match repo.show_revision("HEAD") {
        Ok(commit) => (commit.files, commit.artifacts),
        Err(graft::repo::RepoErr::UnbornHead) => (BTreeMap::new(), BTreeMap::new()),
        Err(err) => return Err(err.into()),
    };
    let plan_keys: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    let restored_keys: BTreeSet<String> = source_files
        .keys()
        .chain(source_artifacts.keys())
        .filter(|k| plan_keys.contains(k.as_str()))
        .cloned()
        .collect();
    validate_restore_plan_path_conflicts(&restored_keys)?;

    keys.into_iter()
        .map(|key| {
            let restored = source_files
                .get(&key)
                .cloned()
                .map(RestoredRepoPathState::File)
                .or_else(|| {
                    source_artifacts
                        .get(&key)
                        .cloned()
                        .map(RestoredRepoPathState::Artifact)
                });
            let can_delete = if spec.source.is_none() {
                index_keys.contains(&key)
            } else {
                index_files.contains_key(&key)
                    || index_artifacts.contains_key(&key)
                    || index_keys.contains(&key)
                    || head_files.contains_key(&key)
                    || head_artifacts.contains_key(&key)
            };
            if restored.is_none() && !can_delete {
                return Err(ErrCtx::InvalidCommand(
                    format!("path `{key}` is not tracked").into(),
                ));
            }
            let path_detail = match restored.as_ref() {
                Some(RestoredRepoPathState::File(_)) => sqlite_path_detail(&key),
                Some(RestoredRepoPathState::Artifact(s)) => artifact_path_detail(&key, s),
                None => current_key_path_detail(repo, &key)?,
            };
            Ok(RepoRestoreKeyPlan { key, restored, path_detail })
        })
        .collect()
}

pub(super) fn validate_restore_plan_path_conflicts(
    restored_keys: &BTreeSet<String>,
) -> Result<(), ErrCtx> {
    for parent in restored_keys {
        if let Some(descendant) = restored_keys
            .iter()
            .find(|k| *k != parent && repo_key_matches_filter(k, parent))
        {
            return pragma_err!(format!(
                "cannot restore file `{parent}` together with descendant `{descendant}`"
            ));
        }
    }
    Ok(())
}

fn preflight_restore_repo_keys(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    plan: &[RepoRestoreKeyPlan],
) -> Result<(), ErrCtx> {
    let planned_deletions: BTreeSet<String> = plan
        .iter()
        .filter(|e| e.restored.is_none())
        .map(|e| e.key.clone())
        .collect();
    let restored_keys: BTreeSet<String> = plan
        .iter()
        .filter(|e| e.restored.is_some())
        .map(|e| e.key.clone())
        .collect();
    for entry in plan {
        preflight_restore_repo_key_path(
            repo,
            &entry.key,
            entry.restored.is_some(),
            &planned_deletions,
            &restored_keys,
        )?;
    }
    ensure_restore_keys_preserve_untracked_paths(file, repo, plan, &planned_deletions)?;
    for entry in plan {
        match &entry.restored {
            Some(RestoredRepoPathState::File(state)) => {
                hydrate_repo_file_state(runtime, state, None)?;
            }
            Some(RestoredRepoPathState::Artifact(state)) => repo.verify_artifact_state(state)?,
            None => {}
        }
    }
    Ok(())
}

fn preflight_restore_repo_key_path(
    repo: &Repository,
    key: &str,
    restoring: bool,
    planned_deletions: &BTreeSet<String>,
    restored_keys: &BTreeSet<String>,
) -> Result<(), ErrCtx> {
    graft::repo::validate_repo_path_identity(key)?;
    let components: Vec<_> = Path::new(key).components().collect();
    if components.is_empty()
        || components
            .iter()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return pragma_err!(format!("path `{key}` is not a valid repository file path"));
    }

    let mut physical_path = repo.worktree().to_path_buf();
    for (index, component) in components.iter().enumerate() {
        physical_path.push(component.as_os_str());
        let is_target = index + 1 == components.len();
        match std::fs::symlink_metadata(&physical_path) {
            Ok(m) if is_target && m.file_type().is_file() => {}
            Ok(m)
                if is_target
                    && m.file_type().is_dir()
                    && (restoring
                        || restored_keys
                            .iter()
                            .any(|r| repo_key_matches_filter(r, key))) => {}
            Ok(m) if !is_target && m.file_type().is_dir() => {}
            Ok(m)
                if !is_target
                    && m.file_type().is_file()
                    && planned_deletions.contains(
                        &key.split('/').take(index + 1).collect::<Vec<_>>().join("/"),
                    ) =>
            {
                return Ok(());
            }
            Ok(_) if is_target => {
                return pragma_err!(format!(
                    "path `{}` is not a regular file",
                    physical_path.display()
                ));
            }
            Ok(_) => {
                return pragma_err!(format!(
                    "path ancestor `{}` is not a directory",
                    physical_path.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn ensure_restore_keys_preserve_untracked_paths(
    file: &RepositorySessionContext,
    repo: &Repository,
    plan: &[RepoRestoreKeyPlan],
    planned_deletions: &BTreeSet<String>,
) -> Result<(), ErrCtx> {
    let tracked: BTreeSet<String> = repo
        .index_files()?
        .into_keys()
        .chain(repo.index_artifacts()?.into_keys())
        .collect();
    let current_key = repo.file_key(&file.tag)?;
    let mut overwritten: BTreeSet<String> = plan
        .iter()
        .filter(|e| {
            e.key != current_key
                && !tracked.contains(&e.key)
                && std::fs::symlink_metadata(repo.worktree().join(&e.key))
                    .is_ok_and(|m| m.file_type().is_file())
        })
        .map(|e| e.key.clone())
        .collect();
    for entry in plan.iter().filter(|e| e.restored.is_some()) {
        let path = repo.worktree().join(&entry.key);
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_dir()) {
            collect_restore_directory_collisions(
                repo,
                &path,
                &tracked,
                planned_deletions,
                &current_key,
                &mut overwritten,
            )?;
        }
    }
    if overwritten.is_empty() {
        return Ok(());
    }
    pragma_err!(format!(
        "cannot restore because untracked paths would be overwritten: {}",
        overwritten.into_iter().collect::<Vec<_>>().join(", ")
    ))
}

fn collect_restore_directory_collisions(
    repo: &Repository,
    directory: &Path,
    tracked: &BTreeSet<String>,
    planned_deletions: &BTreeSet<String>,
    current_key: &str,
    collisions: &mut BTreeSet<String>,
) -> Result<(), ErrCtx> {
    for child in std::fs::read_dir(directory)? {
        let path = child?.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        let relative = path.strip_prefix(repo.worktree()).map_err(|_| {
            graft::repo::RepoErr::PathOutsideWorktree {
                path: path.clone(),
                worktree: repo.worktree().to_path_buf(),
            }
        })?;
        let key = relative
            .to_str()
            .ok_or_else(|| graft::repo::RepoErr::NonUtf8Path(relative.to_path_buf()))?
            .replace('\\', "/");
        graft::repo::validate_repo_path_identity(&key)?;
        if metadata.file_type().is_dir() {
            collect_restore_directory_collisions(
                repo,
                &path,
                tracked,
                planned_deletions,
                current_key,
                collisions,
            )?;
        } else if !metadata.file_type().is_file()
            || !planned_deletions.contains(&key)
            || (!tracked.contains(&key) && key != current_key)
        {
            collisions.insert(key);
        }
    }
    Ok(())
}

fn restore_key_depth(key: &str) -> usize {
    Path::new(key).components().count()
}

fn prepare_restore_repo_key_target(repo: &Repository, key: &str) -> Result<(), ErrCtx> {
    let path = repo.worktree().join(key);
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_dir()) {
        remove_empty_restore_directory(&path)?;
    }
    Ok(())
}

fn remove_empty_restore_directory(directory: &Path) -> Result<(), ErrCtx> {
    for child in std::fs::read_dir(directory)? {
        let path = child?.path();
        if !std::fs::symlink_metadata(&path)?.file_type().is_dir() {
            return pragma_err!(format!(
                "cannot replace directory `{}` because it is not empty",
                directory.display()
            ));
        }
        remove_empty_restore_directory(&path)?;
    }
    std::fs::remove_dir(directory)?;
    Ok(())
}

fn apply_restored_repo_key(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    key: &str,
    restored: Option<&RestoredRepoPathState>,
) -> Result<(), ErrCtx> {
    let is_current = key == repo.file_key(&file.tag)?;
    match (is_current, restored) {
        (true, Some(RestoredRepoPathState::File(state))) => {
            checkout_repo_file_state(runtime, file, state, None)?;
        }
        (true, Some(RestoredRepoPathState::Artifact(state))) => {
            let volume = runtime.volume_open(None, None, None)?;
            file.switch_volume(&volume.vid)?;
            repo.materialize_artifact_key(key, state)?;
        }
        (true, None) => {
            let volume = runtime.volume_open(None, None, None)?;
            file.switch_volume(&volume.vid)?;
        }
        (false, Some(RestoredRepoPathState::File(state))) => {
            checkout_repo_file_state_to_key(runtime, repo, key, state, None)?;
        }
        (false, Some(RestoredRepoPathState::Artifact(state))) => {
            repo.materialize_artifact_key(key, state)?;
        }
        (false, None) => {
            let path = repo.worktree().join(key);
            if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_dir()) {
                remove_materialized_repo_file(repo, key)?;
            }
        }
    }
    Ok(())
}

fn json_restore_outcome(
    repo: &Repository,
    spec: &RepoRestoreSpec,
    path_details: Vec<JsonPathDetail>,
) -> Result<JsonRestoreOutcome, ErrCtx> {
    let paths: Vec<String> = path_details.iter().map(|p| p.path.clone()).collect();
    let path = match paths.as_slice() {
        [p] => Some(p.clone()),
        _ => None,
    };
    let (current_head, current_branch) = repo_head_and_branch(repo)?;
    Ok(JsonRestoreOutcome {
        operation: "restore",
        current_head,
        current_branch,
        source: spec.source.clone(),
        staged: spec.staged,
        all: spec.all,
        kind: spec.kind.map(repo_tracked_path_kind_json_label),
        path,
        paths: if path_details.len() == 1 {
            Vec::new()
        } else {
            paths
        },
        path_details,
    })
}

pub(super) fn format_restore_outcome(outcome: &JsonRestoreOutcome) -> String {
    let restored = match &outcome.path {
        Some(path) => path.clone(),
        None => format_repo_path_list(
            outcome.path_details.len(),
            outcome
                .path_details
                .iter()
                .map(|p| p.path.clone())
                .collect(),
        ),
    };
    format!("Restored {restored}")
}

fn restore_key_path_detail(
    repo: &Repository,
    spec: &RepoRestoreSpec,
    key: &str,
) -> Result<JsonPathDetail, ErrCtx> {
    if let Some(source) = &spec.source {
        let commit = repo.show_revision(source)?;
        if let Some(detail) = commit_key_path_detail(&commit, key) {
            return Ok(detail);
        }
        return current_key_path_detail(repo, key);
    }
    if spec.staged {
        match repo.show_revision("HEAD") {
            Ok(head) => {
                if let Some(detail) = commit_key_path_detail(&head, key) {
                    return Ok(detail);
                }
            }
            Err(graft::repo::RepoErr::UnbornHead) => {}
            Err(err) => return Err(err.into()),
        }
    }
    current_key_path_detail(repo, key)
}

fn restore_keys_for_pathspec(
    repo: &Repository,
    spec: &RepoRestoreSpec,
    filter: &str,
) -> Result<Vec<String>, ErrCtx> {
    let mut keys = BTreeSet::new();
    let extra_commit = if let Some(source) = &spec.source {
        Some(repo.show_revision(source)?)
    } else if spec.staged {
        repo.show_revision("HEAD").ok()
    } else {
        None
    };
    if let Some(commit) = extra_commit {
        keys.extend(
            commit
                .files
                .keys()
                .chain(commit.artifacts.keys())
                .filter(|k| repo_key_matches_filter(k, filter))
                .cloned(),
        );
    }
    keys.extend(
        repo.index_files()?
            .keys()
            .chain(repo.index_artifacts()?.keys())
            .filter(|k| repo_key_matches_filter(k, filter))
            .cloned(),
    );
    keys.extend(
        repo.read_index()?
            .stage0_entries()
            .filter(|e| repo_key_matches_filter(&e.path, filter))
            .map(|e| e.path.clone()),
    );
    Ok(keys.into_iter().collect())
}

pub(super) fn format_repo_path_list(count: usize, paths: Vec<String>) -> String {
    match paths.as_slice() {
        [path] => path.clone(),
        _ => {
            let mut out = format!("{count} paths");
            for path in paths {
                out.push_str("\n  ");
                out.push_str(&path);
            }
            out
        }
    }
}

pub(crate) fn export_repo_path(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    spec: &RepoExportSpec,
) -> Result<String, ErrCtx> {
    let path = spec.path.as_deref().unwrap_or_else(|| Path::new(&file.tag));
    let (key, physical_path) = repo_physical_path_arg(repo, path)?;
    if let Some(source) = &spec.source {
        let state = repo
            .file_from_revision(source, &physical_path)?
            .ok_or_else(|| ErrCtx::Repo(graft::repo::RepoErr::PathNotTracked(key.clone())))?;
        hydrate_repo_file_state_for(runtime, &state, None, RepoSnapshotPurpose::Export)?;
        write_repo_file_state_to_path(runtime, &state, &spec.output)?;
        return Ok(key);
    }
    if key == repo.file_key(&file.tag)? {
        write_volume_reader_to_path(&file.reader()?, &spec.output)?;
        return Ok(key);
    }
    if physical_path.exists() && is_sqlite_database_path(&physical_path)? {
        write_volume_reader_to_path(&PhysicalSqliteReader::open(&physical_path)?, &spec.output)?;
        return Ok(key);
    }
    Err(ErrCtx::InvalidCommand(
        format!(
            "worktree database `{key}` does not exist; pass --source to export a repository revision"
        )
        .into(),
    ))
}

fn update_worktree_state_after_index_restore_key(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    key: &str,
) -> Result<(), ErrCtx> {
    if key != repo.file_key(&file.tag)? {
        repo.clear_dirty_key(key)?;
        return Ok(());
    }
    let worktree_state = current_repo_file_state(runtime, file)?;
    let matches_index = match repo.index_files()?.get(key) {
        Some(index_state) => repo_file_state_content_eq(runtime, &worktree_state, index_state)?,
        None => false,
    };
    if matches_index {
        repo.clear_dirty_key(key)?;
    } else {
        repo.mark_dirty_key(key.to_string())?;
    }
    Ok(())
}

pub(super) fn checkout_repo_file_state(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    state: &CommitFileState,
    remote: Option<Arc<Remote>>,
) -> Result<(), ErrCtx> {
    if !state.snapshot.to_snapshot().is_empty() {
        hydrate_repo_file_state(runtime, state, remote)?;
    }
    file.switch_volume(&repo_file_state_volume(runtime, state)?)?;
    Ok(())
}

fn checkout_repo_file_state_to_key_inner(
    runtime: &Runtime,
    repo: &Repository,
    key: &str,
    state: &CommitFileState,
    remote: Option<Arc<Remote>>,
    prepare_replacement: bool,
) -> Result<(), ErrCtx> {
    let path = repo.worktree().join(key);
    ensure_regular_sqlite_file(&path)?;
    hydrate_repo_file_state(runtime, state, remote)?;
    write_repo_file_state_inner(runtime, state, &path, prepare_replacement)?;
    bind_repo_file_state_to_path(runtime, state, &path)
}

pub(super) fn checkout_repo_file_state_to_path(
    runtime: &Runtime,
    repo: &Repository,
    state: &CommitFileState,
    path: &Path,
    remote: Option<Arc<Remote>>,
) -> Result<(), ErrCtx> {
    let key = repo.file_key(path)?;
    checkout_repo_file_state_to_key_inner(runtime, repo, &key, state, remote, true)
}

pub(super) fn checkout_repo_file_state_to_key(
    runtime: &Runtime,
    repo: &Repository,
    key: &str,
    state: &CommitFileState,
    remote: Option<Arc<Remote>>,
) -> Result<(), ErrCtx> {
    checkout_repo_file_state_to_key_inner(runtime, repo, key, state, remote, true)
}

pub(super) fn checkout_repo_file_state_to_prepared_key(
    runtime: &Runtime,
    repo: &Repository,
    key: &str,
    state: &CommitFileState,
    remote: Option<Arc<Remote>>,
) -> Result<(), ErrCtx> {
    checkout_repo_file_state_to_key_inner(runtime, repo, key, state, remote, false)
}

pub(super) fn install_materialized_repo_file_state(
    runtime: &Runtime,
    repo: &Repository,
    key: &str,
    state: &CommitFileState,
    materialized: &Path,
    replacement_prepared: bool,
) -> Result<(), ErrCtx> {
    let destination = repo.worktree().join(key);
    ensure_regular_sqlite_file(&destination)?;
    let guard = (!replacement_prepared)
        .then(|| prepare_sqlite_path_for_replacement(&destination))
        .transpose()?;
    replace_prepared_sqlite_file(materialized, &destination, guard)?;
    bind_repo_file_state_to_path(runtime, state, &destination)
}

fn bind_repo_file_state_to_path(
    runtime: &Runtime,
    state: &CommitFileState,
    path: &Path,
) -> Result<(), ErrCtx> {
    runtime.tag_replace(
        &path.to_string_lossy(),
        repo_file_state_volume(runtime, state)?,
    )?;
    Ok(())
}

fn repo_file_state_volume(runtime: &Runtime, state: &CommitFileState) -> Result<VolumeId, ErrCtx> {
    let snapshot = state.snapshot.to_snapshot();
    if let Ok(reader) = runtime.volume_reader(state.volume.clone())
        && reader.snapshot().page_count == snapshot.page_count
        && reader.snapshot().iter().eq(snapshot.iter())
    {
        return Ok(state.volume.clone());
    }
    let volume = if snapshot.is_empty() {
        runtime.volume_open(None, None, None)?
    } else {
        runtime.volume_from_snapshot(&snapshot)?
    };
    Ok(volume.vid)
}

fn write_reader_to_file<R: VolumeRead>(reader: &R, output: &mut File) -> Result<(), ErrCtx> {
    let mut writer = std::io::BufWriter::with_capacity(SQLITE_WRITE_BUFFER_BYTES, output);
    for page_idx in reader.page_count().iter() {
        writer.write_all(reader.read_page(page_idx)?.as_ref())?;
    }
    writer.flush()?;
    Ok(())
}

pub(super) fn write_empty_sqlite_file_to_path(path: &Path) -> Result<(), ErrCtx> {
    write_sqlite_file_to_path(path, |_| Ok(()))
}

pub(super) fn write_volume_reader_to_path<R: VolumeRead>(
    reader: &R,
    path: &Path,
) -> Result<(), ErrCtx> {
    write_sqlite_file_to_path(path, |output| write_reader_to_file(reader, output))
}

struct MaterializedSqliteFile {
    fingerprint: Option<WorktreeFileFingerprint>,
    page_hashes: Option<Vec<[u8; 32]>>,
}

fn try_patch_repo_file_state_from_backup(
    runtime: &Runtime,
    repo: &Repository,
    key: &str,
    previous: &CommitFileState,
    target: &CommitFileState,
    backup: &Path,
    destination: &Path,
) -> Result<Option<MaterializedSqliteFile>, ErrCtx> {
    let prev_snapshot = previous.snapshot.to_snapshot();
    let target_snapshot = target.snapshot.to_snapshot();
    if prev_snapshot.is_empty() || target_snapshot.is_empty() {
        return Ok(None);
    }
    let expected_prev_bytes = u64::from(prev_snapshot.page_count.to_u32()) * PAGESIZE.as_u64();
    if std::fs::metadata(backup)?.len() != expected_prev_bytes {
        return Ok(None);
    }
    let Some(dirty_pages) = runtime.snapshot_delta_pages(&prev_snapshot, &target_snapshot)? else {
        return Ok(None);
    };
    if u64::from(dirty_pages.cardinality().to_u32()) * 2
        >= u64::from(target_snapshot.page_count.to_u32())
    {
        return Ok(None);
    }
    let Some(mut chunk_hashes) = verify_and_load_indexed_state(repo, key, backup, previous)? else {
        return Ok(None);
    };

    let parent = ensure_parent_dir(destination)?;
    let tmp = next_temp_path(parent, "graft-checkout-patch");
    let patch_result = (|| -> Result<MaterializedSqliteFile, ErrCtx> {
        #[cfg(target_os = "macos")]
        let cloned = match clone_file(backup, &tmp) {
            Ok(()) => true,
            Err(_) => {
                let _ = std::fs::remove_file(&tmp);
                false
            }
        };
        #[cfg(not(target_os = "macos"))]
        let cloned = false;
        if !cloned {
            std::fs::copy(backup, &tmp)?;
        }

        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp)?;
        let target_pages = target_snapshot.page_count.to_u32() as usize;
        let prev_pages = prev_snapshot.page_count.to_u32() as usize;
        let target_bytes = u64::from(target_snapshot.page_count.to_u32()) * PAGESIZE.as_u64();
        if target_pages < prev_pages {
            file.set_len(target_bytes)?;
        }

        let mut dirty_chunks = BTreeSet::new();
        let reader = runtime.snapshot_reader(target_snapshot.clone());
        let mut pages_to_write = BTreeSet::from([PageIdx::FIRST]);
        pages_to_write.extend(dirty_pages.iter());
        for page_idx in pages_to_write {
            graft::repo::cancellation_checkpoint()?;
            let page_number = page_idx.to_u32();
            file.seek(SeekFrom::Start(
                u64::from(page_number - 1) * PAGESIZE.as_u64(),
            ))?;
            file.write_all(reader.read_page(page_idx)?.as_ref())?;
            dirty_chunks.insert((page_number - 1) as usize / SQLITE_PAGE_HASH_CHUNK_PAGES);
        }
        if target_pages > prev_pages {
            file.set_len(target_bytes)?;
            let first = prev_pages.saturating_sub(1) / SQLITE_PAGE_HASH_CHUNK_PAGES;
            let last = (target_pages - 1) / SQLITE_PAGE_HASH_CHUNK_PAGES;
            dirty_chunks.extend(first..=last);
        } else if target_pages < prev_pages {
            dirty_chunks.insert((target_pages - 1) / SQLITE_PAGE_HASH_CHUNK_PAGES);
        }
        file.flush()?;

        let page_hashes = if target_bytes >= SQLITE_MIN_PAGE_HASH_CACHE_FILE_BYTES {
            let target_chunk_count = target_pages.div_ceil(SQLITE_PAGE_HASH_CHUNK_PAGES);
            chunk_hashes.resize(target_chunk_count, [0_u8; 32]);
            let mut chunk_buf =
                Vec::with_capacity(SQLITE_PAGE_HASH_CHUNK_PAGES * PAGESIZE.as_usize());
            for chunk_index in dirty_chunks {
                if chunk_index >= target_chunk_count {
                    continue;
                }
                let first_page_zero = chunk_index * SQLITE_PAGE_HASH_CHUNK_PAGES;
                let pages_in_chunk =
                    (target_pages - first_page_zero).min(SQLITE_PAGE_HASH_CHUNK_PAGES);
                chunk_buf.resize(pages_in_chunk * PAGESIZE.as_usize(), 0);
                file.seek(SeekFrom::Start(first_page_zero as u64 * PAGESIZE.as_u64()))?;
                file.read_exact(&mut chunk_buf)?;
                chunk_hashes[chunk_index] =
                    hash_sqlite_page_chunk((first_page_zero + 1) as u32, &chunk_buf);
            }
            Some(chunk_hashes)
        } else {
            None
        };

        drop(file);
        remove_sqlite_sidecars(destination)?;
        let fingerprint = replace_sqlite_file_and_capture_clean_fingerprint(
            &tmp,
            destination,
            None,
            replace_prepared_sqlite_file,
        )?;
        Ok(MaterializedSqliteFile { fingerprint, page_hashes })
    })();
    match patch_result {
        Ok(m) => Ok(Some(m)),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

pub(super) fn write_sqlite_file_to_path(
    path: &Path,
    write_contents: impl FnMut(&mut File) -> Result<(), ErrCtx>,
) -> Result<(), ErrCtx> {
    write_sqlite_file_to_path_inner(path, write_contents, true)
}

fn write_sqlite_file_to_path_inner(
    path: &Path,
    mut write_contents: impl FnMut(&mut File) -> Result<(), ErrCtx>,
    prepare_replacement: bool,
) -> Result<(), ErrCtx> {
    ensure_regular_sqlite_file(path)?;
    let parent = ensure_parent_dir(path)?;
    let tmp = next_temp_path(parent, "graft-checkout");
    let res = (|| -> Result<(), ErrCtx> {
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        write_contents(&mut output)?;
        output.flush()?;
        drop(output);
        let guard = prepare_replacement
            .then(|| prepare_sqlite_path_for_replacement(path))
            .transpose()?;
        replace_prepared_sqlite_file(&tmp, path, guard)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn replace_prepared_sqlite_file(
    temporary: &Path,
    destination: &Path,
    guard: Option<SqliteReplacementGuard>,
) -> Result<(), ErrCtx> {
    #[cfg(not(target_os = "windows"))]
    {
        let _guard = guard;
        std::fs::rename(temporary, destination)?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let mut guard = guard;
        if let Some(guard) = guard.as_mut() {
            guard.release_for_filesystem_change();
        }
        let backup = temporary.with_extension("graft-replaced");
        match std::fs::rename(destination, &backup) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::rename(temporary, destination)?;
                return Ok(());
            }
            Err(err) => return Err(err.into()),
        }
        if let Err(replace_error) = std::fs::rename(temporary, destination) {
            if let Err(restore_error) = std::fs::rename(&backup, destination) {
                return Err(ErrCtx::InvalidCommand(
                    format!(
                        "failed to replace SQLite database `{}`: {replace_error}; \
                         failed to restore the original database: {restore_error}",
                        destination.display()
                    )
                    .into(),
                ));
            }
            return Err(replace_error.into());
        }
        if let Err(err) = std::fs::remove_file(&backup) {
            tracing::warn!(path = %backup.display(), "failed to remove replaced SQLite backup: {err}");
        }
        Ok(())
    }
}

fn write_repo_file_state_inner(
    runtime: &Runtime,
    state: &CommitFileState,
    path: &Path,
    prepare_replacement: bool,
) -> Result<(), ErrCtx> {
    let snapshot = state.snapshot.to_snapshot();
    if snapshot.is_empty() {
        return write_sqlite_file_to_path_inner(path, |_| Ok(()), prepare_replacement);
    }
    let reader = runtime.snapshot_reader(snapshot);
    write_sqlite_file_to_path_inner(
        path,
        |output| write_reader_to_file(&reader, output),
        prepare_replacement,
    )
}

pub(super) fn write_repo_file_state_to_path(
    runtime: &Runtime,
    state: &CommitFileState,
    path: &Path,
) -> Result<(), ErrCtx> {
    write_repo_file_state_inner(runtime, state, path, true)
}

fn write_repo_file_state_to_path_for_checkout(
    runtime: &Runtime,
    state: &CommitFileState,
    path: &Path,
) -> Result<MaterializedSqliteFile, ErrCtx> {
    let snapshot = state.snapshot.to_snapshot();
    if snapshot.is_empty() {
        write_empty_sqlite_file_to_path(path)?;
        return Ok(MaterializedSqliteFile { fingerprint: None, page_hashes: None });
    }
    ensure_regular_sqlite_file(path)?;
    let parent = ensure_parent_dir(path)?;
    let reader = runtime.snapshot_reader(snapshot);
    let total_pages = reader.page_count().to_u32() as usize;
    let total_bytes = u64::from(reader.page_count().to_u32()) * PAGESIZE.as_u64();
    let compute_hashes = total_bytes >= SQLITE_MIN_PAGE_HASH_CACHE_FILE_BYTES;
    let tmp = next_temp_path(parent, "graft-checkout");

    let res = (|| -> Result<MaterializedSqliteFile, ErrCtx> {
        let output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let mut writer = std::io::BufWriter::with_capacity(SQLITE_WRITE_BUFFER_BYTES, output);
        let mut hashes = compute_hashes
            .then(|| Vec::with_capacity(total_pages.div_ceil(SQLITE_PAGE_HASH_CHUNK_PAGES)));
        let mut chunk_buf = if compute_hashes {
            Vec::with_capacity(SQLITE_PAGE_HASH_CHUNK_PAGES * PAGESIZE.as_usize())
        } else {
            Vec::new()
        };
        let mut chunk_first_page = 1_u32;
        for page_idx in reader.page_count().iter() {
            let page = reader.read_page(page_idx)?;
            writer.write_all(page.as_ref())?;
            if compute_hashes {
                if chunk_buf.is_empty() {
                    chunk_first_page = page_idx.to_u32();
                }
                chunk_buf.extend_from_slice(page.as_ref());
                if chunk_buf.len() == SQLITE_PAGE_HASH_CHUNK_PAGES * PAGESIZE.as_usize() {
                    hashes
                        .as_mut()
                        .expect("chunk hashes allocated")
                        .push(hash_sqlite_page_chunk(chunk_first_page, &chunk_buf));
                    chunk_buf.clear();
                }
            }
        }
        if compute_hashes && !chunk_buf.is_empty() {
            hashes
                .as_mut()
                .expect("chunk hashes allocated")
                .push(hash_sqlite_page_chunk(chunk_first_page, &chunk_buf));
        }
        writer.flush()?;
        drop(writer);
        let guard = prepare_sqlite_path_for_replacement(path)?;
        let fingerprint = replace_sqlite_file_and_capture_clean_fingerprint(
            &tmp,
            path,
            Some(guard),
            replace_prepared_sqlite_file,
        )?;
        Ok(MaterializedSqliteFile { fingerprint, page_hashes: hashes })
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

pub(crate) fn write_repo_file_state_to_new_path(
    runtime: &Runtime,
    state: &CommitFileState,
    path: &Path,
) -> Result<[u8; 32], ErrCtx> {
    ensure_parent_dir(path)?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let write_result = (|| -> Result<[u8; 32], ErrCtx> {
        let mut hasher = Sha256::new();
        let snapshot = state.snapshot.to_snapshot();
        if !snapshot.is_empty() {
            let reader = runtime.snapshot_reader(snapshot);
            let mut writer =
                std::io::BufWriter::with_capacity(SQLITE_WRITE_BUFFER_BYTES, &mut output);
            for page_idx in reader.page_count().iter() {
                graft::repo::cancellation_checkpoint()?;
                let page = reader.read_page(page_idx)?;
                hasher.update(page.as_ref());
                writer.write_all(page.as_ref())?;
            }
            writer.flush()?;
        }
        output.flush()?;
        output.sync_all()?;
        Ok(hasher.finalize().into())
    })();
    drop(output);
    if write_result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    write_result
}

#[allow(clippy::too_many_arguments)]
pub(super) fn checkout_merge_outcome(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    outcome: &MergeOutcome,
    fast_forward_plan: Option<&CheckoutPlan>,
    previous_files: &BTreeMap<String, CommitFileState>,
    previous_artifacts: &BTreeMap<String, CommitArtifactState>,
    remote: Option<Arc<Remote>>,
    clean_previous_worktree: bool,
) -> Result<(), ErrCtx> {
    match outcome {
        MergeOutcome::FastForward { .. } => {
            if let Some(plan) = fast_forward_plan {
                WorkspaceCheckout::new(runtime, file, repo)?.apply(
                    plan,
                    previous_files,
                    previous_artifacts,
                    remote,
                    clean_previous_worktree,
                )?;
            } else {
                checkout_repo_head(runtime, file, repo, remote)?;
            }
        }
        MergeOutcome::Merged { staged, conflicted, .. } => {
            if !staged.is_empty() {
                checkout_merged_repo_paths(
                    runtime,
                    file,
                    repo,
                    staged,
                    previous_files,
                    previous_artifacts,
                    remote,
                )?;
            }
            if !conflicted.is_empty() {
                repo.clear_dirty_keys(conflicted.iter().map(String::as_str))?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn checkout_merged_repo_paths(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    repo: &Repository,
    staged: &[String],
    previous_files: &BTreeMap<String, CommitFileState>,
    previous_artifacts: &BTreeMap<String, CommitArtifactState>,
    remote: Option<Arc<Remote>>,
) -> Result<(), ErrCtx> {
    let staged: BTreeSet<&str> = staged.iter().map(String::as_str).collect();
    let index = repo.read_index()?;
    let (mut files, mut artifacts) = (BTreeMap::new(), BTreeMap::new());
    for entry in index
        .stage0_entries()
        .filter(|e| staged.contains(e.path.as_str()))
    {
        if let Some(state) = &entry.file {
            files.insert(entry.path.clone(), state.clone());
        } else if let Some(state) = &entry.artifact {
            artifacts.insert(entry.path.clone(), state.clone());
        }
    }
    let previous_files = previous_files
        .iter()
        .filter(|(k, _)| staged.contains(k.as_str()))
        .map(|(k, s)| (k.clone(), s.clone()))
        .collect();
    let previous_artifacts = previous_artifacts
        .iter()
        .filter(|(k, _)| staged.contains(k.as_str()))
        .map(|(k, s)| (k.clone(), s.clone()))
        .collect();
    let plan = CheckoutPlan { target: None, files, artifacts };
    WorkspaceCheckout::new(runtime, file, repo)?.apply(
        &plan,
        &previous_files,
        &previous_artifacts,
        remote,
        false,
    )
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::*;

    #[test]
    fn prepared_sqlite_replacement_overwrites_an_existing_windows_path() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("worktree.sqlite");
        let temporary = directory.path().join("checkout.sqlite");
        std::fs::write(&destination, b"old").unwrap();
        std::fs::write(&temporary, b"new").unwrap();

        replace_prepared_sqlite_file(&temporary, &destination, None).unwrap();

        assert_eq!(std::fs::read(destination).unwrap(), b"new");
        assert!(!temporary.exists());
    }
}
