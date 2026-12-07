use super::*;
use graft::repo::{RepoConflictChange, RepoStagedChange, RepoStatusCounts, RepoWorktreeChange};

#[test]
fn primary_key_json_uses_the_resolve_shape_for_blobs() {
    assert_eq!(
        crate::json::JsonRowChange::primary_key_value_to_json(
            &crate::row_level_diff::PrimaryKeyValue::Blob(vec![0, 255]),
        ),
        serde_json::json!({"$blob": "00ff"})
    );
    assert_eq!(
        crate::json::JsonRowChange::primary_key_value_to_json(
            &crate::row_level_diff::PrimaryKeyValue::Text("00ff".to_string()),
        ),
        serde_json::json!("00ff")
    );
}

#[test]
fn status_kind_filter_recomputes_paths_and_counts() {
    let status = RepoStatus {
        worktree: PathBuf::from("/repo"),
        graft_dir: PathBuf::from("/repo/.graft"),
        repository_format_version: 1,
        head: Head::branch("main"),
        head_target: Some("head".to_string()),
        merge_head: None,
        orig_head: None,
        dirty: true,
        has_unstaged_changes: true,
        has_staged_changes: true,
        has_conflicts: true,
        work_in_progress: true,
        counts: RepoStatusCounts { unstaged: 2, staged: 1, conflicted: 1 },
        paths: Vec::new(),
        unstaged: vec!["app.db".to_string(), "assets/readme.md".to_string()],
        unstaged_changes: vec![
            RepoWorktreeChange {
                path: "app.db".to_string(),
                change: RepoWorktreeChangeKind::Modified,
                kind: RepoTrackedPathKind::SqliteDatabase,
                storage: RepoPathStorage::SqliteSnapshot,
            },
            RepoWorktreeChange {
                path: "assets/readme.md".to_string(),
                change: RepoWorktreeChangeKind::Modified,
                kind: RepoTrackedPathKind::TextFile,
                storage: RepoPathStorage::Inline,
            },
        ],
        staged: vec!["app.db".to_string()],
        staged_changes: vec![RepoStagedChange {
            path: "app.db".to_string(),
            previous_path: None,
            change: RepoFileChange::Modified,
            kind: RepoTrackedPathKind::SqliteDatabase,
            storage: RepoPathStorage::SqliteSnapshot,
        }],
        conflicted: vec!["assets/model.bin".to_string()],
        conflicted_changes: vec![RepoConflictChange {
            path: "assets/model.bin".to_string(),
            kind: RepoTrackedPathKind::BinaryFile,
            storage: RepoPathStorage::External,
        }],
        path_diagnostics: Vec::new(),
        branches: Vec::new(),
        remotes: Vec::new(),
        upstream: None,
        upstream_status: None,
        ahead: 0,
        behind: 0,
    };

    let sqlite_status =
        filter_repo_status_by_kind(status.clone(), Some(RepoTrackedPathKind::SqliteDatabase));
    assert_eq!(sqlite_status.unstaged, vec!["app.db"]);
    assert_eq!(sqlite_status.staged, vec!["app.db"]);
    assert!(sqlite_status.conflicted.is_empty());
    assert_eq!(sqlite_status.counts.unstaged, 1);
    assert_eq!(sqlite_status.counts.staged, 1);
    assert_eq!(sqlite_status.counts.conflicted, 0);
    assert!(sqlite_status.has_unstaged_changes);
    assert!(sqlite_status.has_staged_changes);
    assert!(!sqlite_status.has_conflicts);
    assert_eq!(sqlite_status.paths.len(), 1);
    assert_eq!(
        sqlite_status.paths[0].kind,
        RepoTrackedPathKind::SqliteDatabase
    );

    let binary_status = filter_repo_status_by_kind(status, Some(RepoTrackedPathKind::BinaryFile));
    assert!(binary_status.unstaged.is_empty());
    assert!(binary_status.staged.is_empty());
    assert_eq!(binary_status.conflicted, vec!["assets/model.bin"]);
    assert_eq!(binary_status.counts.conflicted, 1);
    assert!(binary_status.has_conflicts);
    assert_eq!(binary_status.paths.len(), 1);
    assert_eq!(binary_status.paths[0].kind, RepoTrackedPathKind::BinaryFile);
    assert_eq!(binary_status.paths[0].storage, RepoPathStorage::External);
}

#[test]
fn ls_files_kind_filter_selects_matching_path_kinds() {
    let paths = vec![
        RepoTrackedPath {
            path: "app.db".to_string(),
            kind: RepoTrackedPathKind::SqliteDatabase,
            storage: RepoPathStorage::SqliteSnapshot,
            size: None,
            page_count: None,
        },
        RepoTrackedPath {
            path: "assets/readme.md".to_string(),
            kind: RepoTrackedPathKind::TextFile,
            storage: RepoPathStorage::Inline,
            size: Some(12),
            page_count: None,
        },
        RepoTrackedPath {
            path: "assets/model.bin".to_string(),
            kind: RepoTrackedPathKind::BinaryFile,
            storage: RepoPathStorage::External,
            size: Some(4096),
            page_count: None,
        },
    ];
    let sqlite_paths =
        filter_tracked_paths_by_kind(paths, Some(RepoTrackedPathKind::SqliteDatabase));
    assert_eq!(sqlite_paths.len(), 1);
    assert_eq!(sqlite_paths[0].path, "app.db");

    let entries = vec![
        RepoTrackedPathEntry {
            path: "app.db".to_string(),
            stage: graft::repo::index::IndexStage::Normal,
            kind: RepoTrackedPathKind::SqliteDatabase,
            storage: RepoPathStorage::SqliteSnapshot,
            mode: None,
            oid: None,
            size: None,
            page_count: None,
        },
        RepoTrackedPathEntry {
            path: "assets/model.bin".to_string(),
            stage: graft::repo::index::IndexStage::Normal,
            kind: RepoTrackedPathKind::BinaryFile,
            storage: RepoPathStorage::External,
            mode: None,
            oid: None,
            size: Some(4096),
            page_count: None,
        },
    ];
    let binary_entries =
        filter_tracked_path_entries_by_kind(entries, Some(RepoTrackedPathKind::BinaryFile));
    assert_eq!(binary_entries.len(), 1);
    assert_eq!(binary_entries[0].path, "assets/model.bin");
}

#[test]
fn batch_restore_plan_rejects_file_descendant_conflicts() {
    let restored = BTreeSet::from(["notes".to_string()]);
    assert!(validate_restore_plan_path_conflicts(&restored).is_ok());

    let restored = BTreeSet::from(["notes".to_string(), "notes/today.md".to_string()]);
    let error = validate_restore_plan_path_conflicts(&restored).unwrap_err();
    assert!(error.to_string().contains("together with descendant"));
}
