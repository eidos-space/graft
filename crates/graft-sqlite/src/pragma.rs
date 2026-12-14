use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    fs::File,
    io::{Read, Seek, SeekFrom, Write as IoWrite},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{
    error::ErrCtx,
    session::{RepositorySessionContext, should_discover_repo},
};
use graft::core::{
    LogId, PageCount, PageIdx, VolumeId,
    byte_unit::ByteUnit,
    lsn::{LSN, LSNRangeExt},
    page::{PAGESIZE, Page},
};
use graft::remote::{Remote, RemoteConfig};
use graft::repo::{
    BranchInfo, BranchUpstream, CheckoutPlan, CommitArtifactState, CommitFileState, CommitObject,
    CommitTableSummary, FetchAllOutcome, FetchOutcome, Head, MergeOutcome, MergePlan, PullOutcome,
    PushAllOutcome, PushOutcome, RemoteBranchRef, RemoteInfo, RemotePruneOutcome,
    RepoArtifactAudit, RepoArtifactAuditIssueKind, RepoArtifactRepairOutcome, RepoConfigEntry,
    RepoDiff, RepoFileChange, RepoLargeFileFetchOutcome, RepoLargeFileFetchStatus,
    RepoLargeFilePruneOutcome, RepoLargeFileStatusOutcome, RepoLargeFileStatusState, RepoLogRange,
    RepoPathStorage, RepoSnapshot, RepoStatus, RepoStorageCommit, RepoTextContentDiff,
    RepoTrackedPath, RepoTrackedPathDetail, RepoTrackedPathEntry, RepoTrackedPathKind,
    RepoWorktreeChangeKind, RepoWorktreeFileState, Repository, ResetMode, ResetOutcome, TagInfo,
};
use graft::{rt::runtime::Runtime, volume_reader::VolumeRead, volume_writer::VolumeWrite};
use indoc::formatdoc;
use parking_lot::Mutex;
use rusqlite::config::DbConfig;
use serde::{Deserialize, Serialize};

macro_rules! pluralize {
    ($n:expr, $s:literal) => {
        if $n == 1 { $s } else { concat!($s, "s") }
    };
}

macro_rules! pragma_err {
    ($msg:expr) => {
        Err(ErrCtx::InvalidCommand($msg.into()))
    };
}

macro_rules! json_obj {
    (@step $m:ident;) => {};
    (@step $m:ident; ? $k:literal => $v:expr $(, $($rest:tt)*)?) => {
        json_map_insert_opt(&mut $m, $k, $v)?;
        json_obj!(@step $m; $($($rest)*)?);
    };
    (@step $m:ident; * $k:literal => $v:expr $(, $($rest:tt)*)?) => {
        json_map_insert_vec(&mut $m, $k, $v)?;
        json_obj!(@step $m; $($($rest)*)?);
    };
    (@step $m:ident; ! $k:literal => $v:expr $(, $($rest:tt)*)?) => {
        if $v { json_map_insert(&mut $m, $k, true)?; }
        json_obj!(@step $m; $($($rest)*)?);
    };
    (@step $m:ident; $k:literal => $v:expr $(, $($rest:tt)*)?) => {
        json_map_insert(&mut $m, $k, $v)?;
        json_obj!(@step $m; $($($rest)*)?);
    };
    ($($tt:tt)*) => {{
        let mut _m = serde_json::Map::new();
        json_obj!(@step _m; $($tt)*);
        serde_json::Value::Object(_m)
    }};
}

pub(crate) mod output_types;
pub(crate) mod parse;
pub(crate) mod repo_checkout;
pub(crate) mod repo_conflicts;
pub(crate) mod repo_core;
pub(crate) mod repo_diff;
mod repo_history;
mod repo_merge;
mod repo_output;
mod repo_paths;
mod repo_refs;
mod repo_remote_output;
pub(crate) mod repo_snapshot;
pub(crate) mod repo_staging;
mod repo_switch;
mod repo_sync;
pub(crate) mod row_diff;
mod row_merge_output;
pub(crate) mod spec;
pub(crate) mod sqlite_worktree;

use self::{
    output_types::*, repo_checkout::*, repo_conflicts::*, repo_core::*, repo_diff::*,
    repo_history::*, repo_merge::*, repo_output::*, repo_paths::*, repo_refs::*,
    repo_remote_output::*, repo_snapshot::*, repo_staging::*, repo_switch::*, repo_sync::*,
    row_diff::*, row_merge_output::*, spec::*, sqlite_worktree::*,
};

const SQLITE_DATABASE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(1);

fn civil_from_unix_ms(timestamp_ms: u64) -> (i64, u32, u32, u32, u32, u32, i64) {
    let seconds = (timestamp_ms / 1000) as i64;
    let days = seconds.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = (z - era * 146_097) as u32;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = (year_of_era as i64) + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    let ds = seconds.rem_euclid(86_400) as u32;
    (year, month, day, ds / 3_600, (ds / 60) % 60, ds % 60, days)
}

fn format_unix_millis(timestamp_ms: u64) -> String {
    let (y, m, d, hh, mm, ss, _) = civil_from_unix_ms(timestamp_ms);
    format!("{y}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

fn format_git_log_date(timestamp_ms: u64) -> String {
    let (y, m, d, hh, mm, ss, days) = civil_from_unix_ms(timestamp_ms);
    let wd = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][(days + 4).rem_euclid(7) as usize];
    let mon = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(m - 1) as usize];
    format!("{wd} {mon} {d:>2} {hh:02}:{mm:02}:{ss:02} {y} +0000")
}

