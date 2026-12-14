use super::*;
use crate::row_level_diff as rld;

macro_rules! label_fn {
    ($name:ident($ty:ty) { $($pat:pat => $out:expr),+ $(,)? }) => {
        pub(super) fn $name(v: $ty) -> &'static str {
            match v { $($pat => $out,)+ }
        }
    };
}

macro_rules! diff_one_sided {
    ($runtime:expr, $resolver:expr, $file:expr, $diff_readers:path, $arg:expr) => {
        match (&$file.from, &$file.to) {
            (None, Some(to)) => {
                let (snap, lsn) = resolve_snap_lsn(&$resolver, to)?;
                let (empty, reader) = (empty_sqlite_reader()?, $runtime.snapshot_reader(snap));
                Some($diff_readers(&empty, &reader, LSN::FIRST, lsn, $arg))
            }
            (Some(from), None) => {
                let (snap, lsn) = resolve_snap_lsn(&$resolver, from)?;
                let (empty, reader) = (empty_sqlite_reader()?, $runtime.snapshot_reader(snap));
                Some($diff_readers(
                    &reader,
                    &empty,
                    lsn,
                    lsn.saturating_next(),
                    $arg,
                ))
            }
            _ => None,
        }
    };
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(12)]
}

fn fmt_opt<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "?".to_string(), |v| v.to_string())
}

fn write_path_section(f: &mut String, heading: &str, paths: &[String]) -> Result<(), ErrCtx> {
    if !paths.is_empty() {
        writeln!(f, "{heading}:")?;
        for path in paths {
            writeln!(f, "  {path}")?;
        }
    }
    Ok(())
}

fn write_audit_issues(
    f: &mut String,
    heading: &str,
    audit: &RepoArtifactAudit,
) -> Result<(), ErrCtx> {
    writeln!(f, "{heading}")?;
    for i in &audit.issues {
        writeln!(
            f,
            "  {}: {} ({})",
            repo_artifact_audit_issue_label(i.kind),
            i.path,
            i.message
        )?;
    }
    Ok(())
}

fn write_merge_paths(
    f: &mut String,
    merge_base: Option<&String>,
    staged: &[String],
    conflicted: &[String],
) -> Result<(), ErrCtx> {
    if let Some(base) = merge_base {
        writeln!(f, "Merge base {}", short_id(base))?;
    }
    write_path_section(f, "Staged paths", staged)?;
    write_path_section(f, "Unmerged paths", conflicted)
}

fn write_large_file_entry(
    f: &mut String,
    hash: &impl std::fmt::Display,
    status: &str,
    size: u64,
    store_path: &str,
    paths: &[String],
    message: Option<&str>,
) -> Result<(), ErrCtx> {
    let suffix = message.map(|m| format!(", {m}")).unwrap_or_default();
    writeln!(
        f,
        "  {hash} ({status}, {size} byte(s), {store_path}, paths: {}{suffix})",
        paths.join(", ")
    )?;
    Ok(())
}

fn format_list<T>(
    items: &[T],
    empty: &str,
    mut write_item: impl FnMut(&mut String, &T) -> Result<(), ErrCtx>,
) -> Result<String, ErrCtx> {
    let mut f = String::new();
    if items.is_empty() {
        writeln!(&mut f, "{empty}")?;
        return Ok(f);
    }
    for item in items {
        write_item(&mut f, item)?;
    }
    Ok(f)
}

fn diff_snapshot_resolver<'a>(runtime: &'a Runtime, repo: &Repository) -> RepoSnapshotResolver<'a> {
    RepoSnapshotResolver::local_then_remote(
        runtime,
        repo_default_remote_store(repo),
        RepoSnapshotPurpose::Diff,
        SnapshotHashPolicy::AllowHydratedMismatch,
    )
}

fn resolve_snap_lsn(
    resolver: &RepoSnapshotResolver<'_>,
    state: &CommitFileState,
) -> Result<(graft::snapshot::Snapshot, LSN), ErrCtx> {
    resolver.resolve_snapshot(&state.snapshot)?;
    let snap = state.snapshot.to_snapshot();
    let lsn = snap.head().map_or(LSN::FIRST, |(_, lsn)| lsn);
    Ok((snap, lsn))
}

