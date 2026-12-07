use super::*;

pub(super) fn to_json<T: Serialize>(value: &T) -> Result<String, ErrCtx> {
    serde_json::to_string(value).map_err(|err| ErrCtx::InvalidCommand(err.to_string().into()))
}

#[derive(Debug, Clone)]
pub(super) enum FetchCommandOutcome {
    One(FetchOutcome),
    Many(FetchAllOutcome),
}

impl FetchCommandOutcome {
    pub(super) fn remote(&self) -> String {
        match self {
            Self::One(o) => o.remote.clone(),
            Self::Many(o) => o.remote.clone(),
        }
    }
    pub(super) fn branches(&self) -> Vec<FetchOutcome> {
        match self {
            Self::One(o) => vec![o.clone()],
            Self::Many(o) => o.branches.clone(),
        }
    }
    pub(super) fn commits(&self) -> usize {
        self.branches().iter().map(|b| b.commits).sum()
    }
}

#[derive(Debug, Clone)]
pub(super) enum PushCommandOutcome {
    One(PushOutcome),
    Many(PushAllOutcome),
}

impl PushCommandOutcome {
    pub(super) fn remote(&self) -> String {
        match self {
            Self::One(o) => o.remote.clone(),
            Self::Many(o) => o.remote.clone(),
        }
    }
    pub(super) fn branches(&self) -> Vec<PushOutcome> {
        match self {
            Self::One(o) => vec![o.clone()],
            Self::Many(o) => o.branches.clone(),
        }
    }
    pub(super) fn commits(&self) -> usize {
        self.branches().iter().map(|b| b.commits).sum()
    }
    pub(super) fn forced(&self) -> bool {
        self.branches().iter().any(|b| b.forced)
    }
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonPullCommandOutcome {
    pub(super) operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_head: Option<String>,
    pub(super) current_branch: Option<String>,
    #[serde(flatten)]
    pub(super) outcome: PullOutcome,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) paths: Vec<JsonPathAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) conflict_analysis: Option<JsonRowMergeAnalysis>,
}

#[derive(Debug, Clone)]
pub(super) struct RepoPullCommandOutcome {
    pub(super) outcome: PullOutcome,
    pub(super) current_head: Option<String>,
    pub(super) current_branch: Option<String>,
    pub(super) paths: Vec<JsonPathAction>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonMergeCommandOutcome {
    pub(super) operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) head: Option<String>,
    pub(super) branch: Option<String>,
    #[serde(flatten)]
    pub(super) outcome: MergeOutcome,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) paths: Vec<JsonPathAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) conflict_analysis: Option<JsonRowMergeAnalysis>,
}

#[derive(Debug)]
pub(super) struct RepoMergeCommandOutcome {
    pub(super) outcome: MergeOutcome,
    pub(super) branch: Option<String>,
    pub(super) paths: Vec<JsonPathAction>,
    pub(super) row_auto_merge: Option<RowAutoMergeResult>,
}

#[derive(Debug)]
pub(super) struct RepoMergeAbortCommandOutcome {
    pub(super) target: String,
    pub(super) branch: Option<String>,
    pub(super) paths: Vec<JsonPathAction>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonCommitSummary {
    pub(super) id: String,
    pub(super) message: String,
    pub(super) parents: Vec<String>,
}

#[derive(Debug, Clone)]
pub(super) struct RepoCommitOutcome {
    pub(super) commit: CommitObject,
    pub(super) branch: Option<String>,
    pub(super) materialized: Vec<JsonPathAction>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonRepoStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) kind: Option<&'static str>,
    #[serde(flatten)]
    pub(super) status: RepoStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) conflict_analysis: Option<JsonRowMergeAnalysis>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StatusSpec {
    pub(crate) kind: Option<RepoTrackedPathKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LsFilesSpec {
    pub(crate) stage: bool,
    pub(crate) details: bool,
    pub(crate) others: bool,
    pub(crate) kind: Option<RepoTrackedPathKind>,
}

#[derive(Debug, Clone)]
pub(super) struct RepoInitOutcome {
    pub(super) graft_dir: PathBuf,
    pub(super) worktree: PathBuf,
    pub(super) path: String,
    pub(super) preserved_contents: bool,
    pub(super) current_head: Option<String>,
    pub(super) current_branch: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonAddOutcome {
    pub(super) operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) kind: Option<&'static str>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) paths: Vec<crate::json::JsonRepoPathDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) status: Option<JsonRepoStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonRemoteInfo {
    pub(super) name: String,
    pub(super) config: RemoteConfig,
    pub(super) url: String,
}

#[derive(Debug)]
pub(super) struct RepoCloneOutcome {
    pub(super) remote: RemoteInfo,
    pub(super) current_head: Option<String>,
    pub(super) current_branch: Option<String>,
    pub(super) branch: String,
    pub(super) head: String,
    pub(super) commits: usize,
    pub(super) graft_dir: PathBuf,
    pub(super) paths: Vec<JsonPathAction>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonEnvelope<T> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) operation: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_branch: Option<String>,
    #[serde(flatten)]
    pub(super) payload: T,
}

