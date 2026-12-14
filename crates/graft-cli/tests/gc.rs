use std::{fs, process::Command};

#[test]
fn gc_reports_repository_disk_usage_separately_from_page_counts() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_graft"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    run(&["init"]);
    let preview =
        || serde_json::from_str::<serde_json::Value>(&run(&["gc", "--json", "--dry-run"])).unwrap();
    // Initialize the lazy store before comparing the two directory snapshots.
    run(&["gc"]);
    let initial = preview()["repository_bytes_before"].as_u64().unwrap();
    fs::write(dir.path().join("outside"), vec![1; 8 << 20]).unwrap();
    fs::write(dir.path().join(".graft/extra"), vec![1; 1 << 20]).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.path(), dir.path().join(".graft/link")).unwrap();
    let dry = preview();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(
        dry["repository_bytes_before"],
        dry["repository_bytes_after"]
    );
    assert_eq!(dry["reclaimed_bytes"], 0);
    let added = dry["repository_bytes_before"].as_u64().unwrap() - initial;
    assert!((900 << 10..2 << 20).contains(&added), "{dry}");

    let report: serde_json::Value = serde_json::from_str(&run(&["gc", "--json"])).unwrap();
    let before = report["repository_bytes_before"].as_u64().unwrap();
    let after = report["repository_bytes_after"].as_u64().unwrap();
    assert_eq!(report["reclaimed_bytes"], before.saturating_sub(after));
    assert_eq!(preview()["repository_bytes_before"], after);
    let summary = run(&["gc"]);
    assert!(
        summary.contains("Repository size") && summary.contains("Reclaimed"),
        "{summary}"
    );
}
