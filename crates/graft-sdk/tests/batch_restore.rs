use graft_sdk::{RepositorySession, RestorePathsOptions};
use std::fs;

#[test]
fn restore_directory_from_revision_over_current_file() {
    let root = tempfile::tempdir().unwrap();
    let docs = root.path().join("docs");
    let session = RepositorySession::new(root.path());
    session.open().unwrap();
    session.init().unwrap();
    fs::create_dir(&docs).unwrap();
    fs::write(docs.join("note"), "original").unwrap();
    session.add_all().unwrap();
    let revision = session.commit("directory").unwrap()["commit"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    fs::remove_dir_all(&docs).unwrap();
    session.add_all().unwrap();
    session.commit("remove directory").unwrap();
    fs::write(&docs, "replacement").unwrap();
    session.add_all().unwrap();
    session.commit("file").unwrap();
    session
        .restore_paths(&RestorePathsOptions {
            paths: vec!["docs".into()],
            source: Some(revision),
            expected_head: None,
            require_clean: false,
        })
        .unwrap();
    assert_eq!(fs::read_to_string(docs.join("note")).unwrap(), "original");
}

#[cfg(unix)]
#[test]
fn batch_restore_rejects_linked_parent_for_write_and_removal() {
    let root = tempfile::tempdir().unwrap();
    let docs = root.path().join("docs");
    let session = RepositorySession::new(root.path());
    session.open().unwrap();
    session.init().unwrap();
    fs::write(root.path().join("readme"), "initial").unwrap();
    session.add_all().unwrap();
    let before = session.commit("base").unwrap()["commit"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    fs::create_dir(&docs).unwrap();
    fs::write(docs.join("note"), "tracked").unwrap();
    session.add_all().unwrap();
    session.commit("add note").unwrap();
    fs::remove_dir_all(&docs).unwrap();
    let other = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(other.path(), &docs).unwrap();
    for source in [None, Some(before)] {
        let result = session.restore_paths(&RestorePathsOptions {
            paths: vec!["docs/note".into()],
            source,
            expected_head: None,
            require_clean: false,
        });
        assert!(result.unwrap_err().to_string().contains("not a directory"));
        assert!(!other.path().join("note").exists());
    }
}