label_fn!(repo_file_change_label(RepoFileChange) {
    RepoFileChange::Added => "added",
    RepoFileChange::Deleted => "deleted",
    RepoFileChange::Modified => "modified",
    RepoFileChange::Renamed => "renamed",
});
label_fn!(worktree_change_label(RepoWorktreeChangeKind) {
    RepoWorktreeChangeKind::Modified => "modified",
    RepoWorktreeChangeKind::Deleted => "deleted",
    RepoWorktreeChangeKind::Untracked => "untracked",
});
label_fn!(large_file_fetch_status_label(RepoLargeFileFetchStatus) {
    RepoLargeFileFetchStatus::Present => "present",
    RepoLargeFileFetchStatus::Fetched => "fetched",
});
label_fn!(large_file_status_state_label(RepoLargeFileStatusState) {
    RepoLargeFileStatusState::Present => "present",
    RepoLargeFileStatusState::Missing => "missing",
    RepoLargeFileStatusState::Invalid => "invalid",
});
label_fn!(repo_artifact_audit_issue_label(RepoArtifactAuditIssueKind) {
    RepoArtifactAuditIssueKind::MissingObject => "missing object",
    RepoArtifactAuditIssueKind::InvalidObject => "invalid object",
    RepoArtifactAuditIssueKind::MissingExternalPayload => "missing external payload",
    RepoArtifactAuditIssueKind::InvalidExternalPayload => "invalid external payload",
});
label_fn!(presence_label(Option<bool>) {
    Some(true) => "present",
    Some(false) => "missing",
    None => "n/a",
});
label_fn!(repo_tracked_path_kind_label(RepoTrackedPathKind) {
    RepoTrackedPathKind::SqliteDatabase => "sqlite",
    RepoTrackedPathKind::TextFile => "text file",
    RepoTrackedPathKind::BinaryFile => "binary file",
});
label_fn!(repo_path_storage_label(RepoPathStorage) {
    RepoPathStorage::SqliteSnapshot => "sqlite snapshot",
    RepoPathStorage::Inline => "inline",
    RepoPathStorage::External => "external",
});
label_fn!(repo_index_stage_label(graft::repo::index::IndexStage) {
    graft::repo::index::IndexStage::Normal => "normal",
    graft::repo::index::IndexStage::Base => "base",
    graft::repo::index::IndexStage::Ours => "ours",
    graft::repo::index::IndexStage::Theirs => "theirs",
});
label_fn!(repo_tracked_path_kind_json_label(RepoTrackedPathKind) {
    RepoTrackedPathKind::SqliteDatabase => "sqlite_database",
    RepoTrackedPathKind::TextFile => "text_file",
    RepoTrackedPathKind::BinaryFile => "binary_file",
});
label_fn!(repo_path_storage_json_label(RepoPathStorage) {
    RepoPathStorage::SqliteSnapshot => "sqlite_snapshot",
    RepoPathStorage::Inline => "inline",
    RepoPathStorage::External => "external",
});

pub(super) fn repo_artifact_state_label(state: &CommitArtifactState) -> &'static str {
    if state.is_large() {
        "external payload"
    } else {
        "file"
    }
}

pub(super) fn option_object_id_label(id: Option<&graft::repo::object::ObjectId>) -> String {
    fmt_opt(id)
}

pub(super) fn format_fetch_all_outcome(outcome: &FetchAllOutcome) -> Result<String, ErrCtx> {
    let mut f = String::new();
    let commits: usize = outcome.branches.iter().map(|b| b.commits).sum();
    let n = outcome.branches.len();
    writeln!(
        &mut f,
        "Fetched {} ({n} {}, {commits} new {})",
        outcome.remote,
        pluralize!(n, "branch"),
        pluralize!(commits, "commit")
    )?;
    for b in &outcome.branches {
        writeln!(
            &mut f,
            "  {}/{} at {} ({} new {})",
            b.remote,
            b.branch,
            short_id(&b.head),
            b.commits,
            pluralize!(b.commits, "commit")
        )?;
    }
    Ok(f)
}

pub(super) fn format_push_all_outcome(outcome: &PushAllOutcome) -> Result<String, ErrCtx> {
    let mut f = String::new();
    let commits: usize = outcome.branches.iter().map(|b| b.commits).sum();
    let verb = if outcome.branches.iter().any(|b| b.forced) {
        "Force-pushed"
    } else {
        "Pushed"
    };
    let n = outcome.branches.len();
    writeln!(
        &mut f,
        "{verb} {} ({n} {}, {commits} {})",
        outcome.remote,
        pluralize!(n, "branch"),
        pluralize!(commits, "commit")
    )?;
    for b in &outcome.branches {
        if b.deleted {
            writeln!(
                &mut f,
                "  Deleted {}/{} (was {})",
                b.remote,
                b.remote_branch,
                short_id(&b.head)
            )?;
        } else {
            let plus = if b.forced { "+" } else { "" };
            writeln!(
                &mut f,
                "  {plus}{}/{} at {} ({} {})",
                b.remote,
                b.remote_branch,
                short_id(&b.head),
                b.commits,
                pluralize!(b.commits, "commit")
            )?;
        }
    }
    Ok(f)
}

pub(super) fn format_repo_diff(diff: &RepoDiff) -> Result<String, ErrCtx> {
    let mut f = String::new();
    writeln!(
        &mut f,
        "Diff {}..{}",
        short_id(&diff.from),
        short_id(&diff.to)
    )?;
    if diff.files.is_empty() && diff.artifacts.is_empty() {
        writeln!(&mut f, "No changes.")?;
        return Ok(f);
    }
    for file in &diff.files {
        writeln!(
            &mut f,
            "{}: {}",
            repo_file_change_label(file.change),
            file.path
        )?;
        if let Some(from) = &file.from {
            writeln!(
                &mut f,
                "  from: {} page(s), {} range(s)",
                from.snapshot.page_count,
                from.snapshot.ranges.len()
            )?;
        }
        if let Some(to) = &file.to {
            writeln!(
                &mut f,
                "  to:   {} page(s), {} range(s)",
                to.snapshot.page_count,
                to.snapshot.ranges.len()
            )?;
        } else if let Some(wt) = &file.worktree {
            writeln!(
                &mut f,
                "  to:   {} page(s), physical worktree",
                wt.page_count
            )?;
        }
    }
    for artifact in &diff.artifacts {
        writeln!(
            &mut f,
            "{}: {}",
            repo_file_change_label(artifact.change),
            artifact.path
        )?;
        for (label, state) in [("from:", &artifact.from), ("to:  ", &artifact.to)] {
            if let Some(s) = state {
                writeln!(
                    &mut f,
                    "  {label} {} byte(s), {}, {}",
                    s.size(),
                    repo_artifact_state_label(s),
                    s.content_hash()
                )?;
            }
        }
    }
    Ok(f)
}

