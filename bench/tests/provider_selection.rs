use std::process::Command;

#[test]
fn explicitly_requested_unsupported_provider_cannot_write_mock_results() {
    let dir = tempfile::tempdir().expect("temporary benchmark output directory");
    for provider in [Some("theorem-proxy"), Some("mispelled-provider"), None] {
        let label = dir.path().join(provider.unwrap_or("missing-provider"));
        let output = Command::new(env!("CARGO_BIN_EXE_bench"))
            .args(["run", "--date"])
            .arg(&label)
            .arg("--provider")
            .args(provider)
            .output()
            .expect("run benchmark CLI with default seeds");

        assert_eq!(output.status.code(), Some(2), "provider {provider:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("provider"), "{stderr}");
        if let Some(provider) = provider {
            assert!(stderr.contains(provider), "{stderr}");
        }
        assert!(!label.with_extension("json").exists());
    }
}
