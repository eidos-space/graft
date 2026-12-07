use super::*;

/// Diff granularity mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffMode {
    /// Default: page-level + table-level
    Default,
    /// Row-level: detailed comparison of each row
    Rows,
    /// `SQLite` table summaries without row payloads.
    SqliteSummary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoRowPageSpec {
    pub(crate) limit: usize,
    pub(crate) after: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonLogMode {
    WithStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonLogSpec {
    pub mode: JsonLogMode,
    pub limit: Option<usize>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonConfigListMode {
    LegacyArray,
    WithStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonTagsMode {
    LegacyArray,
    WithStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoDiffSpec {
    pub(crate) mode: DiffMode,
    pub(crate) kind: Option<RepoTrackedPathKind>,
    pub(crate) target: RepoDiffTarget,
    pub(crate) content: Option<RepoTextContentSpec>,
    pub(crate) table: Option<String>,
    pub(crate) row_page: Option<RepoRowPageSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RepoTextContentSpec {
    pub(crate) max_bytes: ByteUnit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RepoDiffTarget {
    Worktree {
        path: Option<String>,
    },
    Staged {
        path: Option<String>,
    },
    RevisionToWorktree {
        rev: String,
        path: Option<String>,
    },
    Revisions {
        from: String,
        to: String,
        path: Option<String>,
    },
    Root {
        to: String,
        path: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoAddSpec {
    pub(crate) path: Option<PathBuf>,
    pub(crate) force: bool,
    pub(crate) all: bool,
    pub(crate) kind: Option<RepoTrackedPathKind>,
    pub(crate) with_status: bool,
    pub(crate) expected_head: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoInitSpec {
    pub(crate) worktree: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoRemoveSpec {
    pub(crate) path: Option<PathBuf>,
    pub(crate) cached: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoAuditSpec {
    pub(crate) repair: bool,
    pub(crate) remote: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LargeFilePruneSpec {
    pub(crate) dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StorageGcSpec {
    pub(crate) dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LargeFileFetchSpec {
    pub(crate) remote: Option<String>,
    pub(crate) rev: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LargeFileStatusSpec {
    pub(crate) rev: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RepoCheckoutSpec {
    Detach { rev: String, force: bool },
    Path { rev: String, path: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoRestoreSpec {
    pub(crate) source: Option<String>,
    pub(crate) expected_head: Option<String>,
    pub(crate) require_clean: bool,
    pub(crate) staged: bool,
    pub(crate) all: bool,
    pub(crate) kind: Option<RepoTrackedPathKind>,
    pub(crate) path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoExportSpec {
    pub(crate) source: Option<String>,
    pub(crate) path: Option<PathBuf>,
    pub(crate) output: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoCloneSpec {
    pub(crate) remote_name: String,
    pub(crate) config: RemoteConfig,
    pub(crate) branch: Option<String>,
    pub(crate) worktree: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolveSide {
    Ours,
    Theirs,
    Manual,
}

impl ResolveSide {
    pub(super) fn index_stage(self) -> Option<graft::repo::index::IndexStage> {
        match self {
            Self::Ours => Some(graft::repo::index::IndexStage::Ours),
            Self::Theirs => Some(graft::repo::index::IndexStage::Theirs),
            Self::Manual => None,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Ours => "ours",
            Self::Theirs => "theirs",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoResolveSpec {
    pub(crate) side: ResolveSide,
    pub(crate) path: Option<PathBuf>,
    pub(crate) row: Option<RepoResolveRowSpec>,
}

pub(super) enum RepoConflictSideState {
    SqliteDatabase(CommitFileState),
    Artifact(CommitArtifactState),
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoResolveRowSpec {
    pub(crate) table: String,
    pub(crate) identity: crate::row_level_diff::RowIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoResolveCellSpec {
    pub(crate) table: String,
    pub(crate) identity: crate::row_level_diff::RowIdentity,
    pub(crate) column: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct MergeResolutionPathState {
    pub(super) original_entries: Vec<graft::repo::index::IndexEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) normalized_entries: Option<Vec<graft::repo::index::IndexEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) resolution: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct RowConflictResolutionState {
    #[serde(default)]
    pub(super) schema_version: u32,
    #[serde(default)]
    pub(super) undo_generation: u64,
    #[serde(default)]
    pub(super) orig_head: Option<String>,
    pub(super) merge_head: Option<String>,
    #[serde(default)]
    pub(super) merge_policy: graft::repo::MergeConfig,
    #[serde(default)]
    pub(super) policy_token: String,
    #[serde(default)]
    pub(super) policy_version: u32,
    #[serde(default)]
    pub(super) paths: BTreeMap<String, MergeResolutionPathState>,
    #[serde(default)]
    pub(super) rows: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) cells: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) analysis_errors: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BranchListMode {
    Local,
    Remote,
    All,
}

impl BranchListMode {
    pub(super) fn includes_remote(self) -> bool {
        matches!(self, Self::Remote | Self::All)
    }
}