pub(crate) enum GraftCommand {
    Tags {
        mode: JsonTagsMode,
    },
    RepoCheckout {
        spec: RepoCheckoutSpec,
    },
    Restore {
        spec: RepoRestoreSpec,
    },
    Export {
        spec: RepoExportSpec,
    },
    Status {
        spec: StatusSpec,
    },
    RepoInit {
        spec: RepoInitSpec,
    },
    RepoClone {
        spec: RepoCloneSpec,
    },
    Add {
        spec: RepoAddSpec,
    },
    Remove {
        spec: RepoRemoveSpec,
    },
    Commit {
        message: String,
    },
    Branch {
        mode: BranchListMode,
    },
    BranchCreate {
        name: String,
        start_point: Option<String>,
    },
    BranchDelete {
        name: String,
        force: bool,
    },
    BranchRename {
        old: Option<String>,
        new: String,
        force: bool,
    },
    BranchUpstream {
        branch: Option<String>,
        remote: String,
        remote_branch: String,
    },
    BranchUnsetUpstream {
        branch: Option<String>,
    },
    TagCreate {
        name: String,
        target: Option<String>,
        message: Option<String>,
    },
    TagDelete {
        name: String,
    },
    SwitchBranch {
        name: String,
        force: bool,
    },
    SwitchCreate {
        name: String,
        start_point: Option<String>,
        force: bool,
    },
    Merge {
        rev: String,
    },
    MergeAbort,
    MergeContinue {
        message: String,
        validate_worktree: bool,
    },
    Conflicts,
    Resolve {
        spec: RepoResolveSpec,
    },
    ResolveTableConflict {
        path: PathBuf,
        table: String,
        side: ResolveSide,
    },
    UnresolveConflict {
        path: PathBuf,
    },
    RecordMergePathResolution {
        path: PathBuf,
        resolution: &'static str,
    },
    RemoteAdd {
        name: String,
        config: RemoteConfig,
    },
    RemoteRemove {
        name: String,
    },
    RemoteRename {
        old: String,
        new: String,
    },
    RemoteGetUrl {
        name: String,
    },
    RemoteSetUrl {
        name: String,
        config: RemoteConfig,
    },
    RemotePrune {
        name: String,
    },
    LsRemote {
        name: String,
    },
    Remotes,
    Fetch {
        remote: Option<String>,
        branch: Option<String>,
        refspec: Option<String>,
        all: bool,
    },
    Pull {
        remote: Option<String>,
        branch: Option<String>,
        refspec: Option<String>,
        all: bool,
    },
    Push {
        remote: Option<String>,
        branch: Option<String>,
        refspec: Option<String>,
        all: bool,
        force: bool,
    },
    RepoAudit {
        spec: RepoAuditSpec,
    },
    LargeFileFetch {
        spec: LargeFileFetchSpec,
        operation: &'static str,
    },
    LargeFileStatus {
        spec: LargeFileStatusSpec,
        operation: &'static str,
    },
    LargeFilePrune {
        spec: LargeFilePruneSpec,
        operation: &'static str,
    },
    StorageGc {
        spec: StorageGcSpec,
    },
    LsFiles {
        spec: LsFilesSpec,
    },
    ConfigGet {
        key: String,
    },
    ConfigList {
        mode: JsonConfigListMode,
    },
    ConfigSet {
        key: String,
        value: String,
    },
    ConfigUnset {
        key: String,
    },
    Log {
        spec: JsonLogSpec,
    },
    Reset {
        rev: String,
        mode: ResetMode,
    },
    RepoDiff {
        spec: RepoDiffSpec,
    },
    Show {
        target: String,
    },
}

fn require_idle(file: &RepositorySessionContext, action: &str) -> Result<(), ErrCtx> {
    if !file.is_idle() {
        return pragma_err!(format!(
            "cannot {action} while there is an open transaction"
        ));
    }
    Ok(())
}

impl GraftCommand {
    pub(crate) fn eval_metadata(
        self,
        json: bool,
        repo: &Repository,
    ) -> Result<Option<String>, ErrCtx> {
        match self {
            GraftCommand::Log { spec } if json => eval_json_repo_log(repo, spec),
            GraftCommand::Log { .. } => Ok(Some(format_repo_log(repo)?)),
            _ => pragma_err!("repository command requires an open storage session"),
        }
    }

    pub(crate) fn eval_persisted_status(
        self,
        json: bool,
        repo: &Repository,
        status: RepoStatus,
    ) -> Result<Option<String>, ErrCtx> {
        match self {
            GraftCommand::Status { spec } => {
                let status = filter_repo_status_by_kind(status, spec.kind);
                if !json {
                    return Ok(Some(format_repo_status(&status)?));
                }
                Ok(Some(to_json(&JsonRepoStatus {
                    current_head: status.head_target.clone(),
                    current_branch: repo.current_branch()?,
                    kind: spec.kind.map(repo_tracked_path_kind_json_label),
                    status,
                    conflict_analysis: None,
                })?))
            }
            _ => pragma_err!("repository command is not a persisted status read"),
        }
    }

