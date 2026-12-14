//! The starter runner image (`docker/runner/Dockerfile`) builds for the host it
//! is built on, amd64 or arm64.
//!
//! BuildKit and buildx set `TARGETARCH`; the legacy builder, which is what a
//! `docker build` gets from Debian's `docker.io` package with no buildx, leaves
//! it empty. A fixed default (it was `arm64`) then built an arm64 runner, Node
//! and Docker CLI on an amd64 Linux host, and the image could not run a job.
//! So the argument has no default, and every step that picks a download by
//! architecture falls back to the base image's own, which is the host's.

use std::path::PathBuf;

fn dockerfile() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docker/runner/Dockerfile");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

/// The Dockerfile's instructions with their `\` continuations joined, comments
/// dropped.
fn instructions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || (current.is_empty() && trimmed.is_empty()) {
            continue;
        }
        match trimmed.strip_suffix('\\') {
            Some(head) => {
                current.push_str(head);
                current.push(' ');
            }
            None => {
                current.push_str(trimmed);
                out.push(std::mem::take(&mut current));
            }
        }
    }
    out
}

#[test]
fn targetarch_has_no_fixed_default() {
    let args: Vec<String> = instructions(&dockerfile())
        .into_iter()
        .filter(|i| i.starts_with("ARG TARGETARCH"))
        .collect();
    assert_eq!(
        args,
        vec!["ARG TARGETARCH".to_string()],
        "TARGETARCH must be declared once, with no default: a default builds \
         the wrong architecture under the legacy builder"
    );
}

#[test]
fn every_arch_choice_falls_back_to_the_host_and_knows_both_arches() {
    let choices: Vec<String> = instructions(&dockerfile())
        .into_iter()
        .filter(|i| i.starts_with("RUN") && i.contains("TARGETARCH"))
        .collect();
    assert!(
        choices.len() >= 3,
        "expected the runner, Node and Docker CLI steps to choose by architecture, \
         found {}",
        choices.len()
    );
    for run in &choices {
        assert!(
            run.contains(r#"arch="${TARGETARCH:-$(dpkg --print-architecture)}""#),
            "a step reads TARGETARCH without the host fallback: {run}"
        );
        assert!(
            !run.contains(r#"case "${TARGETARCH}""#),
            "a step switches on TARGETARCH itself rather than the resolved arch: {run}"
        );
        for arm in ["amd64)", "arm64)", "*) echo \"unsupported architecture"] {
            assert!(run.contains(arm), "a step lacks the `{arm}` arm: {run}");
        }
    }
}
