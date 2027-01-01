//! `install.sh` installs a published release, and only one it could verify. Its
//! cases are in `scripts/test-install.sh`, run here; what they cannot see is
//! whether the names and the policy written into the script are still the ones the
//! release has, so the rest compares those with their sources.

use std::path::Path;
use std::process::Command;

use faber_release::RELEASE_POLICY;

fn read(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

/// The value of `name=value` at the start of a line of `install.sh`.
fn assigned(name: &str) -> String {
    read("install.sh")
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("install.sh does not set {name}"))
        .to_string()
}

#[test]
fn it_installs_a_verified_release_and_refuses_everything_else() {
    let out = Command::new("bash")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/test-install.sh"))
        .output()
        .expect("starting bash");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The script and the updater trust the same repository and the same workflow.
#[test]
fn it_trusts_what_the_release_policy_trusts() {
    let repo = assigned("REPO");
    assert_eq!(
        assigned("REPO_ID"),
        RELEASE_POLICY.repository_id.to_string()
    );
    assert_eq!(
        RELEASE_POLICY.signer_workflow,
        format!("https://github.com/{repo}/.github/workflows/release.yml@refs/heads/main")
    );
    assert_eq!(RELEASE_POLICY.source_ref, "refs/heads/main");
}

#[test]
fn it_uses_assets_the_release_workflow_stages() {
    let workflow = read(".github/workflows/release.yml");
    for name in ["FABER", "LAUNCHER", "AGENT", "APP"] {
        let asset = assigned(name);
        let staged = format!(
            "\"dist/{}\"",
            asset.replace("aarch64-apple-darwin", "${{ matrix.target }}")
        );
        assert!(
            workflow.contains(&staged),
            "release.yml does not stage {asset}"
        );
    }
}

/// It builds nothing and installs no tool.
#[test]
fn it_builds_nothing() {
    let script = read("install.sh");
    for word in ["nvm", "rustup", "cargo", "npm", "git clone"] {
        assert!(!script.contains(word), "install.sh mentions {word}");
    }
}