    pub fn eval(
        self,
        json: bool,
        _runtime: &Runtime,
        file: &mut RepositorySessionContext,
    ) -> Result<Option<String>, ErrCtx> {
        let runtime = file.runtime().clone();
        macro_rules! env_or {
            ($repo:expr, $op:expr, $val:expr, $fmt:expr) => {
                if json {
                    json_repo_envelope($repo, $op, $val)?
                } else {
                    $fmt
                }
            };
        }
        macro_rules! branch_mut {
            ($op:expr, $b:expr, $old:expr, $text:expr) => {
                if json {
                    let old: Option<String> = $old;
                    json_repo_envelope(
                        &repo_for_file(file)?,
                        Some($op),
                        json_obj!("branch" => $b, ? "old_branch" => old),
                    )?
                } else {
                    $text
                }
            };
        }
        macro_rules! remote_mut {
            ($op:expr, $r:expr, $old:expr, $text:expr) => {
                if json {
                    let old: Option<String> = $old;
                    json_repo_envelope(
                        &repo_for_file(file)?,
                        Some($op),
                        json_obj!("remote" => json_remote_info($r), ? "old_name" => old),
                    )?
                } else {
                    $text
                }
            };
        }
        let out = match self {
            GraftCommand::Tags { mode } => {
                let repo = repo_for_file(file)?;
                let tags = repo.tags()?;
                if !json {
                    format_repo_tags(&tags)?
                } else if matches!(mode, JsonTagsMode::LegacyArray) {
                    to_json(&tags)?
                } else {
                    json_repo_envelope(&repo, None, json_obj!("tags" => tags))?
                }
            }
            GraftCommand::RepoCheckout { spec } => {
                let outcome = run_repo_checkout(&runtime, file, spec)?;
                if json {
                    to_json(&outcome)?
                } else {
                    format_checkout_outcome(&outcome)
                }
            }
            GraftCommand::Restore { spec } => {
                require_idle(file, "restore")?;
                let repo = repo_for_file(file)?;
                let outcome = restore_repo_path(&runtime, file, &repo, &spec)?;
                if json {
                    to_json(&outcome)?
                } else {
                    format_restore_outcome(&outcome)
                }
            }
            GraftCommand::Export { spec } => {
                require_idle(file, "export")?;
                let repo = repo_for_file(file)?;
                let exported = export_repo_path(&runtime, file, &repo, &spec)?;
                if !json {
                    format!("Exported {exported} to {}", spec.output.display())
                } else {
                    json_repo_envelope(
                        &repo,
                        Some("export"),
                        json_obj!(
                            ? "source" => spec.source,
                            "path" => exported,
                            "kind" => repo_tracked_path_kind_json_label(RepoTrackedPathKind::SqliteDatabase),
                            "output" => spec.output.display().to_string(),
                        ),
                    )?
                }
            }
            GraftCommand::Status { spec } => {
                let repo = repo_for_file(file)?;
                let status = filter_repo_status_by_kind(
                    repo_status_for_file(&runtime, file, &repo)?,
                    spec.kind,
                );
                if !json {
                    format_repo_status(&status)?
                } else {
                    to_json(&JsonRepoStatus {
                        current_head: status.head_target.clone(),
                        current_branch: repo.current_branch()?,
                        kind: spec.kind.map(repo_tracked_path_kind_json_label),
                        status,
                        conflict_analysis: current_file_status_row_merge_analysis_lossy(
                            &runtime, file, &repo, None,
                        ),
                    })?
                }
            }
            GraftCommand::RepoInit { spec } => {
                let o = run_repo_init(file, spec)?;
                if !json {
                    format_repo_init_outcome(&o)
                } else {
                    json_envelope(
                        Some("init"),
                        o.current_head,
                        o.current_branch,
                        json_obj!(
                            "graft_dir" => o.graft_dir.display().to_string(),
                            "worktree" => o.worktree.display().to_string(),
                            "path" => o.path,
                            "kind" => repo_tracked_path_kind_json_label(RepoTrackedPathKind::SqliteDatabase),
                            "preserved_contents" => o.preserved_contents,
                        ),
                    )?
                }
            }
            GraftCommand::RepoClone { spec } => {
                let o = run_repo_clone(file, spec)?;
                if !json {
                    format!(
                        "Cloned origin/{} at {} into {}",
                        o.branch,
                        &o.head[..o.head.len().min(12)],
                        o.graft_dir.display()
                    )
                } else {
                    json_envelope(
                        Some("clone"),
                        o.current_head,
                        o.current_branch,
                        json_obj!(
                            "remote" => json_remote_info(o.remote),
                            "branch" => o.branch,
                            "head" => o.head,
                            "commits" => o.commits,
                            "graft_dir" => o.graft_dir.display().to_string(),
                            * "paths" => o.paths,
                        ),
                    )?
                }
            }
            GraftCommand::Add { spec } => {
                let entries = run_repo_add(&runtime, file, &spec)?;
                if !json {
                    format_added_entries(&entries)
                } else {
                    let repo = repo_for_file(file)?;
                    let kind = spec.kind.map(repo_tracked_path_kind_json_label);
                    let status = if spec.with_status {
                        let status = filter_repo_status_by_kind(
                            repo_status_for_file(&runtime, file, &repo)?,
                            spec.kind,
                        );
                        Some(JsonRepoStatus {
                            current_head: status.head_target.clone(),
                            current_branch: repo.current_branch()?,
                            kind,
                            status,
                            conflict_analysis: current_file_status_row_merge_analysis_lossy(
                                &runtime, file, &repo, None,
                            ),
                        })
                    } else {
                        None
                    };
                    let (current_head, current_branch) = match status.as_ref() {
                        Some(s) => (s.current_head.clone(), s.current_branch.clone()),
                        None => repo_head_and_branch(&repo)?,
                    };
                    to_json(&JsonAddOutcome {
                        operation: "add",
                        current_head,
                        current_branch,
                        kind,
                        paths: json_staged_entry_paths(&repo, &entries)?,
                        status,
                    })?
                }
            }
            GraftCommand::Remove { spec } => {
                let paths = run_repo_remove(&runtime, file, &spec)?;
                if !json {
                    format_removed_paths(&paths)
                } else {
                    let repo = repo_for_file(file)?;
                    json_repo_envelope(
                        &repo,
                        Some("rm"),
                        json_obj!("cached" => spec.cached, * "paths" => paths),
                    )?
                }
            }
            GraftCommand::Commit { message } => {
                let o = run_repo_commit(&runtime, file, message)?;
                if !json {
                    format!("[{}] {}", &o.commit.id[..12], o.commit.message)
                } else {
                    format_commit_json(file, "commit", o)?
                }
            }
            GraftCommand::Branch { mode } => {
                let repo = repo_for_file(file)?;
                let branches = repo.branches()?;
                let remote_branches = if mode.includes_remote() {
                    repo.remote_tracking_branches()?
                } else {
                    Vec::new()
                };
                if !json {
                    format_branches(&branches, &remote_branches, mode)?
                } else {
                    json_repo_envelope(
                        &repo,
                        None,
                        json_obj!("branches" => branches, "remote_branches" => remote_branches),
                    )?
                }
            }
            GraftCommand::BranchCreate { name, start_point } => {
                let b = run_repo_branch_create(file, name, start_point)?;
                branch_mut!("branch_create", b, None, format_branch_created(&b))
            }
            GraftCommand::BranchDelete { name, force } => {
                let b = run_repo_branch_delete(file, name, force)?;
                branch_mut!("branch_delete", b, None, format_branch_deleted(&b, force))
            }
            GraftCommand::BranchRename { old, new, force } => {
                let (old, b) = run_repo_branch_rename(file, old, new, force)?;
                let text = format_branch_renamed(&old, &b, force);
                branch_mut!("branch_rename", b, Some(old), text)
            }
            GraftCommand::BranchUpstream { branch, remote, remote_branch } => {
                let b = run_repo_branch_upstream(file, branch, remote, remote_branch)?;
                branch_mut!("branch_upstream", b, None, format_branch_upstream(&b))
            }
            GraftCommand::BranchUnsetUpstream { branch } => {
                let b = run_repo_branch_unset_upstream(file, branch)?;
                branch_mut!(
                    "branch_unset_upstream",
                    b,
                    None,
                    format_branch_upstream_unset(&b)
                )
            }
            GraftCommand::TagCreate { name, target, message } => {
                let t = run_repo_tag_create(file, name, target, message)?;
                env_or!(
                    &repo_for_file(file)?,
                    Some("tag_create"),
                    json_obj!("tag" => t),
                    format_tag_created(&t)
                )
            }
            GraftCommand::TagDelete { name } => {
                let t = run_repo_tag_delete(file, name)?;
                env_or!(
                    &repo_for_file(file)?,
                    Some("tag_delete"),
                    json_obj!("tag" => t),
                    format_tag_deleted(&t)
                )
            }
            GraftCommand::SwitchBranch { name, force } => {
                let o = run_repo_switch_branch(&runtime, file, name.clone(), force)?;
                if !json {
                    format!("Switched to branch '{name}'")
                } else {
                    let repo = repo_for_file(file)?;
                    json_repo_envelope(
                        &repo,
                        Some("switch_branch"),
                        json_obj!(
                            ? "head" => o.target.clone(),
                            "branch" => o.branch,
                            ? "target" => o.target,
                            * "paths" => o.paths,
                        ),
                    )?
                }
            }
            GraftCommand::SwitchCreate { name, start_point, force } => {
                let o = run_repo_switch_create(&runtime, file, name, start_point, force)?;
                if !json {
                    format_branch_created(&o.branch)
                } else {
                    let repo = repo_for_file(file)?;
                    json_repo_envelope(
                        &repo,
                        Some("switch_create"),
                        json_obj!(
                            ? "head" => o.branch.target.clone(),
                            "branch" => o.branch.name,
                            ? "target" => o.branch.target,
                            * "paths" => o.paths,
                        ),
                    )?
                }
            }
            GraftCommand::Merge { rev } => {
                let o = run_repo_merge(&runtime, file, &rev)?;
                let repo = repo_for_file(file)?;
                if !json {
                    format_merge_outcome_with_row_auto_merge(
                        &runtime,
                        file,
                        &repo,
                        &o.outcome,
                        o.row_auto_merge.as_ref(),
                        None,
                    )?
                } else {
                    let (current_head, current_branch) = repo_head_and_branch(&repo)?;
                    to_json(&JsonMergeCommandOutcome {
                        operation: "merge",
                        current_head,
                        current_branch,
                        head: merge_fast_forward_head(&o.outcome),
                        branch: o.branch,
                        outcome: o.outcome,
                        paths: o.paths,
                        conflict_analysis: current_file_status_row_merge_analysis_lossy(
                            &runtime, file, &repo, None,
                        ),
                    })?
                }
            }
            GraftCommand::MergeAbort => {
                let o = run_repo_merge_abort(&runtime, file)?;
                if !json {
                    format!(
                        "Aborted merge; reset HEAD to {}",
                        &o.target[..o.target.len().min(12)]
                    )
                } else {
                    let repo = repo_for_file(file)?;
                    json_repo_envelope(
                        &repo,
                        Some("merge_abort"),
                        json_obj!(
                            "head" => o.target.clone(),
                            "branch" => o.branch,
                            "target" => o.target,
                            * "paths" => o.paths,
                        ),
                    )?
                }
            }
            GraftCommand::MergeContinue { message, validate_worktree } => {
                let o = run_repo_merge_continue(&runtime, file, message, validate_worktree)?;
                if !json {
                    format!(
                        "Merge commit [{}] {}",
                        &o.commit.id[..o.commit.id.len().min(12)],
                        o.commit.message
                    )
                } else {
                    format_commit_json(file, "merge_continue", o)?
                }
            }
            GraftCommand::Conflicts => {
                let repo = repo_for_file(file)?;
                if !json {
                    format_conflicts(&repo.status()?)?
                } else {
                    let remote = repo_default_remote_store(&repo);
                    to_json(&repo_conflict_artifacts(&runtime, file, &repo, remote)?)?
                }
            }
            GraftCommand::Resolve { spec } => {
                require_idle(file, "resolve")?;
                let repo = repo_for_file(file)?;
                let side = spec.side;
                let o = resolve_repo_conflict_for_file(&runtime, file, &repo, spec)?;
                if !json {
                    format!("Resolved {} using {}", o.path, side.label())
                } else {
                    let remote = repo_default_remote_store(&repo);
                    let remaining =
                        unresolved_conflict_artifact_count(&runtime, file, &repo, remote)?;
                    json_repo_envelope(
                        &repo,
                        Some("resolve_conflict"),
                        json_obj!(
                            "path" => o.path,
                            "path_kind" => repo_tracked_path_kind_json_label(o.path_kind),
                            "storage" => repo_path_storage_json_label(o.path_storage),
                            "resolution" => side.label(),
                            "materialized" => o.materialized,
                            "remaining_conflicts" => remaining,
                        ),
                    )?
                }
            }
            GraftCommand::ResolveTableConflict { path, table, side } => {
                require_idle(file, "resolve")?;
                let repo = repo_for_file(file)?;
                let o = resolve_repo_table_conflicts(&runtime, file, &repo, &path, &table, side)?;
                let remote = repo_default_remote_store(&repo);
                let remaining = unresolved_conflict_artifact_count(&runtime, file, &repo, remote)?;
                json_repo_envelope(
                    &repo,
                    Some("resolve_merge_table"),
                    json_obj!(
                        "path" => o.path,
                        "path_kind" => repo_tracked_path_kind_json_label(o.path_kind),
                        "storage" => repo_path_storage_json_label(o.path_storage),
                        "table" => table,
                        "resolution" => side.label(),
                        "materialized" => o.materialized,
                        "remaining_conflicts" => remaining,
                    ),
                )?
            }
            GraftCommand::UnresolveConflict { path } => {
                require_idle(file, "unresolve")?;
                let repo = repo_for_file(file)?;
                let o = unresolve_repo_conflict_for_file(&runtime, file, &repo, &path)?;
                json_repo_envelope(
                    &repo,
                    Some("unresolve_merge_path"),
                    json_obj!(
                        "path" => o.path,
                        "path_kind" => repo_tracked_path_kind_json_label(o.path_kind),
                        "storage" => repo_path_storage_json_label(o.path_storage),
                        "resolution" => "unresolved",
                        "materialized" => o.materialized,
                    ),
                )?
            }
            GraftCommand::RecordMergePathResolution { path, resolution } => {
                let repo = repo_for_file(file)?;
                let (key, _) = repo_physical_path_arg(&repo, &path)?;
                set_merge_path_resolution(&repo, &key, Some(resolution))?;
                to_json(&serde_json::json!({
                    "operation": "record_merge_path_resolution",
                    "path": key,
                    "resolution": resolution,
                }))?
            }
            GraftCommand::RemoteAdd { name, config } => {
                let r = repo_for_file(file)?.remote_add(&name, config)?;
                remote_mut!("remote_add", r, None, format_remote(&r))
            }
            GraftCommand::RemoteRemove { name } => {
                let r = repo_for_file(file)?.remote_remove(&name)?;
                remote_mut!(
                    "remote_remove",
                    r,
                    None,
                    format!("Removed remote '{}'", r.name)
                )
            }
            GraftCommand::RemoteRename { old, new } => {
                let r = repo_for_file(file)?.remote_rename(&old, &new)?;
                let text = format!(
                    "Renamed remote '{old}' to '{}': {}",
                    r.name,
                    remote_config_uri(&r.config)
                );
                remote_mut!("remote_rename", r, Some(old), text)
            }
            GraftCommand::RemoteGetUrl { name } => {
                let r = repo_for_file(file)?.remote_get_url(&name)?;
                remote_mut!("remote_get_url", r, None, remote_config_uri(&r.config))
            }
            GraftCommand::RemoteSetUrl { name, config } => {
                let r = repo_for_file(file)?.remote_set_url(&name, config)?;
                let text = format!(
                    "Updated remote '{}': {}",
                    r.name,
                    remote_config_uri(&r.config)
                );
                remote_mut!("remote_set_url", r, None, text)
            }
            GraftCommand::RemotePrune { name } => {
                let repo = repo_for_file(file)?;
                let o = repo.remote_prune(&name)?;
                env_or!(
                    &repo,
                    Some("remote_prune"),
                    o,
                    format_remote_prune_outcome(&o)?
                )
            }
            GraftCommand::LsRemote { name } => {
                let repo = repo_for_file(file)?;
                let default_branch = repo.remote_default_branch(&name)?;
                let refs = repo.remote_branch_refs(&name)?;
                if !json {
                    format_ls_remote(&name, default_branch.as_deref(), &refs)?
                } else {
                    json_repo_envelope(
                        &repo,
                        Some("ls_remote"),
                        json_obj!(
                            "remote" => name,
                            ? "default_branch" => default_branch,
                            "refs" => refs,
                        ),
                    )?
                }
            }
            GraftCommand::Remotes => {
                let repo = repo_for_file(file)?;
                let remotes = repo.remotes()?;
                if !json {
                    format_remotes(&remotes)?
                } else {
                    let remotes: Vec<_> = remotes.into_iter().map(json_remote_info).collect();
                    json_repo_envelope(&repo, None, json_obj!("remotes" => remotes))?
                }
            }
            GraftCommand::Fetch { remote, branch, refspec, all } => {
                let repo = repo_for_file(file)?;
                if json {
                    run_repo_fetch_json(&repo, remote, branch, refspec, all)?
                } else {
                    run_repo_fetch(&repo, remote, branch, refspec, all)?
                }
            }
            GraftCommand::Pull { remote, branch, refspec, all } => {
                let o = run_repo_pull(&runtime, file, remote, branch, refspec, all)?;
                let repo = repo_for_file(file)?;
                if !json {
                    let r = Arc::new(repo.remote_store(&o.outcome.remote)?);
                    format_pull_outcome_with_row_analysis(
                        &runtime,
                        file,
                        &repo,
                        &o.outcome,
                        Some(r),
                    )?
                } else {
                    let remote = repo.remote_store(&o.outcome.remote).ok().map(Arc::new);
                    to_json(&JsonPullCommandOutcome {
                        operation: "pull",
                        current_head: o.current_head,
                        current_branch: o.current_branch,
                        outcome: o.outcome,
                        paths: o.paths,
                        conflict_analysis: current_file_status_row_merge_analysis_lossy(
                            &runtime, file, &repo, remote,
                        ),
                    })?
                }
            }
            GraftCommand::Push { remote, branch, refspec, all, force } => {
                let repo = repo_for_file(file)?;
                let o = run_repo_push(&runtime, &repo, remote, branch, refspec, all, force)?;
                if json {
                    json_repo_envelope(
                        &repo,
                        Some("push"),
                        json_obj!(
                            "remote" => o.remote(),
                            "branches" => o.branches(),
                            "commits" => o.commits(),
                            "forced" => o.forced(),
                        ),
                    )?
                } else {
                    format_push_command_outcome(&o)?
                }
            }
            GraftCommand::RepoAudit { spec } => {
                let repo = repo_for_file(file)?;
                if spec.repair {
                    let remote = repo_default_remote(&repo, spec.remote)?;
                    let o = repo.repair_artifacts_from_remote(&remote)?;
                    env_or!(
                        &repo,
                        Some("audit_repair"),
                        o,
                        format_repo_artifact_repair(&o)?
                    )
                } else {
                    let audit = repo.audit_artifacts()?;
                    env_or!(&repo, None, audit, format_repo_artifact_audit(&audit)?)
                }
            }
            GraftCommand::LargeFileFetch { spec, operation } => {
                let repo = repo_for_file(file)?;
                let remote = repo_default_remote(&repo, spec.remote.clone())?;
                let o = repo.fetch_large_file_payloads(&remote, spec.rev.as_deref())?;
                env_or!(
                    &repo,
                    Some(operation),
                    o,
                    format_large_file_fetch_outcome(&o)?
                )
            }
            GraftCommand::LargeFileStatus { spec, operation } => {
                let repo = repo_for_file(file)?;
                let o = repo.large_file_payloads_status(spec.rev.as_deref())?;
                env_or!(
                    &repo,
                    Some(operation),
                    o,
                    format_large_file_status_outcome(&o)?
                )
            }
            GraftCommand::LargeFilePrune { spec, operation } => {
                let repo = repo_for_file(file)?;
                let o = repo.prune_large_file_payloads(spec.dry_run)?;
                env_or!(
                    &repo,
                    Some(operation),
                    o,
                    format_large_file_prune_outcome(&o)?
                )
            }
            GraftCommand::StorageGc { spec } => {
                run_repo_storage_gc(file, spec.dry_run)?.finish(json)?
            }
            GraftCommand::LsFiles { spec } => {
                let repo = repo_for_file(file)?;
                let kind = spec.kind.map(repo_tracked_path_kind_json_label);
                macro_rules! ls_out {
                    ($paths:expr, $fmt:ident) => {
                        if json {
                            json_repo_envelope(
                                &repo,
                                None,
                                json_obj!(
                                    "stage" => spec.stage,
                                    ! "details" => spec.details,
                                    ! "others" => spec.others,
                                    ? "kind" => kind,
                                    "paths" => $paths,
                                ),
                            )?
                        } else {
                            $fmt(&$paths)?
                        }
                    };
                }
                if spec.others {
                    ls_out!(
                        filter_tracked_paths_by_kind(repo.untracked_paths()?, spec.kind),
                        format_repo_untracked_paths
                    )
                } else if spec.stage {
                    ls_out!(
                        filter_tracked_path_entries_by_kind(
                            repo.tracked_path_entries()?,
                            spec.kind
                        ),
                        format_repo_tracked_path_entries
                    )
                } else if spec.details {
                    ls_out!(
                        filter_tracked_path_details_by_kind(
                            repo.tracked_path_details()?,
                            spec.kind
                        ),
                        format_repo_tracked_path_details
                    )
                } else {
                    ls_out!(
                        filter_tracked_paths_by_kind(repo.tracked_paths()?, spec.kind),
                        format_repo_tracked_paths
                    )
                }
            }
            GraftCommand::ConfigGet { key } => {
                let repo = repo_for_file(file)?;
                let entry = repo.config_get(&key)?;
                env_or!(&repo, None, entry, format_repo_config_entry(&entry)?)
            }
            GraftCommand::ConfigList { mode } => {
                let repo = repo_for_file(file)?;
                let entries = repo.config_list()?;
                if !json {
                    format_repo_config_entries(&entries)?
                } else if matches!(mode, JsonConfigListMode::LegacyArray) {
                    to_json(&entries)?
                } else {
                    json_repo_envelope(&repo, None, json_obj!("entries" => entries))?
                }
            }
            GraftCommand::ConfigSet { key, value } => {
                let repo = repo_for_file(file)?;
                let entry = repo.config_set(&key, &value)?;
                env_or!(
                    &repo,
                    Some("config_set"),
                    json_obj!("entry" => entry),
                    format_repo_config_entry(&entry)?
                )
            }
            GraftCommand::ConfigUnset { key } => {
                let repo = repo_for_file(file)?;
                let entry = repo.config_unset(&key)?;
                env_or!(
                    &repo,
                    Some("config_unset"),
                    json_obj!("entry" => entry),
                    format_repo_config_entry(&entry)?
                )
            }
            GraftCommand::Log { spec } => {
                let repo = repo_for_file(file)?;
                return if json {
                    eval_json_repo_log(&repo, spec)
                } else {
                    Ok(Some(format_repo_log(&repo)?))
                };
            }
            GraftCommand::Reset { rev, mode } => {
                let o = run_repo_reset(&runtime, file, &rev, mode)?;
                if !json {
                    format!(
                        "Reset HEAD to {} ({})",
                        &o.outcome.target[..o.outcome.target.len().min(12)],
                        reset_mode_label(mode)
                    )
                } else {
                    let repo = repo_for_file(file)?;
                    let (current_head, current_branch) = repo_head_and_branch(&repo)?;
                    to_json(&JsonResetCommandOutcome {
                        operation: "reset",
                        current_head,
                        current_branch,
                        head: o.outcome.target.clone(),
                        branch: o.branch,
                        outcome: o.outcome,
                        paths: o.paths,
                    })?
                }
            }
            GraftCommand::RepoDiff { spec } => eval_repo_diff(&runtime, file, spec, json)?,
            GraftCommand::Show { target } => {
                require_idle(file, "show")?;
                let repo = repo_for_file(file)?;
                let commit = repo.show_revision(&target)?;
                if json {
                    json_repo_envelope(&repo, None, commit)?
                } else {
                    format_repo_show(&commit)?
                }
            }
        };
        Ok(Some(out))
    }
}