pub(super) fn json_envelope<T: Serialize>(
    operation: Option<&'static str>,
    current_head: Option<String>,
    current_branch: Option<String>,
    payload: T,
) -> Result<String, ErrCtx> {
    to_json(&JsonEnvelope {
        operation,
        current_head,
        current_branch,
        payload,
    })
}

pub(super) fn json_repo_envelope<T: Serialize>(
    repo: &Repository,
    operation: Option<&'static str>,
    payload: T,
) -> Result<String, ErrCtx> {
    let (h, b) = repo_head_and_branch(repo)?;
    json_envelope(operation, h, b, payload)
}

pub(super) fn json_map_insert<T: Serialize>(
    map: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    val: T,
) -> Result<(), ErrCtx> {
    map.insert(
        key.to_string(),
        serde_json::to_value(val).map_err(|e| ErrCtx::InvalidCommand(e.to_string().into()))?,
    );
    Ok(())
}

pub(super) fn json_map_insert_opt<T: Serialize>(
    map: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    val: Option<T>,
) -> Result<(), ErrCtx> {
    if let Some(v) = val {
        json_map_insert(map, key, v)?;
    }
    Ok(())
}

pub(super) fn json_map_insert_vec<T: Serialize>(
    map: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    val: Vec<T>,
) -> Result<(), ErrCtx> {
    if !val.is_empty() {
        json_map_insert(map, key, val)?;
    }
    Ok(())
}

#[derive(Debug)]
pub(super) struct RepoSwitchOutcome {
    pub(super) branch: String,
    pub(super) target: Option<String>,
    pub(super) paths: Vec<JsonPathAction>,
}

