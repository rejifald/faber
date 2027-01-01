//! Text privacy gate: scan files of free text (commit messages, PR title/body,
//! issue and comment text), and the files `scripts/privacy-history.sh` writes,
//! with the same scanner as `tests/privacy.rs`.
//!
//! `cargo run --example privacy_scan -- <file>...` exits 1 on any hit. A hit
//! prints the file, line (for a binary file, the byte offset) and kind, **never the matched text**, and a file name
//! is printed with any private name in it masked: this output lands in a public
//! CI log. Private names are checked only with `FABER_PRIVACY_KEY` set (see
//! `src/privacy.rs`); without it the run says so loudly and still checks
//! credentials and home paths. Not shipped; examples are not part of the
//! release build.

use faber::privacy::{announce_skip, denylist_from_env, is_binary, scan_binary, scan_text};

fn main() {
    let mut names = match denylist_from_env() {
        Ok(names) => names,
        Err(e) => {
            eprintln!("::error::{}", e.describe());
            std::process::exit(1);
        }
    };
    if names.is_none() {
        announce_skip();
    }
    let mut failed = false;
    for path in std::env::args().skip(1) {
        let shown = names
            .as_mut()
            .map_or_else(|| path.clone(), |n| n.mask(&path));
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("::error::{shown}: cannot read ({})", e.kind());
                failed = true;
                continue;
            }
        };
        if is_binary(&bytes) {
            for (at, kind) in scan_binary(&bytes, names.as_mut()) {
                eprintln!("::error::{shown} at byte {at}: {}", kind.describe());
                failed = true;
            }
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (line, kind) in scan_text(&text, names.as_mut()) {
            eprintln!("::error::{shown}:{line}: {}", kind.describe());
            failed = true;
        }
    }
    if failed {
        eprintln!(
            "The matched text is deliberately not printed (public log). \
             Edit a flagged title, body or comment. Text in a pushed commit is already \
             published and a later commit does not take it back: stop and tell the owner. \
             See AGENTS.md."
        );
        std::process::exit(1);
    }
}
