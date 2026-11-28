use super::*;

pub(super) fn run_repo_merge_abort(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
) -> Result<RepoMergeAbortCommandOutcome, ErrCtx> {
    if !file.is_idle() {
        return pragma_err!("cannot abort merge while there is an open transaction");
    }
    let repo = repo_for_file(file)?;
    let plan = repo.plan_merge_abort()?;
    let previous_files = current_repo_files_for_checkout(&repo)?;
    let previous_artifacts = current_repo_artifacts_for_checkout(&repo)?;
    let paths = checkout_plan_path_actions(&plan.checkout, &previous_files, &previous_artifacts);
    let mut _sqlite_replacement_guards =
        preflight_workspace_checkout(&repo, &plan.checkout, &previous_files)?;
    let target = repo.apply_merge_abort_plan(&plan)?;
    release_sqlite_guards_for_filesystem_change(&mut _sqlite_replacement_guards);
    checkout_repo_plan(
        runtime,
        file,
        &repo,
        &plan.checkout,
        &previous_files,
        &previous_artifacts,
        None,
    )?;
    clear_row_conflict_resolution_state(&repo)?;
    file.clear_row_merge_table_summaries();
    let branch = repo.current_branch()?;
    Ok(RepoMergeAbortCommandOutcome { target, branch, paths })
}

pub(super) fn run_repo_merge_continue(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    message: String,
    materialize_sqlite: bool,
) -> Result<RepoCommitOutcome, ErrCtx> {
    if !file.is_idle() {
        return pragma_err!("cannot continue merge while there is an open transaction");
    }
    let repo = repo_for_file(file)?;
    let status = repo.status()?;
    let Some(merge_head) = status.merge_head else {
        return pragma_err!("no merge in progress");
    };
    // Resuming a hydrated merge must work after sync credentials are removed.
    // Validate every index stage locally before selecting a remote fallback;
    // checking only stage zero would miss unresolved base/ours/theirs inputs.
    let remote = match verify_merge_index_file_states(runtime, &repo) {
        Ok(()) => None,
        Err(local_error) => {
            let remote = repo_merge_remote_store(&repo, &merge_head, &merge_head)?;
            if remote.is_none() {
                return Err(local_error);
            }
            remote
        }
    };
    try_row_auto_merge_current_file_status_conflict(runtime, file, &repo, remote.clone())?;
    let conflicted = repo.status()?.conflicted;
    try_row_auto_merge_paths(runtime, file, &repo, &conflicted, remote.clone(), false)?;
    verify_staged_merge_file_states(runtime, &repo, remote)?;
    let tables = staged_commit_table_summary_for_file(runtime, file, &repo)?;
    let commit = repo.commit_staged_with_table_summary(message, tables)?;
    let materialized = if materialize_sqlite {
        materialize_commit_sqlite_files(runtime, &repo, &commit)?
    } else {
        Vec::new()
    };
    clear_row_conflict_resolution_state(&repo)?;
    file.clear_row_merge_table_summaries();
    let branch = repo.current_branch()?;
    Ok(RepoCommitOutcome { commit, branch, materialized })
}

fn verify_merge_index_file_states(runtime: &Runtime, repo: &Repository) -> Result<(), ErrCtx> {
    let index = repo.read_index()?;
    let resolver = RepoSnapshotResolver::local_then_remote(
        runtime,
        None,
        RepoSnapshotPurpose::Merge,
        SnapshotHashPolicy::Strict,
    );
    for entry in &index.entries {
        if let Some(state) = &entry.file {
            resolver.resolve_file_state(state)?;
        }
    }
    Ok(())
}

fn verify_staged_merge_file_states(
    runtime: &Runtime,
    repo: &Repository,
    remote: Option<Arc<Remote>>,
) -> Result<(), ErrCtx> {
    let index = repo.read_index()?;
    for entry in index.stage0_entries() {
        let Some(state) = &entry.file else {
            continue;
        };
        RepoSnapshotResolver::local_then_remote(
            runtime,
            remote.clone(),
            RepoSnapshotPurpose::Merge,
            SnapshotHashPolicy::Strict,
        )
        .resolve_file_state(state)?;
    }
    Ok(())
}