fn format_commit_json(
    file: &mut RepositorySessionContext,
    operation: &'static str,
    o: RepoCommitOutcome,
) -> Result<String, ErrCtx> {
    let head = o.commit.id.clone();
    let paths = json_commit_path_changes(&o.commit);
    let repo = repo_for_file(file)?;
    json_repo_envelope(
        &repo,
        Some(operation),
        json_obj!(
            "head" => head,
            "branch" => o.branch,
            "commit" => json_commit_summary(o.commit),
            * "paths" => paths,
            * "materialized" => o.materialized,
        ),
    )
}

fn eval_repo_diff(
    runtime: &Runtime,
    file: &mut RepositorySessionContext,
    spec: RepoDiffSpec,
    json: bool,
) -> Result<String, ErrCtx> {
    require_idle(file, "diff")?;
    let mode = spec.mode;
    let table = spec.table.clone();
    let repo = repo_for_file(file)?;
    if !json {
        if spec.content.is_some() {
            return pragma_err!("diff --content is only available through graft_json_diff");
        }
        let diff = repo_diff_for_spec(runtime, file, &repo, spec)?;
        return match mode {
            DiffMode::Default => format_repo_diff(&diff),
            DiffMode::Rows => format_repo_row_diff(runtime, &repo, &diff, table.as_deref()),
            DiffMode::SqliteSummary => pragma_err!("diff --sqlite-summary requires JSON output"),
        };
    }
    let kind = spec.kind.map(repo_tracked_path_kind_json_label);
    let row_page = spec.row_page.clone();
    let content_request = match (&spec.content, &spec.target) {
        (
            Some(content),
            RepoDiffTarget::RevisionToWorktree { path: Some(path), .. }
            | RepoDiffTarget::Revisions { path: Some(path), .. }
            | RepoDiffTarget::Root { path: Some(path), .. },
        ) => Some((repo_path_arg(&repo, path)?, content.max_bytes)),
        (Some(_), _) => {
            return pragma_err!(
                "diff --content requires a source revision, optional target revision, and path"
            );
        }
        (None, _) => None,
    };
    let mut diff = repo_diff_for_spec(runtime, file, &repo, spec)?;
    let (current_head, current_branch) = repo_head_and_branch(&repo)?;
    macro_rules! diff_json {
        ($diff:expr, $content:expr) => {
            to_json(&JsonRepoDiffOutcome {
                current_head,
                current_branch,
                kind,
                diff: $diff,
                content: $content,
            })
        };
    }
    match mode {
        DiffMode::Default => {
            let content = content_request
                .map(|(path, max_bytes)| {
                    repo_text_content_for_path(&repo, &mut diff, &path, max_bytes)
                })
                .transpose()?;
            diff_json!(diff, content)
        }
        DiffMode::Rows => {
            if let Some(page) = row_page {
                let table = table.as_ref().expect("paged rows require one table");
                let offset = bounded_row_offset(page.after.as_deref(), table)?;
                let mode = crate::row_level_diff::BoundedRowDiffMode::Rows {
                    table: table.clone(),
                    limit: page.limit,
                    offset,
                };
                diff_json!(json_repo_bounded_diff(runtime, &repo, &diff, &mode)?, None)
            } else {
                diff_json!(
                    json_repo_row_diff(runtime, &repo, &diff, table.as_deref())?,
                    None
                )
            }
        }
        DiffMode::SqliteSummary => {
            let mode = crate::row_level_diff::BoundedRowDiffMode::Summary;
            diff_json!(json_repo_bounded_diff(runtime, &repo, &diff, &mode)?, None)
        }
    }
}