#[derive(Debug)]
pub(super) struct RepoSwitchCreateOutcome {
    pub(super) branch: BranchInfo,
    pub(super) paths: Vec<JsonPathAction>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonCheckoutOutcome {
    pub(super) operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_branch: Option<String>,
    pub(super) head: Option<String>,
    pub(super) branch: Option<String>,
    pub(super) target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) path_details: Vec<JsonPathDetail>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonPathDetail {
    pub(super) path: String,
    pub(super) kind: &'static str,
    pub(super) storage: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonRestoreOutcome {
    pub(super) operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) source: Option<String>,
    pub(super) staged: bool,
    pub(super) all: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) path_details: Vec<JsonPathDetail>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonResetCommandOutcome {
    pub(super) operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_branch: Option<String>,
    pub(super) head: String,
    pub(super) branch: Option<String>,
    #[serde(flatten)]
    pub(super) outcome: ResetOutcome,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) paths: Vec<JsonPathAction>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonPathAction {
    pub(super) path: String,
    pub(super) kind: &'static str,
    pub(super) storage: &'static str,
    pub(super) action: &'static str,
}

#[derive(Debug, Clone)]
pub(super) struct RepoResetCommandOutcome {
    pub(super) outcome: ResetOutcome,
    pub(super) branch: Option<String>,
    pub(super) paths: Vec<JsonPathAction>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonRowMergeAnalysis {
    pub(super) path: String,
    pub(super) available: bool,
    pub(super) can_auto_merge: bool,
    pub(super) ours_changes: usize,
    pub(super) theirs_changes: usize,
    pub(super) apply_changes: usize,
    pub(super) opaque_changes: usize,
    pub(super) resolved_opaque_changes: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) resolved_opaque_change_details: Vec<JsonResolvedOpaqueChange>,
    pub(super) apply_policy: JsonRowMergeApplyPolicy,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) limitations: Vec<crate::json::JsonDiffLimitation>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) blocked_reasons: Vec<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) row_conflicts: Vec<JsonRowMergeConflict>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) schema_conflicts: Vec<JsonSchemaMergeConflict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonResolvedOpaqueChange {
    pub(super) name: String,
    pub(super) reason: &'static str,
    pub(super) resolver: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonRowMergeApplyPolicy {
    pub(super) foreign_keys: &'static str,
    pub(super) triggers: &'static str,
    pub(super) validation: Vec<&'static str>,
    pub(super) same_row_merge: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) default_semantic_keys: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) semantic_keys: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) semantic_key_collations:
        BTreeMap<String, BTreeMap<String, graft::repo::SemanticKeyCollation>>,
    pub(super) internal_resolvers: Vec<JsonRowMergeInternalResolver>,
    pub(super) schema_resolvers: Vec<JsonRowMergeSchemaResolver>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) generated_columns: Vec<JsonRowMergeGeneratedColumns>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) column_resolvers:
        BTreeMap<String, BTreeMap<String, graft::repo::ManagedColumnResolver>>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonRowMergeInternalResolver {
    pub(super) table: String,
    pub(super) resolver: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonRowMergeSchemaResolver {
    pub(super) operation: String,
    pub(super) resolver: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonRowMergeGeneratedColumns {
    pub(super) table: String,
    pub(super) columns: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonRowMergeConflict {
    pub(super) reason: &'static str,
    pub(super) table: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) columns: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) rowid: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) key: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ours_rowid: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) theirs_rowid: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ours_key: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) theirs_key: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) semantic_key: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) semantic_key_collations: Option<Vec<&'static str>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) cells: Vec<JsonCellConflict>,
    pub(super) ours: &'static str,
    pub(super) theirs: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) base_row: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ours_row: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) theirs_row: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonSchemaMergeConflict {
    pub(super) reason: &'static str,
    pub(super) name: String,
    pub(super) entry_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ours: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) theirs: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) column_changes: Vec<JsonSchemaColumnChange>,
    pub(super) message: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonSchemaColumnChange {
    pub(super) side: &'static str,
    pub(super) operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) to: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonConflictList {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) merge_head: Option<String>,
    pub(super) paths: Vec<JsonConflictPath>,
    pub(super) conflicts: Vec<JsonConflictArtifact>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonConflictPath {
    pub(super) path: String,
    pub(super) kind: &'static str,
    pub(super) storage: &'static str,
    pub(super) status: &'static str,
    pub(super) total: usize,
    pub(super) unresolved: usize,
    pub(super) resolved: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(super) struct JsonConflictArtifact {
    pub(super) id: String,
    pub(super) path: String,
    pub(super) path_kind: &'static str,
    pub(super) storage: &'static str,
    pub(super) kind: &'static str,
    pub(super) reason: &'static str,
    pub(super) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) resolution: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) auto_resolvable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) recommended_result: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) recommended_action: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) table: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) columns: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) rowid: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ours_rowid: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) theirs_rowid: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) key: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ours_key: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) theirs_key: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) semantic_key: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) semantic_key_collations: Option<Vec<&'static str>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) cells: Vec<JsonCellConflict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) entry_type: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) column_changes: Vec<JsonSchemaColumnChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) change: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ours_op: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) theirs_op: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) base_row: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ours_row: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) theirs_row: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonCellConflict {
    pub(super) column: String,
    pub(super) base: serde_json::Value,
    pub(super) ours: serde_json::Value,
    pub(super) theirs: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) resolution: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub(super) struct RepoResolveConflictOutcome {
    pub(super) path: String,
    pub(super) path_kind: RepoTrackedPathKind,
    pub(super) path_storage: RepoPathStorage,
    pub(super) materialized: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct JsonRepoDiffOutcome<T> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) current_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) kind: Option<&'static str>,
    #[serde(flatten)]
    pub(super) diff: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) content: Option<RepoTextContentDiff>,
}