#[cfg(test)]
std::thread_local! {
    static BEFORE_MERGE_PREFLIGHT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_MERGE_RECHECK_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn set_before_merge_preflight_hook(hook: impl FnOnce() + 'static) {
    BEFORE_MERGE_PREFLIGHT_HOOK.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(hook));
    });
}

#[cfg(test)]
fn run_before_merge_preflight_hook() {
    let hook = BEFORE_MERGE_PREFLIGHT_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

pub(super) fn run_repo_merge(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    rev: &str,
) -> Result<RepoMergeCommandOutcome, ErrCtx> {
    if !file.is_idle() {
        return pragma_err!("cannot merge while there is an open transaction");
    }
    let repo = repo_for_file(file)?;
    let status = repo_status_for_file(runtime, file, &repo)?;
    if repo_status_has_work_in_progress_for_file(file, &repo, &status)? {
        return pragma_err!("cannot merge with staged or unstaged changes");
    }
    clear_row_conflict_resolution_state(&repo)?;
    file.clear_row_merge_table_summaries();
    let plan = repo.plan_merge_revision(rev)?;
    let mut previous_files = current_repo_files_for_checkout(&repo)?;
    let original_checkout_files = if matches!(plan.outcome, MergeOutcome::FastForward { .. }) {
        Some(plan.checkout.files.clone())
    } else {
        None
    };
    let mut plan_to_prepare = plan.clone();
    let mut skipped_unchanged = false;
    if matches!(plan_to_prepare.outcome, MergeOutcome::FastForward { .. }) {
        let mut filtered = BTreeMap::new();
        for (key, state) in &plan_to_prepare.checkout.files {
            if previous_files.get(key) == Some(state)
                && runtime.snapshot_hydration_cached(&state.snapshot.to_snapshot())?
            {
                skipped_unchanged = true;
            } else {
                filtered.insert(key.clone(), state.clone());
            }
        }
        plan_to_prepare.checkout.files = filtered;
    }
    // A merge may target a fetched remote-tracking revision whose SQLite storage commits are
    // not hydrated yet. Prefer local storage for base/ours and fall back to the configured remote
    // for missing target commits, keeping ordinary local-branch merges offline-capable.
    // A fully hydrated checkout must not need credentials merely because its
    // commit is also advertised by a remote-tracking branch. Resolve locally
    // before constructing any remote; retain authenticated remote fallback for
    // incomplete snapshots.
    let mut prepared_plan = match prepare_repo_merge_plan(runtime, &plan_to_prepare, None) {
        Ok(prepared) => prepared,
        Err(local_error) => {
            let remote = repo_merge_remote_store(&repo, rev, &plan_to_prepare.target)?;
            if remote.is_none() {
                return Err(local_error);
            }
            prepare_repo_merge_plan(runtime, &plan_to_prepare, remote)?
        }
    };
    if skipped_unchanged && let Some(full_files) = original_checkout_files {
        for (key, state) in full_files {
            prepared_plan.checkout.files.entry(key).or_insert(state);
        }
    }
    let plan = prepared_plan;
    ensure_checkout_plan_preserves_untracked_paths_with_status(
        file,
        &repo,
        &plan.checkout,
        &status,
    )?;
    let mut previous_artifacts = current_repo_artifacts_for_checkout(&repo)?;
    let mut checkout = plan.checkout.clone();
    if matches!(plan.outcome, MergeOutcome::FastForward { .. }) {
        // The authoritative clean-worktree check above already compared each
        // physical file with its current committed state. Equal immutable
        // states need no replacement, backup, rehydration, or host validation.
        // Keep the complete plan for moving HEAD; narrow only filesystem work.
        checkout
            .files
            .retain(|key, state| previous_files.get(key) != Some(state));
        checkout
            .artifacts
            .retain(|key, state| previous_artifacts.get(key) != Some(state));
        previous_files.retain(|key, state| plan.checkout.files.get(key) != Some(state));
        previous_artifacts.retain(|key, state| plan.checkout.artifacts.get(key) != Some(state));
    }
    #[cfg(test)]
    run_before_merge_preflight_hook();

    for key in checkout.files.keys() {
        if let Some(previous) = previous_artifacts.get(key)
            && repo.artifact_path_matches_state(repo.worktree().join(key), previous)? != Some(true)
        {
            return pragma_err!("cannot merge with staged or unstaged changes");
        }
    }
    let mut _sqlite_replacement_guards =
        preflight_workspace_checkout(&repo, &checkout, &previous_files)?;
    // Re-verify worktree SQLite files under preflight's exclusive replacement lock BEFORE advancing
    // HEAD, so any external edit committed after the initial status check is preserved and aborts.
    let mut verified_files = Vec::new();
    for (key, previous) in &previous_files {
        let path = repo.worktree().join(key);
        let Some(reader) = verified_locked_sqlite_file(runtime, &repo, key, &path, previous)?
        else {
            return pragma_err!("cannot merge with staged or unstaged changes");
        };
        verified_files.push(reader);
    }
    for key in checkout.files.keys() {
        if !previous_files.contains_key(key)
            && !previous_artifacts.contains_key(key)
            && repo.worktree().join(key).exists()
        {
            return pragma_err!("cannot merge with untracked files");
        }
    }
    #[cfg(test)]
    if let Some(hook) = AFTER_MERGE_RECHECK_HOOK.take() {
        hook();
    }
    let mut outcome = repo.apply_merge_plan(&plan)?;
    #[cfg(any(windows, all(target_arch = "wasm32", target_os = "emscripten")))]
    drop(verified_files);
    release_sqlite_guards_for_filesystem_change(&mut _sqlite_replacement_guards);
    checkout_merge_outcome(
        runtime,
        file,
        &repo,
        &outcome,
        Some(&checkout),
        &previous_files,
        &previous_artifacts,
        None,
        true,
    )?;
    initialize_merge_resolution_state(&repo)?;
    let mut row_auto_merge = match try_row_auto_merge_current_file_conflict(
        runtime, file, &repo, &outcome, None, true,
    ) {
        Ok(row_auto_merge) => row_auto_merge,
        Err(err) => {
            tracing::warn!("row-level auto-merge unavailable: {err}");
            None
        }
    };
    if let Some(row_auto_merge) = &row_auto_merge
        && row_auto_merge.resolved
    {
        outcome = merge_outcome_with_row_auto_merge(&outcome, &row_auto_merge.key);
    }
    match try_row_auto_merge_conflicts(runtime, file, &repo, &outcome, None, true) {
        Ok(results) => {
            for result in results {
                if result.resolved {
                    outcome = merge_outcome_with_row_auto_merge(&outcome, &result.key);
                }
                if row_auto_merge.is_none() {
                    row_auto_merge = Some(result);
                }
            }
        }
        Err(err) => tracing::warn!("SQLite auto-merge unavailable: {err}"),
    }
    let paths = merge_path_actions(
        &repo,
        &outcome,
        Some(&checkout),
        &previous_files,
        &previous_artifacts,
    )?;
    let branch = repo.current_branch()?;
    Ok(RepoMergeCommandOutcome { outcome, branch, paths, row_auto_merge })
}

fn repo_merge_remote_store(
    repo: &Repository,
    rev: &str,
    target: &str,
) -> Result<Option<Arc<Remote>>, ErrCtx> {
    let remote_branches = repo.remote_tracking_branches()?;
    let remote_ref = rev.strip_prefix("refs/remotes/").unwrap_or(rev);

    if let Some(branch) = remote_branches
        .iter()
        .find(|branch| format!("{}/{}", branch.remote, branch.branch) == remote_ref)
    {
        return Ok(Some(Arc::new(repo.remote_store(&branch.remote)?)));
    }

    let mut target_remotes = remote_branches
        .iter()
        .filter(|branch| branch.head == target)
        .map(|branch| branch.remote.as_str());
    if let Some(remote) = target_remotes.next()
        && target_remotes.all(|candidate| candidate == remote)
    {
        return Ok(Some(Arc::new(repo.remote_store(remote)?)));
    }

    Ok(repo_default_remote_store(repo))
}

pub(super) fn merge_fast_forward_head(outcome: &MergeOutcome) -> Option<String> {
    match outcome {
        MergeOutcome::FastForward { to, .. } => Some(to.clone()),
        MergeOutcome::AlreadyUpToDate { .. } | MergeOutcome::Merged { .. } => None,
    }
}
