// (c) Meta Platforms, Inc. and affiliates. Confidential and proprietary.

#[cfg(fbcode_build)]
#[test]
fn preflight_reports_missing_changeset_in_process_stderr() {
    let root = tempfile::tempdir().unwrap();
    let missing_changeset = root.path().join("missing-changeset.txt");
    let output = std::process::Command::new(std::env::var_os("SUPERTD").unwrap())
        .args([
            "ranker",
            "--model-selection-preflight",
            "--project=fbcode",
            "--schedule-type=diff",
            "--changeset",
        ])
        .arg(&missing_changeset)
        .env("SCRIBE_KILLSWITCH_DANGEROUS", "1")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        output.stdout,
        b"model_selection_preflight=skip reason=preflight_error\n"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    let line = stderr
        .strip_suffix('\n')
        .unwrap()
        .strip_prefix("model_selection_preflight_error: ")
        .unwrap();
    assert!(!line.contains(['\r', '\n']), "{stderr}");
    assert!(line.contains("missing-changeset.txt"), "{stderr}");
}

#[cfg(all(fbcode_build, target_os = "linux"))]
#[test]
fn selection_preflight_reports_missing_metadata_in_process_stderr() {
    let root = tempfile::tempdir().unwrap();
    let missing_metadata = root.path().join("missing-diff-metadata.json");
    let output = std::process::Command::new(std::env::var_os("SUPERTD").unwrap())
        .args([
            "selection",
            "--model-selection-preflight",
            "--project=fbcode",
            "--schedule-type=diff",
            "--diff-metadata-file",
        ])
        .arg(&missing_metadata)
        .env("SCRIBE_KILLSWITCH_DANGEROUS", "1")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        output.stdout,
        b"model_selection_preflight=skip reason=preflight_error\n"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    let line = stderr
        .strip_suffix('\n')
        .unwrap()
        .strip_prefix("model_selection_preflight_error: ")
        .unwrap();
    assert!(!line.contains(['\r', '\n']), "{stderr}");
    assert!(line.contains("missing-diff-metadata.json"), "{stderr}");
}