pub(super) fn format_repo_row_diff(
    runtime: &Runtime,
    repo: &Repository,
    diff: &RepoDiff,
    table: Option<&str>,
) -> Result<String, ErrCtx> {
    let mut f = String::new();
    writeln!(
        &mut f,
        "Row Diff {}..{}",
        short_id(&diff.from),
        short_id(&diff.to)
    )?;
    if diff.files.is_empty() {
        writeln!(&mut f, "No changes.")?;
        return Ok(f);
    }
    for file in &diff.files {
        let change = repo_file_change_label(file.change);
        writeln!(&mut f, "{change}: {}", file.path)?;
        match repo_file_row_diff(runtime, repo, file, table)? {
            Some(row_diff) => write_indented(&mut f, &row_diff.to_report(), "  ")?,
            None => writeln!(
                &mut f,
                "  Row diff unavailable for {change} database snapshots."
            )?,
        }
    }
    Ok(f)
}

pub(super) fn repo_file_row_diff(
    runtime: &Runtime,
    repo: &Repository,
    file: &graft::repo::RepoFileDiff,
    table: Option<&str>,
) -> Result<Option<rld::RowLevelDiff>, ErrCtx> {
    let resolver = diff_snapshot_resolver(runtime, repo);
    let map_err =
        |err| ErrCtx::InvalidCommand(format!("Row diff error for `{}`: {err:?}", file.path).into());
    if file.worktree.is_some() {
        let physical = PhysicalSqliteReader::open(&repo.worktree().join(&file.path))?;
        let diff = if let Some(from) = &file.from {
            let (snap, lsn) = resolve_snap_lsn(&resolver, from)?;
            let reader = runtime.snapshot_reader(snap);
            rld::row_level_diff_readers_for_table(
                &reader,
                &physical,
                lsn,
                lsn.saturating_next(),
                table,
            )
        } else {
            let empty = empty_sqlite_reader()?;
            rld::row_level_diff_readers_for_table(
                &empty,
                &physical,
                LSN::FIRST,
                LSN::FIRST.saturating_next(),
                table,
            )
        };
        return diff.map(Some).map_err(map_err);
    }
    let diff = if let (Some(from), Some(to)) = (&file.from, &file.to) {
        let (from_snap, _) = resolve_snap_lsn(&resolver, from)?;
        let (to_snap, _) = resolve_snap_lsn(&resolver, to)?;
        rld::row_level_diff_snapshots_for_table(runtime, &from_snap, &to_snap, table)
    } else if let Some(diff) = diff_one_sided!(
        runtime,
        resolver,
        file,
        rld::row_level_diff_readers_for_table,
        table
    ) {
        diff
    } else {
        return Ok(None);
    };
    diff.map(Some).map_err(map_err)
}

pub(super) fn repo_file_bounded_row_diff(
    runtime: &Runtime,
    repo: &Repository,
    file: &graft::repo::RepoFileDiff,
    mode: &rld::BoundedRowDiffMode,
) -> Result<Option<rld::BoundedRowLevelDiff>, ErrCtx> {
    let resolver = diff_snapshot_resolver(runtime, repo);
    let map_err = |err| {
        ErrCtx::InvalidCommand(
            format!("Bounded row diff error for `{}`: {err:?}", file.path).into(),
        )
    };
    if file.worktree.is_some() {
        let physical_path = repo.worktree().join(&file.path);
        return super::sqlite_worktree::with_consistent_physical_sqlite_reader(
            &physical_path,
            |physical| {
                let rows = if let Some(from) = &file.from {
                    let (snap, lsn) = resolve_snap_lsn(&resolver, from)?;
                    let reader = runtime.snapshot_reader(snap);
                    let candidate_pages = physical
                        .changed_page_candidates_for_state(repo, &file.path, from, &reader)?;
                    let summary_tables = matches!(mode, rld::BoundedRowDiffMode::Summary)
                        .then(|| {
                            physical.cached_changed_table_candidates(
                                runtime, repo, &file.path, from, &reader,
                            )
                        })
                        .transpose()?
                        .flatten();
                    rld::bounded_row_level_diff_readers_with_candidates(
                        &reader,
                        physical,
                        lsn,
                        lsn.saturating_next(),
                        mode,
                        summary_tables.as_ref(),
                        candidate_pages.as_ref(),
                    )
                } else {
                    let empty = empty_sqlite_reader()?;
                    rld::bounded_row_level_diff_readers(
                        &empty,
                        physical,
                        LSN::FIRST,
                        LSN::FIRST.saturating_next(),
                        mode,
                    )
                };
                rows.map(Some).map_err(map_err)
            },
        );
    }
    let result = if let (Some(from), Some(to)) = (&file.from, &file.to) {
        let (from_snap, from_lsn) = resolve_snap_lsn(&resolver, from)?;
        let (to_snap, to_lsn) = resolve_snap_lsn(&resolver, to)?;
        let candidate_pages = runtime
            .snapshot_changed_page_candidates(&from_snap, &to_snap)
            .ok();
        let (from_r, to_r) = (
            runtime.snapshot_reader(from_snap),
            runtime.snapshot_reader(to_snap),
        );
        rld::bounded_row_level_diff_readers_with_candidates(
            &from_r,
            &to_r,
            from_lsn,
            to_lsn,
            mode,
            None,
            candidate_pages.as_ref(),
        )
    } else if let Some(res) = diff_one_sided!(
        runtime,
        resolver,
        file,
        rld::bounded_row_level_diff_readers,
        mode
    ) {
        res
    } else {
        return Ok(None);
    };
    result.map(Some).map_err(map_err)
}

