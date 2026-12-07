use super::*;

pub(super) fn repo_diff_for_spec(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    spec: RepoDiffSpec,
) -> Result<RepoDiff, ErrCtx> {
    let kind = spec.kind;
    let bounded_table_rows =
        spec.mode == DiffMode::Rows && spec.table.is_some() && spec.row_page.is_some();
    let mut diff = match spec.target {
        RepoDiffTarget::Worktree { path } => diff_to_worktree(
            runtime,
            file,
            repo,
            None,
            path.as_deref(),
            bounded_table_rows,
        )?,
        RepoDiffTarget::RevisionToWorktree { rev, path } => diff_to_worktree(
            runtime,
            file,
            repo,
            Some(&rev),
            path.as_deref(),
            bounded_table_rows,
        )?,
        RepoDiffTarget::Staged { path } => {
            let path = repo_diff_path(repo, path.as_deref())?;
            repo.diff_staged(path.as_deref())?
        }
        RepoDiffTarget::Revisions { from, to, path } => {
            let path = repo_diff_path(repo, path.as_deref())?;
            repo.diff_revisions(&from, &to, path.as_deref())?
        }
        RepoDiffTarget::Root { to, path } => {
            let path = repo_diff_path(repo, path.as_deref())?;
            repo.diff_root(&to, path.as_deref())?
        }
    };
    filter_repo_diff_by_kind(&mut diff, kind);
    Ok(diff)
}