fn eval_json_repo_log(repo: &Repository, spec: JsonLogSpec) -> Result<Option<String>, ErrCtx> {
    let (commits, has_more) = match spec.limit {
        Some(limit) => repo.log_page(limit, spec.after.as_deref())?,
        None => (repo.log()?, false),
    };
    let JsonLogMode::WithStatus = spec.mode;
    let next_cursor = has_more
        .then(|| commits.last().map(|c| c.id.clone()))
        .flatten();
    Ok(Some(json_repo_envelope(
        repo,
        None,
        json_obj!("commits" => commits, ? "next_cursor" => next_cursor, "has_more" => has_more),
    )?))
}

#[derive(Serialize)]
struct RepositoryGcReport {
    #[serde(flatten)]
    storage: graft::local::fjall_storage::StorageGcOutcome,
    repository_bytes_before: u64,
    repository_bytes_after: u64,
    reclaimed_bytes: u64,
}

// Measure regular files only. A symlink inside .graft must never lead the scan
// into the worktree or a cycle. Compaction may retire files during the walk.
fn repository_disk_usage(root: &Path) -> std::io::Result<u64> {
    let mut pending = vec![root.to_owned()];
    let mut total = 0u64;
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir != root => continue,
            result => result?,
        };
        for entry in entries {
            let entry = entry?;
            let meta = match entry.metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                result => result?,
            };
            if meta.is_dir() {
                pending.push(entry.path());
            } else if meta.is_file() {
                #[cfg(unix)]
                let bytes = {
                    use std::os::unix::fs::MetadataExt;
                    meta.blocks().saturating_mul(512)
                };
                #[cfg(not(unix))]
                let bytes = meta.len();
                total = total.saturating_add(bytes);
            }
        }
    }
    Ok(total)
}