fn empty_sqlite_reader() -> Result<PhysicalSqliteReader, ErrCtx> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("empty.sqlite");
    let connection = rusqlite::Connection::open(&path)?;
    connection.pragma_update(None, "page_size", PAGESIZE.as_u32())?;
    connection.execute_batch("VACUUM")?;
    drop(connection);
    PhysicalSqliteReader::open(&path)
}

pub(super) fn repo_default_remote_store(repo: &Repository) -> Option<Arc<Remote>> {
    let remote = repo_default_remote(repo, None).ok()?;
    repo.remote_store(&remote).ok().map(Arc::new)
}

pub(super) fn write_indented(out: &mut String, text: &str, prefix: &str) -> Result<(), ErrCtx> {
    for line in text.lines() {
        writeln!(out, "{prefix}{line}")?;
    }
    Ok(())
}

pub(super) fn format_repo_show(commit: &graft::repo::CommitObject) -> Result<String, ErrCtx> {
    let mut f = String::new();
    writeln!(&mut f, "commit {}", commit.id)?;
    let parents = if commit.parents.is_empty() {
        commit.parent.as_slice()
    } else {
        commit.parents.as_slice()
    };
    for parent in parents {
        writeln!(&mut f, "parent {parent}")?;
    }
    if let Some(tree) = &commit.tree {
        writeln!(&mut f, "tree {tree}")?;
    }
    writeln!(
        &mut f,
        "date {}\n\n    {}",
        format_unix_millis(commit.timestamp_ms),
        commit.message
    )?;
    if !commit.files.is_empty() {
        writeln!(&mut f, "\nFiles:")?;
        for (path, s) in &commit.files {
            writeln!(
                &mut f,
                "  {path} ({} page(s), {} range(s))",
                s.snapshot.page_count,
                s.snapshot.ranges.len()
            )?;
        }
    }
    if !commit.artifacts.is_empty() {
        writeln!(&mut f, "\nArtifacts:")?;
        for (path, s) in &commit.artifacts {
            writeln!(
                &mut f,
                "  {path} ({} byte(s), {}, {})",
                s.size(),
                repo_artifact_state_label(s),
                s.content_hash()
            )?;
        }
    }
    Ok(f)
}

pub(super) fn format_repo_status(status: &RepoStatus) -> Result<String, ErrCtx> {
    let mut f = String::new();
    match &status.head {
        Head::Branch { name } => writeln!(&mut f, "On branch {name}")?,
        Head::Detached { commit } => writeln!(&mut f, "HEAD detached at {commit}")?,
    }
    if let Some(up) = &status.upstream {
        writeln!(&mut f, "Tracking: {}/{}", up.remote, up.branch)?;
    }
    writeln!(
        &mut f,
        "Repository: {}\nFormat: v{}",
        status.worktree.display(),
        status.repository_format_version
    )?;
    match &status.head_target {
        Some(target) => writeln!(&mut f, "HEAD: {target}")?,
        None => writeln!(&mut f, "No commits yet")?,
    }
    if let Some(merge_head) = &status.merge_head {
        writeln!(&mut f, "Merge in progress with {}", short_id(merge_head))?;
    }
    write_path_section(&mut f, "Unmerged paths", &status.conflicted)?;
    write_path_section(&mut f, "Changes to be committed", &status.staged)?;
    if !status.unstaged_changes.is_empty() || !status.unstaged.is_empty() {
        writeln!(
            &mut f,
            "Changes not staged for commit.\n  (use 'graft add <path>' or 'graft add --all' to stage)"
        )?;
        if !status.unstaged_changes.is_empty() {
            for c in &status.unstaged_changes {
                writeln!(&mut f, "  {}: {}", worktree_change_label(c.change), c.path)?;
            }
        } else {
            for path in &status.unstaged {
                writeln!(&mut f, "  {path}")?;
            }
        }
    }
    if status.unstaged.is_empty()
        && status.staged.is_empty()
        && status.conflicted.is_empty()
        && status.merge_head.is_none()
    {
        writeln!(&mut f, "Worktree clean.")?;
    }
    Ok(f)
}

