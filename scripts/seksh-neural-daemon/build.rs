use std::process::Command;

fn main() {
    // Embed the git commit for `--version`. Re-runs on every build (no
    // rerun-if directives) so the hash tracks the current checkout; falls back
    // to "unknown" when building outside a git work tree.
    let commit = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=GIT_COMMIT={commit}");
}