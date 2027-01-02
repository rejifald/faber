//! What faber owes a job it is stopping, kept in the audit log until it is done
//! (ADR-0030, ADR-0059 §4).
//!
//! Stopping a refused job is up to three things: its runner is killed, its
//! repository is held, and the repository's cache volume is deleted. Each can
//! fail, wait, or be cut off by faber's own death. So the whole of it is written
//! down as one `owed` line before the first attempt, each part is written off by a
//! line of its own once it is done ([`crate::audit::Record::kill`]), and the next
//! process takes up what the ledger still holds. No return path, and no moment to
//! die at, has to be covered one by one.
//!
//! This module reads and writes the ledger and needs no I/O; the orchestrator
//! pays what is owed.

use std::collections::{BTreeMap, HashMap};

use crate::attribution::job_label;
use crate::audit::{Entry, Record, KILL, MINT};
use crate::gate::{BypassClass, OnBypass};
use crate::job_start::Watch;
use crate::reconcile::BypassView;

/// The `action` of a line that says what is owed.
const OWED: &str = "owed";

/// One of the things faber can owe, as an `owed` line lists it in `owes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Debt {
    /// The runner is to be killed.
    Kill,
    /// The repository is to be held.
    Hold,
    /// The repository's cache volumes are to be deleted.
    Purge,
}

impl Debt {
    fn word(self) -> &'static str {
        match self {
            Debt::Kill => "kill",
            Debt::Hold => "hold",
            Debt::Purge => "purge",
        }
    }
}

/// How a debt was settled: the `action` of the line that writes it off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settled {
    /// The runner is gone.
    Killed,
    /// The hold is in force, and saved.
    Held,
    /// The operator lifted the hold.
    HoldCleared,
    /// Nothing is left for faber to delete.
    Purged,
}

impl Settled {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Settled::Killed => "killed",
            Settled::Held => "held",
            Settled::HoldCleared => "hold_cleared",
            Settled::Purged => "purged",
        }
    }
}

/// A job faber stops, on the runner it ran on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoppedRun {
    pub(crate) repo: String,
    /// The name the runner registered with GitHub. It names one runner for good:
    /// it carries the job it was minted for, the time and this host's instance.
    pub(crate) runner: String,
    /// The job, or 0 where faber stops a runner without having found its job.
    pub(crate) job_id: u64,
    pub(crate) run_id: Option<u64>,
    pub(crate) verdict: Option<String>,
    pub(crate) label: Option<String>,
    /// The class of the gate bypass this answers, or `None` where the job is no
    /// bypass: one stopped at its start, or allowed then and stopped later.
    pub(crate) bypass: Option<BypassClass>,
}

impl StoppedRun {
    /// The job of `b`, as a recorded gate bypass.
    pub(crate) fn bypass(b: &BypassView) -> Self {
        Self {
            bypass: Some(b.class),
            ..Self::allowed(b)
        }
    }

    /// The job of `b`, which faber had allowed at its start: no bypass.
    pub(crate) fn allowed(b: &BypassView) -> Self {
        Self {
            repo: b.repo.clone(),
            runner: b.runner.clone(),
            job_id: b.job_id,
            run_id: Some(b.run_id),
            verdict: Some(b.verdict.clone()),
            label: Some(job_label(&b.repo, Some(&b.workflow), &b.job_name)),
            bypass: None,
        }
    }

    /// The job on `w`'s runner, as far as the job-start check found it.
    pub(crate) fn watched(w: &Watch) -> Self {
        let j = w.judged();
        Self {
            repo: w.repo.clone(),
            runner: w.runner.clone(),
            job_id: j.map_or(0, |j| j.job_id),
            run_id: j.map(|j| j.run_id),
            verdict: j.map(|j| j.verdict.clone()),
            label: j.map(|j| job_label(&w.repo, Some(&j.workflow), &j.job_name)),
            bypass: None,
        }
    }

    /// The gate's verdict on the job, for a sentence about it.
    pub(crate) fn verdict_word(&self) -> &str {
        self.verdict.as_deref().unwrap_or("not judged")
    }

    /// The ledger line that says `debts` are owed for this job, decided while the
    /// host was in `mode`.
    pub(crate) fn owed(&self, debts: &[Debt], mode: OnBypass) -> Record {
        Record {
            run_id: self.run_id,
            verdict: self.verdict.clone(),
            label: self.label.clone(),
            bypass: self.bypass.map(BypassClass::as_str),
            mode: Some(mode.as_str().to_string()),
            owes: debts.iter().map(|d| d.word()).collect(),
            ..Record::kill(&self.repo, self.job_id, &self.runner, OWED)
        }
    }