pub(super) fn format_repo_artifact_audit(audit: &RepoArtifactAudit) -> Result<String, ErrCtx> {
    let mut f = String::new();
    if audit.ok() {
        writeln!(&mut f, "Repository artifact payloads OK.")?;
    } else {
        write_audit_issues(&mut f, "Repository artifact payload issues:", audit)?;
    }
    writeln!(
        &mut f,
        "Artifacts: {}\nExternal payloads: {}",
        audit.artifacts, audit.external_payloads
    )?;
    Ok(f)
}

pub(super) fn format_repo_artifact_repair(
    outcome: &RepoArtifactRepairOutcome,
) -> Result<String, ErrCtx> {
    let mut f = String::new();
    writeln!(
        &mut f,
        "Repaired repository artifact payloads from {}.\nFetched objects: {}\nFetched external payloads: {}\nIssues before: {}\nIssues after: {}",
        outcome.remote,
        outcome.fetched_objects,
        outcome.fetched_external_payloads,
        outcome.before.issues.len(),
        outcome.after.issues.len(),
    )?;
    if !outcome.after.ok() {
        write_audit_issues(
            &mut f,
            "Remaining repository artifact payload issues:",
            &outcome.after,
        )?;
    }
    writeln!(
        &mut f,
        "Artifacts: {}\nExternal payloads: {}",
        outcome.after.artifacts, outcome.after.external_payloads
    )?;
    Ok(f)
}

pub(super) fn format_large_file_fetch_outcome(
    outcome: &RepoLargeFileFetchOutcome,
) -> Result<String, ErrCtx> {
    let mut f = String::new();
    if outcome.external_payloads == 0 {
        writeln!(
            &mut f,
            "No external payloads referenced by {}.",
            outcome.target
        )?;
    } else if outcome.fetched_payloads == 0 {
        writeln!(
            &mut f,
            "External payloads already present for {}.",
            outcome.target
        )?;
    } else {
        writeln!(
            &mut f,
            "Fetched {} external payload(s), {} byte(s), from {}.",
            outcome.fetched_payloads, outcome.fetched_bytes, outcome.remote
        )?;
    }
    writeln!(
        &mut f,
        "Remote: {}\nTarget: {}\nExternal payloads: {}\nAlready present: {}",
        outcome.remote, outcome.target, outcome.external_payloads, outcome.already_present_payloads
    )?;
    for file in &outcome.files {
        write_large_file_entry(
            &mut f,
            &file.content_hash,
            large_file_fetch_status_label(file.status),
            file.size,
            &file.store_path,
            &file.paths,
            None,
        )?;
    }
    Ok(f)
}

pub(super) fn format_large_file_status_outcome(
    outcome: &RepoLargeFileStatusOutcome,
) -> Result<String, ErrCtx> {
    let mut f = String::new();
    if outcome.external_payloads == 0 {
        writeln!(
            &mut f,
            "No external payloads referenced by {}.",
            outcome.target
        )?;
    } else {
        writeln!(
            &mut f,
            "External payloads for {}: {} present, {} missing, {} invalid.",
            outcome.target,
            outcome.present_payloads,
            outcome.missing_payloads,
            outcome.invalid_payloads
        )?;
    }
    writeln!(
        &mut f,
        "External payloads: {}\nPresent bytes: {}\nMissing bytes: {}\nInvalid bytes: {}",
        outcome.external_payloads,
        outcome.present_bytes,
        outcome.missing_bytes,
        outcome.invalid_bytes
    )?;
    for file in &outcome.files {
        write_large_file_entry(
            &mut f,
            &file.content_hash,
            large_file_status_state_label(file.status),
            file.size,
            &file.store_path,
            &file.paths,
            file.message.as_deref(),
        )?;
    }
    Ok(f)
}

pub(super) fn format_large_file_prune_outcome(
    outcome: &RepoLargeFilePruneOutcome,
) -> Result<String, ErrCtx> {
    let mut f = String::new();
    if outcome.candidate_payloads == 0 {
        writeln!(&mut f, "No unreferenced external payloads.")?;
    } else if outcome.dry_run {
        writeln!(
            &mut f,
            "Would prune {} external payload(s), {} byte(s).",
            outcome.candidate_payloads, outcome.candidate_bytes
        )?;
    } else {
        writeln!(
            &mut f,
            "Pruned {} external payload(s), {} byte(s).",
            outcome.pruned_payloads, outcome.pruned_bytes
        )?;
    }
    writeln!(
        &mut f,
        "Referenced external payloads: {}",
        outcome.referenced_payloads
    )?;
    for file in &outcome.files {
        writeln!(
            &mut f,
            "  {} ({} byte(s), {})",
            file.content_hash, file.size, file.path
        )?;
    }
    Ok(f)
}