fn diff_to_worktree(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    rev: Option<&str>,
    path: Option<&str>,
    bounded_table_rows: bool,
) -> Result<RepoDiff, ErrCtx> {
    let path = repo_diff_path(repo, path)?;
    let current_key = repo.file_key(&file.tag)?;
    let Some(path_str) = path.as_deref() else {
        return repo_worktree_diff_for_filter(runtime, file, repo, rev, "");
    };
    if path_str == current_key {
        let state = current_repo_file_state(runtime, file)?;
        return Ok(match rev {
            Some(rev) => {
                repo.diff_revision_to_worktree_file(rev, &file.tag, state, Some(path_str))?
            }
            None => repo.diff_worktree_file(&file.tag, state, Some(path_str))?,
        });
    }
    let (key, physical_path) = repo_physical_path_arg(repo, Path::new(path_str))?;
    match std::fs::symlink_metadata(&physical_path) {
        Ok(m) if m.file_type().is_dir() => {
            repo_worktree_diff_for_filter(runtime, file, repo, rev, &key)
        }
        Ok(m) if !m.file_type().is_file() => Err(ErrCtx::InvalidCommand(
            format!("path `{}` is not a regular file", physical_path.display()).into(),
        )),
        Ok(_) if is_sqlite_database_path(&physical_path)? => {
            let expected = match rev {
                Some(rev) => repo.file_from_revision(rev, &physical_path)?,
                None => repo.index_file(&physical_path)?,
            };
            repo_diff_physical_sqlite_file_inner(
                runtime,
                repo,
                &physical_path,
                &key,
                expected,
                rev,
                bounded_table_rows,
            )
        }
        Ok(_) => Ok(match rev {
            Some(rev) => {
                repo.diff_revision_to_worktree_artifact(rev, &physical_path, Some(&key))?
            }
            None => repo.diff_worktree_artifact(&physical_path, Some(&key))?,
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let is_artifact = match rev {
                Some(rev) => repo.artifact_from_revision(rev, &physical_path)?.is_some(),
                None => {
                    repo.index_artifact(&physical_path)?.is_some()
                        || repo.head_artifact(&physical_path)?.is_some()
                }
            };
            Ok(match (rev, is_artifact) {
                (Some(rev), true) => repo.diff_revision_to_worktree_artifact_removal(
                    rev,
                    &physical_path,
                    Some(&key),
                )?,
                (Some(rev), false) => {
                    repo.diff_revision_to_worktree_file_removal(rev, &physical_path, Some(&key))?
                }
                (None, true) => repo.diff_worktree_artifact_removal(&physical_path, Some(&key))?,
                (None, false) => repo.diff_worktree_file_removal(&physical_path, Some(&key))?,
            })
        }
        Err(err) => Err(err.into()),
    }
}

pub(super) fn filter_repo_diff_by_kind(diff: &mut RepoDiff, kind: Option<RepoTrackedPathKind>) {
    if let Some(kind) = kind {
        diff.files.retain(|f| f.kind == kind);
        diff.artifacts.retain(|a| a.kind == kind);
        diff.refresh_paths();
    }
}

pub(super) fn repo_text_content_for_path(
    repo: &Repository,
    diff: &mut RepoDiff,
    path: &str,
    max_bytes: ByteUnit,
) -> Result<RepoTextContentDiff, ErrCtx> {
    let Some(artifact) = diff.artifacts.iter().find(|a| a.path == path).cloned() else {
        return pragma_err!(format!(
            "path `{path}` is not a changed artifact in this comparison"
        ));
    };
    let content = repo.diff_artifact_content(&artifact, max_bytes)?;
    diff.files.clear();
    diff.artifacts.retain(|a| a.path == path);
    diff.refresh_paths();
    Ok(content)
}

pub(super) fn repo_worktree_diff_for_filter(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    rev: Option<&str>,
    filter: &str,
) -> Result<RepoDiff, ErrCtx> {
    let from = match rev {
        Some(rev) => repo.resolve_revision(rev)?,
        None => "index".to_string(),
    };
    let mut diff = RepoDiff {
        from: from.clone(),
        to: "worktree".to_string(),
        paths: Vec::new(),
        files: Vec::new(),
        artifacts: Vec::new(),
    };
    let current_key = repo.file_key(&file.tag)?;
    let index_files = current_repo_files_for_checkout(repo)?;
    let index_artifacts = current_repo_artifacts_for_checkout(repo)?;
    let mut file_keys = BTreeSet::new();
    let mut artifact_keys = BTreeSet::new();
    let rev_commit = if rev.is_some() {
        let commit = repo.read_commit(&from)?;
        file_keys.extend(
            commit
                .files
                .keys()
                .chain(index_files.keys())
                .filter(|k| repo_key_matches_filter(k, filter))
                .cloned(),
        );
        artifact_keys.extend(
            commit
                .artifacts
                .keys()
                .chain(index_artifacts.keys())
                .filter(|k| repo_key_matches_filter(k, filter))
                .cloned(),
        );
        if current_key != ".graft"
            && !current_key.starts_with(".graft/")
            && repo_key_matches_filter(&current_key, filter)
        {
            file_keys.insert(current_key.clone());
        }
        Some(commit)
    } else {
        let status = repo_status_for_file(runtime, file, repo)?;
        for change in status
            .unstaged_changes
            .into_iter()
            .filter(|c| repo_key_matches_filter(&c.path, filter))
        {
            graft::repo::cancellation_checkpoint()?;
            if change.path == current_key
                || index_files.contains_key(&change.path)
                || change.kind == RepoTrackedPathKind::SqliteDatabase
            {
                file_keys.insert(change.path);
            } else {
                artifact_keys.insert(change.path);
            }
        }
        None
    };

    for key in file_keys {
        graft::repo::cancellation_checkpoint()?;
        let physical_path = repo.worktree().join(&key);
        let path_diff = if key == current_key {
            let state = current_repo_file_state(runtime, file)?;
            match rev {
                Some(rev) => {
                    repo.diff_revision_to_worktree_file(rev, &file.tag, state, Some(&key))?
                }
                None => repo.diff_worktree_file(&file.tag, state, Some(&key))?,
            }
        } else {
            match std::fs::symlink_metadata(&physical_path) {
                Ok(m) if m.file_type().is_file() => {
                    if !is_sqlite_database_path(&physical_path)? {
                        continue;
                    }
                    let expected = match &rev_commit {
                        Some(commit) => commit.files.get(&key).cloned(),
                        None => index_files.get(&key).cloned(),
                    };
                    repo_diff_physical_sqlite_file_inner(
                        runtime,
                        repo,
                        &physical_path,
                        &key,
                        expected,
                        rev,
                        false,
                    )?
                }
                Ok(_) => continue,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => match rev {
                    Some(rev) => repo.diff_revision_to_worktree_file_removal(
                        rev,
                        &physical_path,
                        Some(&key),
                    )?,
                    None => repo.diff_worktree_file_removal(&physical_path, Some(&key))?,
                },
                Err(err) => return Err(err.into()),
            }
        };
        append_repo_diff(&mut diff, path_diff);
    }

    for key in artifact_keys {
        graft::repo::cancellation_checkpoint()?;
        let physical_path = repo.worktree().join(&key);
        let path_diff = match std::fs::symlink_metadata(&physical_path) {
            Ok(m) if m.file_type().is_file() => match rev {
                Some(rev) => {
                    repo.diff_revision_to_worktree_artifact(rev, &physical_path, Some(&key))?
                }
                None => repo.diff_worktree_artifact(&physical_path, Some(&key))?,
            },
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => match rev {
                Some(rev) => repo.diff_revision_to_worktree_artifact_removal(
                    rev,
                    &physical_path,
                    Some(&key),
                )?,
                None => repo.diff_worktree_artifact_removal(&physical_path, Some(&key))?,
            },
            Err(err) => return Err(err.into()),
        };
        append_repo_diff(&mut diff, path_diff);
    }

    Ok(diff)
}

pub(super) fn append_repo_diff(target: &mut RepoDiff, mut source: RepoDiff) {
    target.files.append(&mut source.files);
    target.artifacts.append(&mut source.artifacts);
    target.refresh_paths();
}

pub(super) fn repo_key_matches_filter(key: &str, filter: &str) -> bool {
    filter.is_empty()
        || key == filter
        || key
            .strip_prefix(filter)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

pub(crate) fn repo_status_for_file(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
) -> Result<RepoStatus, ErrCtx> {
    let mut status = repo.status()?;
    let current_key = repo.file_key(&file.tag)?;
    let tracked = match repo.index_files() {
        Ok(tracked) => tracked,
        Err(graft::repo::RepoErr::UnresolvedConflicts) => return Ok(status),
        Err(err) => return Err(err.into()),
    };
    let tracked_artifacts = match repo.index_artifacts() {
        Ok(tracked) => tracked,
        Err(graft::repo::RepoErr::UnresolvedConflicts) => return Ok(status),
        Err(err) => return Err(err.into()),
    };
    let existing_tag_keys: std::collections::HashSet<String> = if runtime.has_persisted_storage()? {
        let mut keys = std::collections::HashSet::new();
        for item in runtime.tag_iter() {
            let (tag, _) = item?;
            if let Ok(key) = repo.file_key(&*tag) {
                keys.insert(key);
            }
        }
        keys
    } else {
        std::collections::HashSet::new()
    };
    for change in &mut status.unstaged_changes {
        graft::repo::cancellation_checkpoint()?;
        if change.path == current_key
            || (!existing_tag_keys.is_empty() && existing_tag_keys.contains(&change.path))
        {
            change.kind = RepoTrackedPathKind::SqliteDatabase;
            change.storage = RepoPathStorage::SqliteSnapshot;
        }
    }
    let current_staged_deleted = status
        .staged_changes
        .iter()
        .any(|c| c.path == current_key && c.change == graft::repo::RepoFileChange::Deleted);
    status.unstaged_changes.retain(|c| {
        if c.path == current_key
            && c.change == RepoWorktreeChangeKind::Untracked
            && current_staged_deleted
        {
            return false;
        }
        c.path == current_key
            || tracked.contains_key(&c.path)
            || tracked_artifacts.contains_key(&c.path)
            || c.change == RepoWorktreeChangeKind::Untracked
    });

    let push_diag = |diags: &mut Vec<graft::repo::RepoPathDiagnostic>,
                     path: &str,
                     diag_status: graft::repo::RepoPathDiagnosticStatus,
                     message: String| {
        diags.push(graft::repo::RepoPathDiagnostic {
            path: path.to_string(),
            status: diag_status,
            operation: "sqlite_status".to_string(),
            protected_by_index: false,
            message,
        });
    };

    for (key, expected_state) in tracked {
        graft::repo::cancellation_checkpoint()?;
        let bound_state = if key == current_key {
            Some(current_repo_file_state(runtime, file)?)
        } else if repo_key_uses_volume_binding(repo, &key)? {
            repo_file_state_for_key(runtime, repo, &key)?
        } else {
            None
        };
        if let Some(state) = bound_state {
            let matches = repo_file_state_content_eq(runtime, &state, &expected_state)?;
            status.unstaged_changes.retain(|c| c.path != key);
            if !matches {
                status
                    .unstaged_changes
                    .push(graft::repo::RepoWorktreeChange {
                        path: key,
                        change: RepoWorktreeChangeKind::Modified,
                        kind: RepoTrackedPathKind::SqliteDatabase,
                        storage: RepoPathStorage::SqliteSnapshot,
                    });
            }
            continue;
        }

        let physical_path = repo.worktree().join(&key);
        let change = match std::fs::symlink_metadata(&physical_path) {
            Ok(m) if !m.file_type().is_file() => continue,
            Ok(_) => match is_sqlite_database_path(&physical_path) {
                Ok(false) => {
                    push_diag(
                        &mut status.path_diagnostics,
                        &key,
                        graft::repo::RepoPathDiagnosticStatus::Corrupt,
                        "tracked SQLite worktree file is missing the SQLite header or was replaced by non-SQLite content".to_string(),
                    );
                    Some(RepoWorktreeChangeKind::Modified)
                }
                Err(error) => {
                    push_diag(
                        &mut status.path_diagnostics,
                        &key,
                        graft::repo::RepoPathDiagnosticStatus::AnalysisFailed,
                        error.to_string(),
                    );
                    Some(RepoWorktreeChangeKind::Modified)
                }
                Ok(true) => match physical_sqlite_file_matches_cached_state(
                    runtime,
                    repo,
                    &key,
                    &physical_path,
                    &expected_state,
                ) {
                    Ok(true) => None,
                    Ok(false) => Some(RepoWorktreeChangeKind::Modified),
                    Err(error) => {
                        push_diag(
                            &mut status.path_diagnostics,
                            &key,
                            graft::repo::RepoPathDiagnosticStatus::AnalysisFailed,
                            error.to_string(),
                        );
                        Some(RepoWorktreeChangeKind::Modified)
                    }
                },
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Some(RepoWorktreeChangeKind::Deleted)
            }
            Err(err) => return Err(err.into()),
        };

        if let Some(change) = change
            && !status.unstaged_changes.iter().any(|e| e.path == key)
        {
            status
                .unstaged_changes
                .push(graft::repo::RepoWorktreeChange {
                    path: key,
                    change,
                    kind: RepoTrackedPathKind::SqliteDatabase,
                    storage: RepoPathStorage::SqliteSnapshot,
                });
        }
    }
    status.unstaged_changes.sort_by(|a, b| a.path.cmp(&b.path));
    status.unstaged = status
        .unstaged_changes
        .iter()
        .map(|c| c.path.clone())
        .collect();
    status.refresh_summary_flags();
    Ok(status)
}

fn repo_diff_physical_sqlite_file_inner(
    runtime: &Runtime,
    repo: &Repository,
    physical_path: &Path,
    key: &str,
    expected: Option<CommitFileState>,
    rev: Option<&str>,
    bounded_table_rows: bool,
) -> Result<RepoDiff, ErrCtx> {
    let (matches, worktree_state) = super::sqlite_worktree::with_consistent_physical_sqlite_reader(
        physical_path,
        |physical| {
            let matches = if bounded_table_rows {
                false
            } else {
                expected
                    .as_ref()
                    .map(|exp| physical.matches_cached_state(runtime, repo, key, exp))
                    .transpose()?
                    .unwrap_or(false)
            };
            Ok((matches, physical.worktree_state()))
        },
    )?;
    let state = if matches {
        expected
            .clone()
            .expect("matching physical file has an expected state")
    } else {
        CommitFileState {
            volume: VolumeId::EMPTY,
            snapshot: RepoSnapshot {
                page_count: worktree_state.page_count,
                ranges: Vec::new(),
            },
        }
    };
    let mut diff = match rev {
        Some(rev) => repo.diff_revision_to_worktree_file(rev, physical_path, state, Some(key))?,
        None => repo.diff_worktree_file(physical_path, state, Some(key))?,
    };
    if !matches {
        let file = diff
            .files
            .iter_mut()
            .find(|f| f.path == key)
            .expect("changed physical SQLite file should produce a diff entry");
        if bounded_table_rows {
            file.from = expected;
        }
        file.to = None;
        file.worktree = Some(worktree_state);
    }
    Ok(diff)
}

pub(super) fn repo_has_work_in_progress_for_file(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
) -> Result<bool, ErrCtx> {
    let status = repo_status_for_file(runtime, file, repo)?;
    repo_status_has_work_in_progress_for_file(file, repo, &status)
}

pub(super) fn repo_status_has_work_in_progress_for_file(
    file: &RepositorySessionContext,
    repo: &Repository,
    status: &RepoStatus,
) -> Result<bool, ErrCtx> {
    let current_key = repo.file_key(&file.tag)?;
    let has_blocking_unstaged = status
        .unstaged_changes
        .iter()
        .any(|c| c.change != RepoWorktreeChangeKind::Untracked || c.path == current_key);
    Ok(has_blocking_unstaged
        || !status.staged.is_empty()
        || !status.conflicted.is_empty()
        || status.merge_head.is_some())
}

pub(super) fn ensure_checkout_plan_preserves_untracked_paths(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    plan: &CheckoutPlan,
) -> Result<(), ErrCtx> {
    let status = repo_status_for_file(runtime, file, repo)?;
    ensure_checkout_plan_preserves_untracked_paths_with_status(file, repo, plan, &status)
}

pub(super) fn ensure_checkout_plan_preserves_untracked_paths_with_status(
    file: &RepositorySessionContext,
    repo: &Repository,
    plan: &CheckoutPlan,
    status: &RepoStatus,
) -> Result<(), ErrCtx> {
    let keys: BTreeSet<String> = plan
        .files
        .keys()
        .chain(plan.artifacts.keys())
        .cloned()
        .collect();
    ensure_checkout_keys_preserve_untracked_paths_with_status(file, repo, &keys, status)
}

pub(super) fn ensure_checkout_key_preserves_untracked_path(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    key: &str,
) -> Result<(), ErrCtx> {
    ensure_checkout_keys_preserve_untracked_paths(
        runtime,
        file,
        repo,
        &BTreeSet::from([key.to_string()]),
    )
}

pub(super) fn ensure_checkout_keys_preserve_untracked_paths(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    keys: &BTreeSet<String>,
) -> Result<(), ErrCtx> {
    if keys.is_empty() {
        return Ok(());
    }
    let status = repo_status_for_file(runtime, file, repo)?;
    ensure_checkout_keys_preserve_untracked_paths_with_status(file, repo, keys, &status)
}

fn ensure_checkout_keys_preserve_untracked_paths_with_status(
    file: &RepositorySessionContext,
    repo: &Repository,
    keys: &BTreeSet<String>,
    status: &RepoStatus,
) -> Result<(), ErrCtx> {
    if keys.is_empty() {
        return Ok(());
    }
    let current_key = repo.file_key(&file.tag)?;
    let overwritten: Vec<String> = status
        .unstaged_changes
        .iter()
        .filter(|c| {
            c.change == RepoWorktreeChangeKind::Untracked
                && c.path != current_key
                && keys.contains(&c.path)
        })
        .map(|c| c.path.clone())
        .collect();
    if overwritten.is_empty() {
        return Ok(());
    }
    pragma_err!(format!(
        "cannot checkout because untracked paths would be overwritten: {}",
        overwritten.join(", ")
    ))
}

pub(super) fn repo_file_state_content_eq(
    runtime: &Runtime,
    left: &CommitFileState,
    right: &CommitFileState,
) -> Result<bool, ErrCtx> {
    if left.snapshot.page_count != right.snapshot.page_count {
        return Ok(false);
    }
    Ok(runtime.snapshot_checksum(&left.snapshot.to_snapshot())?
        == runtime.snapshot_checksum(&right.snapshot.to_snapshot())?)
}

pub(super) fn staged_commit_table_summary_for_file(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
) -> Result<Vec<CommitTableSummary>, ErrCtx> {
    let index = repo.read_index()?;
    if !index.has_conflicts() {
        let head_tree = repo.head_tree_state_arc()?;
        let touches_sqlite = index.stage0_entries().any(|entry| {
            entry.file.is_some()
                || head_tree
                    .as_ref()
                    .is_some_and(|tree| tree.0.contains_key(&entry.path))
        });
        if !touches_sqlite {
            return Ok(Vec::new());
        }
    }
    let diff = repo.diff_staged(None)?;
    let mut by_name = BTreeMap::<String, CommitTableSummary>::new();
    for f in &diff.files {
        for summary in repo_file_table_summary(runtime, repo, f, Some(file))? {
            merge_table_summary(&mut by_name, summary);
        }
    }
    Ok(by_name.into_values().collect())
}

fn convert_table_summaries(
    summaries: Vec<crate::row_level_diff::BoundedTableSummary>,
) -> Vec<CommitTableSummary> {
    summaries
        .into_iter()
        .filter_map(|s| table_summary(s.table_name, s.inserts, s.deletes, s.updates))
        .collect()
}

fn repo_file_table_summary(
    runtime: &Runtime,
    repo: &Repository,
    file: &graft::repo::RepoFileDiff,
    prepared_file: Option<&RepositorySessionContext>,
) -> Result<Vec<CommitTableSummary>, ErrCtx> {
    match (&file.from, &file.to) {
        (Some(from), Some(to)) => {
            if let Some(summaries) =
                prepared_file.and_then(|pf| pf.row_merge_table_summaries(&file.path, from, to))
            {
                return Ok(summaries);
            }
            let from_snap = from.snapshot.to_snapshot();
            let to_snap = to.snapshot.to_snapshot();
            if from_snap.is_empty() {
                return snapshot_table_summary(runtime, &to_snap, SnapshotSummaryMode::Inserted);
            }
            if to_snap.is_empty() {
                return snapshot_table_summary(runtime, &from_snap, SnapshotSummaryMode::Deleted);
            }
            if let Some(summaries) = staged_worktree_table_summary(
                runtime,
                repo,
                file,
                &from_snap,
                &to_snap,
                prepared_file,
            )? {
                return Ok(summaries);
            }
            let from_reader = runtime.snapshot_reader(from_snap.clone());
            let to_reader = runtime.snapshot_reader(to_snap.clone());
            let from_lsn = from_snap.head().map_or(LSN::FIRST, |(_, lsn)| lsn);
            let to_lsn = to_snap.head().map_or(LSN::FIRST, |(_, lsn)| lsn);
            let candidate_pages = runtime
                .snapshot_changed_page_candidates(&from_snap, &to_snap)
                .ok();
            let diff = crate::row_level_diff::bounded_row_level_diff_readers_with_candidates(
                &from_reader,
                &to_reader,
                from_lsn,
                to_lsn,
                &crate::row_level_diff::BoundedRowDiffMode::Summary,
                None,
                candidate_pages.as_ref(),
            )
            .map_err(|e| ErrCtx::InvalidCommand(format!("Diff error: {e:?}").into()))?;
            Ok(convert_table_summaries(diff.summaries))
        }
        (None, Some(to)) => snapshot_table_summary(
            runtime,
            &to.snapshot.to_snapshot(),
            SnapshotSummaryMode::Inserted,
        ),
        (Some(from), None) => snapshot_table_summary(
            runtime,
            &from.snapshot.to_snapshot(),
            SnapshotSummaryMode::Deleted,
        ),
        (None, None) => Ok(Vec::new()),
    }
}

fn staged_worktree_table_summary(
    runtime: &Runtime,
    repo: &Repository,
    file: &graft::repo::RepoFileDiff,
    from_snap: &graft::snapshot::Snapshot,
    to_snap: &graft::snapshot::Snapshot,
    prepared_file: Option<&RepositorySessionContext>,
) -> Result<Option<Vec<CommitTableSummary>>, ErrCtx> {
    let prepared = prepared_file.and_then(|pf| pf.prepared_sqlite_stage(&file.path));
    let (tables, candidate_pages) = match (&file.from, &file.to, prepared.as_ref()) {
        (Some(from), Some(to), Some(prepared)) if prepared.matches(from, to) => (
            prepared.table_candidates()?,
            Some(prepared.changed_pages().clone()),
        ),
        _ => {
            let physical_path = repo.worktree().join(&file.path);
            let metadata = match std::fs::symlink_metadata(&physical_path) {
                Ok(m) if m.file_type().is_file() => m,
                Ok(_) => return Ok(None),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            if metadata.len() < 100 || !is_sqlite_database_path(&physical_path)? {
                return Ok(None);
            }
            let physical = PhysicalSqliteReader::open(&physical_path)?;
            let from_reader = runtime.snapshot_reader(from_snap.clone());
            let to_reader = runtime.snapshot_reader(to_snap.clone());
            (
                physical.staged_table_candidates(&to_reader, &from_reader)?,
                runtime
                    .snapshot_changed_page_candidates(from_snap, to_snap)
                    .ok(),
            )
        }
    };
    let Some(tables) = tables else {
        return Ok(None);
    };
    let from_reader = runtime.snapshot_reader(from_snap.clone());
    let to_reader = runtime.snapshot_reader(to_snap.clone());
    let from_lsn = from_snap.head().map_or(LSN::FIRST, |(_, lsn)| lsn);
    let to_lsn = to_snap.head().map_or(LSN::FIRST, |(_, lsn)| lsn);
    let diff = crate::row_level_diff::bounded_row_level_diff_readers_with_candidates(
        &from_reader,
        &to_reader,
        from_lsn,
        to_lsn,
        &crate::row_level_diff::BoundedRowDiffMode::Summary,
        Some(&tables),
        candidate_pages.as_ref(),
    )
    .map_err(|e| ErrCtx::InvalidCommand(format!("Diff error: {e:?}").into()))?;
    Ok(Some(convert_table_summaries(diff.summaries)))
}

#[derive(Debug, Clone, Copy)]
pub(super) enum SnapshotSummaryMode {
    Inserted,
    Deleted,
}

pub(super) fn snapshot_table_summary(
    runtime: &Runtime,
    snapshot: &graft::snapshot::Snapshot,
    mode: SnapshotSummaryMode,
) -> Result<Vec<CommitTableSummary>, ErrCtx> {
    if snapshot.is_empty() {
        return Ok(Vec::new());
    }
    let reader = runtime.snapshot_reader(snapshot.clone());
    let materialized = crate::row_level_diff::MaterializedSnapshot::from_reader(&reader, "summary")
        .map_err(|e| ErrCtx::InvalidCommand(format!("Snapshot error: {e}").into()))?;
    let connection = materialized.connection();
    let master = crate::row_level_diff::read_master_table_sqlite(connection, "summary")
        .map_err(|e| ErrCtx::InvalidCommand(format!("Schema error: {e}").into()))?;
    let ignored_tables = crate::row_level_diff::ignored_row_diff_tables(&master, &[]);
    let mut summaries = Vec::new();
    for entry in master {
        if !crate::row_level_diff::is_diffable_table(&entry, &ignored_tables) {
            continue;
        }
        let row_count: i64 = connection
            .query_row(
                &format!(
                    "SELECT count(*) FROM {}",
                    crate::row_level_diff::quote_identifier(&entry.name)
                ),
                [],
                |row| row.get(0),
            )
            .map_err(|e| {
                ErrCtx::InvalidCommand(
                    format!("Could not count rows in table '{}': {e}", entry.name).into(),
                )
            })?;
        let row_count = usize::try_from(row_count).map_err(|_| {
            ErrCtx::InvalidCommand(format!("Invalid row count for table '{}'", entry.name).into())
        })?;
        let summary = match mode {
            SnapshotSummaryMode::Inserted => table_summary(entry.name, row_count, 0, 0),
            SnapshotSummaryMode::Deleted => table_summary(entry.name, 0, row_count, 0),
        };
        if let Some(summary) = summary {
            summaries.push(summary);
        }
    }
    Ok(summaries)
}

pub(super) fn table_summary(
    name: String,
    inserts: usize,
    deletes: usize,
    updates: usize,
) -> Option<CommitTableSummary> {
    if name.is_empty() || inserts + deletes + updates == 0 {
        None
    } else {
        Some(CommitTableSummary { name, inserts, deletes, updates })
    }
}

pub(super) fn merge_table_summary(
    by_name: &mut BTreeMap<String, CommitTableSummary>,
    summary: CommitTableSummary,
) {
    by_name
        .entry(summary.name.clone())
        .and_modify(|e| {
            e.inserts += summary.inserts;
            e.deletes += summary.deletes;
            e.updates += summary.updates;
        })
        .or_insert(summary);
}

pub(super) fn is_sqlite_database_path(path: &Path) -> Result<bool, ErrCtx> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let mut magic = [0_u8; SQLITE_DATABASE_MAGIC.len()];
    match file.read_exact(&mut magic) {
        Ok(()) => Ok(&magic == SQLITE_DATABASE_MAGIC),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn is_sqlite_sidecar_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with("-wal") || n.ends_with("-shm") || n.ends_with("-journal"))
}

pub(super) fn current_repo_file_state(
    runtime: &Runtime,
    file: &RepositorySessionContext,
) -> Result<CommitFileState, ErrCtx> {
    let volume = file.ensure_volume()?;
    let snapshot = file.snapshot_or_latest()?;
    Ok(CommitFileState {
        volume,
        snapshot: repo_snapshot_with_commit_hashes(runtime, &snapshot)?,
    })
}

pub(super) fn repo_file_state_for_key(
    runtime: &Runtime,
    repo: &Repository,
    key: &str,
) -> Result<Option<CommitFileState>, ErrCtx> {
    let Some(volume) = repo_key_volume_id(runtime, repo, key)? else {
        return Ok(None);
    };
    let snapshot = runtime.volume_snapshot(&volume)?;
    Ok(Some(CommitFileState {
        volume,
        snapshot: repo_snapshot_with_commit_hashes(runtime, &snapshot)?,
    }))
}

pub(super) fn repo_key_uses_volume_binding(repo: &Repository, key: &str) -> Result<bool, ErrCtx> {
    if !repo.config()?.worktree.materialize_sqlite {
        return Ok(true);
    }
    if !repo.worktree().join(key).try_exists()? {
        return Ok(false);
    }
    Ok(repo.dirty_paths()?.iter().any(|dirty| dirty == key))
}

pub(super) fn repo_key_volume_id(
    runtime: &Runtime,
    repo: &Repository,
    key: &str,
) -> Result<Option<VolumeId>, ErrCtx> {
    Ok(runtime.tag_get(&repo.worktree().join(key).to_string_lossy())?)
}

pub(super) fn repo_snapshot_with_commit_hashes(
    runtime: &Runtime,
    snapshot: &graft::snapshot::Snapshot,
) -> Result<RepoSnapshot, ErrCtx> {
    let mut ranges = Vec::new();
    for range in snapshot.iter() {
        let mut commits = Vec::new();
        for lsn in range.lsns.iter() {
            let commit_hash =
                repo_storage_commit_hash(runtime, &range.log, lsn)?.ok_or_else(|| {
                    ErrCtx::InvalidCommand(
                        format!(
                            "snapshot references missing storage commit {:?}/{}",
                            range.log, lsn
                        )
                        .into(),
                    )
                })?;
            commits.push(RepoStorageCommit { lsn, commit_hash });
        }
        ranges.push(RepoLogRange {
            log: range.log.clone(),
            start: *range.lsns.start(),
            end: *range.lsns.end(),
            commits,
        });
    }
    Ok(RepoSnapshot { page_count: snapshot.page_count, ranges })
}

/// Computes read-only JSON diffs for a batch of normalized repository-relative paths in one
/// repository pass, avoiding repeated index/HEAD/config loads and loose-object writes for plain
/// worktree artifacts.
pub(crate) fn run_repo_diff_paths_batch(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    paths: &[String],
    options: &crate::repo_service::RepositoryDiffOptions,
) -> Result<Vec<(String, serde_json::Value)>, ErrCtx> {
    if !file.is_idle() {
        return pragma_err!("cannot diff while there is an open transaction");
    }
    let plain_worktree = !options.staged
        && options.root.is_none()
        && options.from.is_none()
        && options.to.is_none()
        && options.mode != Some(DiffMode::Rows)
        && options.mode != Some(DiffMode::SqliteSummary)
        && options.table.is_none();

    if !plain_worktree || paths.is_empty() {
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            graft::repo::cancellation_checkpoint()?;
            let mut per_path = options.clone();
            per_path.path = Some(path.clone());
            let cmd = crate::repo_service::RepositoryCommand::diff(per_path)?;
            let raw = cmd.eval_with(runtime, file)?.ok_or_else(|| {
                ErrCtx::InvalidCommand("diff command produced no JSON output".into())
            })?;
            let value: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|e| ErrCtx::InvalidCommand(e.to_string().into()))?;
            out.push((path.clone(), value));
        }
        return Ok(out);
    }

    let repo = repo_for_file(file)?;
    let index = repo.read_index()?;
    if index.has_conflicts() {
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            graft::repo::cancellation_checkpoint()?;
            let mut per_path = options.clone();
            per_path.path = Some(path.clone());
            let cmd = crate::repo_service::RepositoryCommand::diff(per_path)?;
            let raw = cmd.eval_with(runtime, file)?.ok_or_else(|| {
                ErrCtx::InvalidCommand("diff command produced no JSON output".into())
            })?;
            let value: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|e| ErrCtx::InvalidCommand(e.to_string().into()))?;
            out.push((path.clone(), value));
        }
        return Ok(out);
    }

    let (current_head, current_branch) = repo_head_and_branch(&repo)?;
    let current_key = repo.file_key(&file.tag)?;
    let head_tree = repo.head_tree_state_arc()?;
    let file_config = repo.file_config()?;
    let stage0_by_path: std::collections::HashMap<&str, &graft::repo::index::IndexEntry> = index
        .stage0_entries()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();

    let mut fast_jobs: Vec<(usize, String, Option<graft::repo::CommitArtifactState>)> = Vec::new();
    let mut results: Vec<Option<(String, serde_json::Value)>> = vec![None; paths.len()];

    for (idx, path) in paths.iter().enumerate() {
        graft::repo::cancellation_checkpoint()?;
        let physical_path = repo.worktree().join(path);
        let is_plain_file = path != &current_key
            && std::fs::symlink_metadata(&physical_path).is_ok_and(|m| m.file_type().is_file())
            && !is_sqlite_database_path(&physical_path)?;
        let expected_is_sqlite = if let Some(entry) = stage0_by_path.get(path.as_str()) {
            entry.file.is_some()
        } else {
            head_tree
                .as_ref()
                .is_some_and(|tree| tree.0.contains_key(path))
        };
        if is_plain_file && !expected_is_sqlite {
            let expected_art = if let Some(entry) = stage0_by_path.get(path.as_str()) {
                entry.artifact.clone()
            } else {
                head_tree
                    .as_ref()
                    .and_then(|tree| tree.1.get(path).cloned())
            };
            fast_jobs.push((idx, path.clone(), expected_art));
        } else {
            let mut per_path = options.clone();
            per_path.path = Some(path.clone());
            let cmd = crate::repo_service::RepositoryCommand::diff(per_path)?;
            let raw = cmd.eval_with(runtime, file)?.ok_or_else(|| {
                ErrCtx::InvalidCommand("diff command produced no JSON output".into())
            })?;
            let value: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|e| ErrCtx::InvalidCommand(e.to_string().into()))?;
            results[idx] = Some((path.clone(), value));
        }
    }

    let compute_one = |(idx, path, expected_art): (
        usize,
        String,
        Option<graft::repo::CommitArtifactState>,
    )|
     -> Result<(usize, String, serde_json::Value), ErrCtx> {
        graft::repo::cancellation_checkpoint()?;
        let diff =
            repo.diff_worktree_artifact_readonly_with_state(&path, expected_art, &file_config)?;
        let value = serde_json::to_value(&JsonRepoDiffOutcome {
            current_head: current_head.clone(),
            current_branch: current_branch.clone(),
            kind: None,
            diff,
            content: None::<graft::repo::RepoTextContentDiff>,
        })
        .map_err(|e| ErrCtx::InvalidCommand(e.to_string().into()))?;
        Ok((idx, path, value))
    };

    if fast_jobs.len() < 16 {
        for job in fast_jobs {
            let (idx, path, value) = compute_one(job)?;
            results[idx] = Some((path, value));
        }
    } else {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8)
            .min(fast_jobs.len());
        let chunk_size = fast_jobs.len().div_ceil(workers);
        let mut iter = fast_jobs.into_iter();
        let mut chunks = Vec::with_capacity(workers);
        loop {
            let chunk: Vec<_> = iter.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            chunks.push(chunk);
        }
        type DiffBatchPart = Result<Vec<(usize, String, serde_json::Value)>, ErrCtx>;
        let cancel_ctx = graft::repo::CancellationContext::current();
        let parts: Vec<DiffBatchPart> = std::thread::scope(|scope| {
            chunks
                .into_iter()
                .map(|chunk| {
                    let cancel_ctx = cancel_ctx.clone();
                    scope.spawn(move || {
                        cancel_ctx.run(|| {
                            let mut out = Vec::with_capacity(chunk.len());
                            for job in chunk {
                                out.push(compute_one(job)?);
                            }
                            Ok(out)
                        })
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().expect("diff batch worker panicked"))
                .collect()
        });
        for part in parts {
            for (idx, path, value) in part? {
                results[idx] = Some((path, value));
            }
        }
    }

    Ok(results
        .into_iter()
        .map(|entry| entry.expect("every diff batch path produces a result"))
        .collect())
}