    /// The ledger line that writes one debt off.
    pub(crate) fn settled(&self, how: Settled) -> Record {
        Record {
            run_id: self.run_id,
            ..Record::kill(&self.repo, self.job_id, &self.runner, how.word())
        }
    }

    fn read(e: &Entry) -> Option<Self> {
        Some(Self {
            repo: e.repo.clone(),
            runner: e.runner.clone()?,
            job_id: e.job_id,
            run_id: e.run_id,
            verdict: e.verdict.clone(),
            label: e.label.clone(),
            bypass: e.bypass.as_deref().and_then(BypassClass::parse),
        })
    }
}

/// What a ledger holds that was owed and never settled.
#[derive(Debug, Default)]
pub(crate) struct Owed {
    /// By `(repo, runner name)`.
    kills: HashMap<(String, String), OwedKill>,
    /// The repositories to hold, each with the job the hold is for.
    pub(crate) holds: BTreeMap<String, StoppedRun>,
    /// The repositories whose cache volumes are to be deleted.
    pub(crate) purges: BTreeMap<String, StoppedRun>,
}

#[derive(Debug)]
struct OwedKill {
    run: StoppedRun,
    ts_ms: u64,
    /// Decided while the host only recorded.
    under_record: bool,
}

impl Owed {
    /// Read `ledger`, the audit log's `kill` lines, oldest first. A log with none
    /// owes nothing.
    pub(crate) fn read(ledger: &[Entry]) -> Self {
        let mut owed = Self::default();
        for e in ledger.iter().filter(|e| e.kind == KILL) {
            let action = e.action.as_deref().unwrap_or_default();
            if action == OWED {
                let Some(run) = StoppedRun::read(e) else {
                    continue;
                };
                let owes = |d: Debt| e.owes.iter().any(|o| o == d.word());
                if owes(Debt::Hold) {
                    owed.holds.insert(run.repo.clone(), run.clone());
                }
                if owes(Debt::Purge) {
                    owed.purges.insert(run.repo.clone(), run.clone());
                }
                if owes(Debt::Kill) {
                    owed.kills.insert(
                        (run.repo.clone(), run.runner.clone()),
                        OwedKill {
                            run,
                            ts_ms: e.ts_ms,
                            under_record: e.mode.as_deref() == Some(OnBypass::Record.as_str()),
                        },
                    );
                }
            } else if action == Settled::Killed.word() {
                if let Some(runner) = &e.runner {
                    owed.kills.remove(&(e.repo.clone(), runner.clone()));
                }
            } else if action == Settled::Held.word() || action == Settled::HoldCleared.word() {
                owed.holds.remove(&e.repo);
            } else if action == Settled::Purged.word() {
                owed.purges.remove(&e.repo);
            }
        }
        owed
    }