pub(super) fn format_storage_gc_outcome(report: &RepositoryGcReport) -> Result<String, ErrCtx> {
    let mut f = String::new();
    let outcome = &report.storage;
    if outcome.candidate_volumes == 0
        && outcome.candidate_commits == 0
        && outcome.candidate_segments == 0
        && outcome.candidate_pages == 0
    {
        writeln!(&mut f, "No unreachable SQLite storage records.")?;
    } else {
        let (verb, vols, commits, segs, pages, bytes) = if outcome.dry_run {
            (
                "Would prune",
                outcome.candidate_volumes,
                outcome.candidate_commits,
                outcome.candidate_segments,
                outcome.candidate_pages,
                outcome.candidate_page_bytes,
            )
        } else {
            (
                "Pruned",
                outcome.pruned_volumes,
                outcome.pruned_commits,
                outcome.pruned_segments,
                outcome.pruned_pages,
                outcome.pruned_page_bytes,
            )
        };
        writeln!(
            &mut f,
            "{verb} {vols} volume(s), {commits} commit(s), {segs} segment(s), and {pages} page(s) ({bytes} byte(s))."
        )?;
    }
    writeln!(
        &mut f,
        "Retained {} volume(s), {} commit(s), {} segment(s), and {} page(s).",
        outcome.retained_volumes,
        outcome.retained_commits,
        outcome.retained_segments,
        outcome.retained_pages
    )?;
    writeln!(
        &mut f,
        "Repository size: {} -> {}",
        ByteUnit::new(report.repository_bytes_before),
        ByteUnit::new(report.repository_bytes_after)
    )?;
    writeln!(
        &mut f,
        "Reclaimed: {}",
        ByteUnit::new(report.reclaimed_bytes)
    )?;
    Ok(f)
}

pub(super) fn format_repo_tracked_paths(paths: &[RepoTrackedPath]) -> Result<String, ErrCtx> {
    format_repo_path_inventory(paths, "No tracked paths.")
}

pub(super) fn format_repo_untracked_paths(paths: &[RepoTrackedPath]) -> Result<String, ErrCtx> {
    format_repo_path_inventory(paths, "No untracked paths.")
}

pub(super) fn format_repo_path_inventory(
    paths: &[RepoTrackedPath],
    empty: &str,
) -> Result<String, ErrCtx> {
    format_list(paths, empty, |f, p| {
        let (kind, storage) = (
            repo_tracked_path_kind_label(p.kind),
            repo_path_storage_label(p.storage),
        );
        if p.kind == RepoTrackedPathKind::SqliteDatabase
            && let Some(pages) = p.page_count
        {
            writeln!(f, "{} ({kind}, {storage}, {pages} page(s))", p.path)?;
        } else {
            writeln!(
                f,
                "{} ({kind}, {storage}, {} byte(s))",
                p.path,
                fmt_opt(p.size)
            )?;
        }
        Ok(())
    })
}

pub(super) fn format_repo_tracked_path_details(
    paths: &[RepoTrackedPathDetail],
) -> Result<String, ErrCtx> {
    format_list(paths, "No tracked paths.", |f, p| {
        let storage = repo_path_storage_label(p.storage);
        match p.kind {
            RepoTrackedPathKind::SqliteDatabase => {
                writeln!(
                    f,
                    "{} (sqlite, {storage}, {} page(s))",
                    p.path,
                    fmt_opt(p.page_count)
                )?;
            }
            RepoTrackedPathKind::TextFile | RepoTrackedPathKind::BinaryFile => {
                let kind = repo_tracked_path_kind_label(p.kind);
                let payload = if p.storage == RepoPathStorage::External {
                    format!(", payload {}", presence_label(p.external_payload_present))
                } else {
                    String::new()
                };
                writeln!(
                    f,
                    "{} ({kind}, {storage}, {} byte(s), oid {}, hash {}, object {}{payload})",
                    p.path,
                    fmt_opt(p.size),
                    option_object_id_label(p.oid.as_ref()),
                    option_object_id_label(p.content_hash.as_ref()),
                    presence_label(p.object_present),
                )?;
            }
        }
        Ok(())
    })
}

pub(super) fn format_repo_tracked_path_entries(
    paths: &[RepoTrackedPathEntry],
) -> Result<String, ErrCtx> {
    format_list(paths, "No tracked paths.", |f, p| {
        let mode = p
            .mode
            .map_or_else(|| "------".to_string(), |m| m.to_string());
        let oid = p.oid.as_ref().map_or("------------", |o| o.short());
        let (stage, kind, storage) = (
            repo_index_stage_label(p.stage),
            repo_tracked_path_kind_label(p.kind),
            repo_path_storage_label(p.storage),
        );
        let metric = match p.kind {
            RepoTrackedPathKind::SqliteDatabase => format!("{} page(s)", fmt_opt(p.page_count)),
            RepoTrackedPathKind::TextFile | RepoTrackedPathKind::BinaryFile => {
                format!("{} byte(s)", fmt_opt(p.size))
            }
        };
        writeln!(
            f,
            "{stage} {mode} {oid} {} ({kind}, {storage}, {metric})",
            p.path
        )?;
        Ok(())
    })
}

