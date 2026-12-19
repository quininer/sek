//! Runs the python pty suite under tests/pty/ as an integration test, so
//! `cargo test` covers the shell's observable behavior too.

use std::process::Command;

fn seksh_bin() -> String {
    // Build the binary from here: where the build output lands is not fixed
    // (build-dir-new-layout, custom target dirs), so the path comes from the
    // build itself rather than from a guess.
    let output = Command::new("cargo")
        .args([
            "build", "--bin", "seksh",
            "--manifest-path", &format!("{}/Cargo.toml", env!("CARGO_MANIFEST_DIR")),
            "--quiet", "--message-format=json",
        ])
        .output()
        .expect("failed to run cargo");

    assert!(
        output.status.success(),
        "cargo build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };

        if message["reason"] != "compiler-artifact" {
            continue;
        }

        let target = &message["target"];
        let is_bin = target["kind"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"));
        if target["name"] != "seksh" || !is_bin {
            continue;
        }

        if let Some(executable) = message["executable"].as_str() {
            return executable.to_owned();
        }
    }

    panic!("cargo build did not report the seksh executable");
}

#[test]
fn pty_behavior() {
    let bin = seksh_bin();

    let status = Command::new("python3")
        .arg(format!("{}/tests/pty/run.py", env!("CARGO_MANIFEST_DIR")))
        .arg("--no-build")
        .env("SEK_BIN", &bin)
        .status()
        .expect("failed to run python3");

    assert!(status.success(), "pty behavior tests failed");
}