    /// The kills still owed on a host in mode `now`, by `(repo, runner name)`.
    ///
    /// One decided under `enforce` is not carried out on a host that has since
    /// gone back to `record`, which kills no bypass. One decided under `record`
    /// (ADR-0059 §5: third-party code, for one) holds in both modes.
    ///
    /// A kill is owed to one runner. `log` is the audit log the runners at hand
    /// were minted in: a `mint` line for the same name, newer than the kill,
    /// makes it another runner's name now, and nothing is owed to that one.
    pub(crate) fn kills(
        self,
        log: &[Entry],
        now: OnBypass,
    ) -> HashMap<(String, String), StoppedRun> {
        let mut kills = self.kills;
        kills.retain(|_, k| k.under_record || now == OnBypass::Enforce);
        for e in log.iter().filter(|e| e.kind == MINT) {
            let Some(runner) = &e.runner else { continue };
            let key = (e.repo.clone(), runner.clone());
            if kills.get(&key).is_some_and(|k| k.ts_ms < e.ts_ms) {
                kills.remove(&key);
            }
        }
        kills.into_iter().map(|(key, k)| (key, k.run)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNER: &str = "faber-5-1000";

    fn run(runner: &str, bypass: Option<BypassClass>) -> StoppedRun {
        StoppedRun {
            repo: "owner/demo".into(),
            runner: runner.into(),
            job_id: 7,
            run_id: Some(900),
            verdict: Some("refuse:actor:dependabot[bot]".into()),
            label: Some("owner/demo · CI · build".into()),
            bypass,
        }
    }

    /// What a later process reads of `r`, stamped `ts_ms`.
    fn read_back(r: &Record, ts_ms: u64) -> Entry {
        let line = serde_json::to_string(r).expect("serialises");
        Entry {
            ts_ms,
            ..serde_json::from_str(&line).expect("reads back")
        }
    }

    const ALL: [Debt; 3] = [Debt::Kill, Debt::Hold, Debt::Purge];

    /// Each part of an answer is written off on its own, in any order, and the
    /// rest stays owed.
    #[test]
    fn each_debt_is_settled_by_its_own_line_only() {
        let run = run(RUNNER, Some(BypassClass::Trust));
        let left = |settled: &[Settled]| {
            let mut log = vec![read_back(&run.owed(&ALL, OnBypass::Enforce), 1)];
            log.extend(settled.iter().map(|s| read_back(&run.settled(*s), 2)));
            let owed = Owed::read(&log);
            let (holds, purges) = (owed.holds.len(), owed.purges.len());
            (owed.kills(&log, OnBypass::Enforce).len(), holds, purges)
        };
        assert_eq!(left(&[]), (1, 1, 1));
        assert_eq!(left(&[Settled::Killed]), (0, 1, 1));
        assert_eq!(left(&[Settled::Held]), (1, 0, 1));
        assert_eq!(left(&[Settled::HoldCleared]), (1, 0, 1));
        assert_eq!(left(&[Settled::Purged]), (1, 1, 0));
        assert_eq!(
            left(&[Settled::Purged, Settled::Killed, Settled::Held]),
            (0, 0, 0)
        );
    }

    /// What is read back is the job that was written down, so a kill taken up by
    /// the next process is recorded as this one would have recorded it.
    #[test]
    fn a_kill_reads_back_whole() {
        for bypass in [Some(BypassClass::ThirdParty), None] {
            let run = run(RUNNER, bypass);
            let log = [read_back(&run.owed(&[Debt::Kill], OnBypass::Enforce), 1)];
            let kills = Owed::read(&log).kills(&log, OnBypass::Enforce);
            assert_eq!(kills[&("owner/demo".into(), RUNNER.into())], run);
        }
    }

    /// A log from before the ledger, and lines a reader cannot use, owe nothing.
    #[test]
    fn a_log_without_the_ledger_owes_nothing() {
        let old: Vec<Entry> = [
            r#"{"ts_ms":1,"kind":"mint","repo":"owner/demo","job_id":5,"runner":"faber-5-1000"}"#,
            r#"{"ts_ms":2,"kind":"fault","repo":"owner/demo","job_id":7,"runner":"faber-5-1000","result":"gate_bypass","action":"trust"}"#,
            r#"{"ts_ms":3,"kind":"kill","repo":"owner/demo","job_id":7}"#,
            r#"{"ts_ms":4,"kind":"kill","repo":"owner/demo","job_id":7,"action":"owed"}"#,
        ]
        .iter()
        .map(|l| serde_json::from_str(l).expect("a line"))
        .collect();
        let owed = Owed::read(&old);
        assert!(owed.holds.is_empty() && owed.purges.is_empty());
        assert!(owed.kills(&old, OnBypass::Enforce).is_empty());
    }

    /// A kill is owed to the runner it was decided for: not to another runner of
    /// the same job, and not to one minted later under the same name.
    #[test]
    fn a_kill_is_never_owed_to_a_newer_runner() {
        let mint = |runner: &str, ts| {
            read_back(
                &Record::mint("owner/demo", 5, runner, "linux-docker", "label"),
                ts,
            )
        };
        let owed = read_back(
            &run(RUNNER, None).owed(&[Debt::Kill], OnBypass::Enforce),
            20,
        );
        let kills = |log: &[Entry]| -> Vec<String> {
            let kills = Owed::read(log).kills(log, OnBypass::Enforce);
            kills.into_keys().map(|(_, runner)| runner).collect()
        };
        let log = [mint(RUNNER, 10), owed.clone(), mint("faber-5-2000", 30)];
        assert_eq!(kills(&log), [RUNNER], "the job's next runner owes nothing");
        let log = [mint(RUNNER, 10), owed, mint(RUNNER, 30)];
        assert!(kills(&log).is_empty(), "the name is another runner's now");
    }

    /// The mode in force decides: a kill only `enforce` asks for is not carried
    /// out on a host that records, and one `record` asked for is owed in both.
    #[test]
    fn a_kill_holds_in_the_mode_that_asked_for_it() {
        for (decided, now, owed) in [
            (OnBypass::Enforce, OnBypass::Enforce, 1),
            (OnBypass::Enforce, OnBypass::Record, 0),
            (OnBypass::Record, OnBypass::Record, 1),
            (OnBypass::Record, OnBypass::Enforce, 1),
        ] {
            let log = [read_back(
                &run(RUNNER, None).owed(&[Debt::Kill], decided),
                1,
            )];
            assert_eq!(
                Owed::read(&log).kills(&log, now).len(),
                owed,
                "{decided:?} → {now:?}"
            );
        }
    }
}