pub(super) fn format_repo_config_entry(entry: &RepoConfigEntry) -> Result<String, ErrCtx> {
    format_repo_config_entries(std::slice::from_ref(entry))
}

pub(super) fn format_repo_config_entries(entries: &[RepoConfigEntry]) -> Result<String, ErrCtx> {
    let mut f = String::new();
    for entry in entries {
        writeln!(&mut f, "{} = {}", entry.key, entry.value)?;
    }
    Ok(f)
}

pub(super) fn format_conflicts(status: &RepoStatus) -> Result<String, ErrCtx> {
    let mut f = String::new();
    if status.conflicted.is_empty() {
        writeln!(&mut f, "No conflicts.")?;
        return Ok(f);
    }
    write_path_section(&mut f, "Unmerged paths", &status.conflicted)?;
    writeln!(
        &mut f,
        "\nResolve a path with `graft resolve --ours <path>`, `graft resolve --theirs <path>`, or `graft resolve --manual <path>`."
    )?;
    Ok(f)
}

pub(super) fn format_branches(
    branches: &[BranchInfo],
    remote_branches: &[RemoteBranchRef],
    mode: BranchListMode,
) -> Result<String, ErrCtx> {
    if branches.is_empty() && remote_branches.is_empty() && !matches!(mode, BranchListMode::Remote)
    {
        return Ok("No branches.".to_string());
    }
    if remote_branches.is_empty() && matches!(mode, BranchListMode::Remote) {
        return Ok("No remote branches.".to_string());
    }
    let mut f = String::new();
    if !matches!(mode, BranchListMode::Remote) {
        for b in branches {
            let marker = if b.current { "*" } else { " " };
            let target = b.target.as_deref().map_or("(unborn)", short_id);
            let upstream = b
                .upstream
                .as_ref()
                .map(|u| format!(" [{}/{}]", u.remote, u.branch))
                .unwrap_or_default();
            writeln!(&mut f, "{marker} {:<24} {target}{upstream}", b.name)?;
        }
    }
    if mode.includes_remote() {
        let prefix = if matches!(mode, BranchListMode::All) {
            "remotes/"
        } else {
            ""
        };
        for b in remote_branches {
            let name = format!("{prefix}{}/{}", b.remote, b.branch);
            writeln!(&mut f, "  {name:<24} {}", short_id(&b.head))?;
        }
    }
    Ok(f)
}

pub(super) fn format_branch_created(branch: &BranchInfo) -> String {
    match &branch.target {
        Some(t) => format!("Created branch '{}' at {}", branch.name, short_id(t)),
        None => format!("Created unborn branch '{}'", branch.name),
    }
}

pub(super) fn format_branch_upstream(branch: &BranchInfo) -> String {
    match &branch.upstream {
        Some(u) => format!(
            "Branch '{}' set to track {}/{}",
            branch.name, u.remote, u.branch
        ),
        None => format!("Branch '{}' has no upstream", branch.name),
    }
}

pub(super) fn format_branch_upstream_unset(branch: &BranchInfo) -> String {
    format!("Branch '{}' upstream unset", branch.name)
}

pub(super) fn format_branch_deleted(branch: &BranchInfo, force: bool) -> String {
    let forced = if force { " forcibly" } else { "" };
    match &branch.target {
        Some(t) => format!(
            "Deleted branch '{}'{} (was {})",
            branch.name,
            forced,
            short_id(t)
        ),
        None => format!("Deleted unborn branch '{}'{}", branch.name, forced),
    }
}

pub(super) fn format_branch_renamed(old: &str, branch: &BranchInfo, force: bool) -> String {
    let forced = if force { " forcibly" } else { "" };
    match &branch.target {
        Some(t) => format!(
            "Renamed branch '{old}' to '{}'{} at {}",
            branch.name,
            forced,
            short_id(t)
        ),
        None => format!(
            "Renamed unborn branch '{old}' to '{}'{}",
            branch.name, forced
        ),
    }
}

pub(super) fn format_repo_tags(tags: &[TagInfo]) -> Result<String, ErrCtx> {
    if tags.is_empty() {
        return Ok("No tags.".to_string());
    }
    let mut f = String::new();
    for tag in tags {
        let ann = if tag.annotated {
            format!(" (annotated {})", short_id(&tag.object))
        } else {
            String::new()
        };
        writeln!(&mut f, "{:<24} {}{ann}", tag.name, short_id(&tag.target))?;
    }
    Ok(f)
}

pub(super) fn format_tag_created(tag: &TagInfo) -> String {
    if tag.annotated {
        format!(
            "Created annotated tag '{}' at {} ({})",
            tag.name,
            short_id(&tag.target),
            short_id(&tag.object)
        )
    } else {
        format!("Created tag '{}' at {}", tag.name, short_id(&tag.target))
    }
}

pub(super) fn format_tag_deleted(tag: &TagInfo) -> String {
    if tag.annotated {
        format!(
            "Deleted annotated tag '{}' (was {} via {})",
            tag.name,
            short_id(&tag.target),
            short_id(&tag.object)
        )
    } else {
        format!("Deleted tag '{}' (was {})", tag.name, short_id(&tag.target))
    }
}