pub(crate) struct PendingGcReport {
    repo: Repository,
    storage: graft::local::fjall_storage::StorageGcOutcome,
    repository_bytes_before: u64,
}

pub(crate) fn run_repo_storage_gc(
    file: &mut RepositorySessionContext,
    dry_run: bool,
) -> Result<PendingGcReport, ErrCtx> {
    require_idle(file, "run gc")?;
    let repo = repo_for_file(file)?;
    let states = repo.referenced_storage_states()?;
    let root_volumes: BTreeSet<_> = states.iter().map(|s| s.volume.clone()).collect();
    let root_snapshots: Vec<_> = states.iter().map(|s| s.snapshot.to_snapshot()).collect();
    let repository_bytes_before = repository_disk_usage(repo.graft_dir())?;
    let storage = file
        .runtime()
        .storage_gc(&root_volumes, &root_snapshots, dry_run)?;
    Ok(PendingGcReport { repo, storage, repository_bytes_before })
}

impl PendingGcReport {
    pub(crate) fn finish(self, json: bool) -> Result<String, ErrCtx> {
        let Self { repo, storage, repository_bytes_before } = self;
        let repository_bytes_after = if storage.dry_run {
            repository_bytes_before
        } else {
            repository_disk_usage(repo.graft_dir())?
        };
        let report = RepositoryGcReport {
            storage,
            repository_bytes_before,
            repository_bytes_after,
            reclaimed_bytes: repository_bytes_before.saturating_sub(repository_bytes_after),
        };
        if json {
            json_repo_envelope(&repo, Some("gc"), report)
        } else {
            format_storage_gc_outcome(&report)
        }
    }
}

#[cfg(test)]
mod tests;