pub(super) fn format_merge_outcome(outcome: &MergeOutcome) -> Result<String, ErrCtx> {
    let mut f = String::new();
    match outcome {
        MergeOutcome::FastForward { from: Some(from), to } => {
            writeln!(&mut f, "Fast-forward {}..{}", short_id(from), short_id(to))?
        }
        MergeOutcome::FastForward { from: None, to } => {
            writeln!(&mut f, "Fast-forward to {}", short_id(to))?
        }
        MergeOutcome::AlreadyUpToDate { head } => {
            writeln!(&mut f, "Already up to date at {}", short_id(head))?
        }
        MergeOutcome::Merged {
            target, merge_base, staged, conflicted, ..
        } => {
            writeln!(&mut f, "Merged {}", short_id(target))?;
            write_merge_paths(&mut f, merge_base.as_ref(), staged, conflicted)?;
            if staged.is_empty() && conflicted.is_empty() {
                writeln!(&mut f, "No changes.")?;
            }
        }
    }
    Ok(f)
}

pub(super) fn format_merge_outcome_with_row_auto_merge(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    outcome: &MergeOutcome,
    row_auto_merge: Option<&RowAutoMergeResult>,
    remote: Option<Arc<Remote>>,
) -> Result<String, ErrCtx> {
    let display = row_auto_merge.filter(|r| r.resolved).map_or_else(
        || outcome.clone(),
        |r| merge_outcome_with_row_auto_merge(outcome, &r.key),
    );
    let mut f = format_merge_outcome(&display)?;
    if let Some(result) = row_auto_merge {
        append_row_auto_merge_result(&mut f, result)?;
    } else {
        append_row_merge_analysis(&mut f, runtime, file, repo, outcome, remote)?;
    }
    Ok(f)
}

pub(super) fn merge_outcome_with_row_auto_merge(outcome: &MergeOutcome, key: &str) -> MergeOutcome {
    let MergeOutcome::Merged {
        head,
        target,
        merge_base,
        staged,
        conflicted,
    } = outcome
    else {
        return outcome.clone();
    };
    let mut staged = staged.clone();
    if !staged.iter().any(|p| p == key) {
        staged.push(key.to_string());
        staged.sort();
    }
    let conflicted = conflicted
        .iter()
        .filter(|p| p.as_str() != key)
        .cloned()
        .collect();
    MergeOutcome::Merged {
        head: head.clone(),
        target: target.clone(),
        merge_base: merge_base.clone(),
        staged,
        conflicted,
    }
}

pub(super) fn append_row_auto_merge_result(
    output: &mut String,
    result: &RowAutoMergeResult,
) -> Result<(), ErrCtx> {
    if !output.ends_with('\n') {
        output.push('\n');
    }
    writeln!(
        output,
        "Row-level auto-merged {}:\n  applied {} row change(s) from theirs\n  ours: {} row change(s)\n  theirs: {} row change(s)",
        result.key, result.applied_changes, result.ours_changes, result.theirs_changes
    )?;
    if result.requires_validation {
        writeln!(
            output,
            "  candidate requires application recomputation and validation before staging"
        )?;
    }
    Ok(())
}

pub(super) fn format_pull_outcome(outcome: &PullOutcome) -> Result<String, ErrCtx> {
    let mut f = String::new();
    writeln!(
        &mut f,
        "Fetched {}/{} at {} ({} new commits)",
        outcome.remote,
        outcome.remote_branch,
        short_id(&outcome.head),
        outcome.commits
    )?;
    match &outcome.merge {
        MergeOutcome::FastForward { from: Some(from), to } => {
            writeln!(
                &mut f,
                "Fast-forwarded {} {}..{}",
                outcome.local_branch,
                short_id(from),
                short_id(to)
            )?;
        }
        MergeOutcome::FastForward { from: None, to } => {
            writeln!(
                &mut f,
                "Fast-forwarded {} to {}",
                outcome.local_branch,
                short_id(to)
            )?;
        }
        MergeOutcome::AlreadyUpToDate { head } => {
            writeln!(
                &mut f,
                "{} already up to date at {}",
                outcome.local_branch,
                short_id(head)
            )?;
        }
        MergeOutcome::Merged {
            target, merge_base, staged, conflicted, ..
        } => {
            writeln!(
                &mut f,
                "Merged {}/{} ({}) into {}",
                outcome.remote,
                outcome.remote_branch,
                short_id(target),
                outcome.local_branch
            )?;
            write_merge_paths(&mut f, merge_base.as_ref(), staged, conflicted)?;
            if conflicted.is_empty() {
                writeln!(&mut f, "Commit to complete the merge.")?;
            }
        }
    }
    Ok(f)
}

pub(super) fn format_pull_outcome_with_row_analysis(
    runtime: &Runtime,
    file: &RepositorySessionContext,
    repo: &Repository,
    outcome: &PullOutcome,
    remote: Option<Arc<Remote>>,
) -> Result<String, ErrCtx> {
    let mut f = format_pull_outcome(outcome)?;
    append_row_merge_analysis(&mut f, runtime, file, repo, &outcome.merge, remote)?;
    Ok(f)
}
