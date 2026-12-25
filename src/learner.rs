//! The learner — what faber knows about each job class: its caps, the windows of
//! peaks they are learned from, its CPU shares, the operator's pins, and the
//! would-be p75 and p90 reservations.
//!
//! Split out of [`crate::limiter`], which keeps admission, the ledgers, the budget
//! and the readings, and asks here what a class reserves. See
//! `guide/autolimiter.md` for the design both halves serve.
//!
//! The learner logs nothing, keeps no warning and wakes nobody: a call that can
//! change what the operator should see returns an [`Outcome`], and the limiter acts
//! on it. It takes no limiter lock either, so its own lock is always the last one
//! taken: whatever it needs from the config ([`Rules`]), the budget or the VM is
//! handed to it.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use serde::Serialize;

use crate::config::{AutoLimitConfig, CpuConfig};
use crate::docker::{self, CpuUsage, Limits, ResourceLimits, RunReport};
use crate::limiter::{disk_charge_mib, fmt_cores, Reservation, DISK_CHARGE_MIB};
use crate::reserve::ReserveMode;

/// Floor on any single container cap, so a trivially-small learned value can't
/// OOM the job on ordinary startup overhead.
const MIN_CAP_MIB: u64 = 256;
/// Multiplier applied to a container's cap when it OOMs (a censored sample).
const OOM_BUMP: f64 = 1.5;
/// How many of a class's most recent runs an OOM must be among for its hold at
/// the escalation threshold to be put to the owner (ADR-0053): an OOM still in
/// the window but older than this is history, not a job failing now.
const RECENT_OOM_RUNS: usize = 5;
/// Floor on a runner's CPU share (millicores). The share is also the runner's
/// `--cpus` quota, and below one core a job's own toolchain start-up is throttled
/// into the very timeouts ADR-0019 exists to prevent.
const MIN_RUNNER_MCPU: u64 = 1000;
/// Floor on dind's CPU share (millicores). Reserved only — never a quota.
const MIN_DIND_MCPU: u64 = 100;
/// dind's CPU share while its class has no CPU sample yet.
const PROFILING_DIND_MCPU: u64 = 1000;
/// A container that ran under a quota and was throttled in at least this share of
/// its CFS periods hit that quota: its measured peak is only "at least this much",
/// the CPU analogue of an OOM kill.
const THROTTLE_CENSOR: f64 = 0.10;
/// Multiplier applied to the quota a throttled container ran under (a censored
/// sample), as [`OOM_BUMP`] is to a memory cap.
const CPU_BUMP: f64 = 1.5;

/// The learning + enforcement state for one job class.
#[derive(Debug, Clone)]
struct ClassCap {
    /// Human label for the panel: `repo · workflow · job`.
    label: String,
    runner_mib: u64,
    dind_mib: u64,
    status: CapStatus,
    pinned: bool,
    /// CPU shares in millicores (ADR-0019): what admission reserves for the runner
    /// and dind containers. The runner's is also its `--cpus` quota; dind's is
    /// reserved only.
    runner_mcpu: u64,
    dind_mcpu: u64,
    /// Where the CPU shares came from. Independent of `status`: a class can have a
    /// learned memory cap and still be profiling CPU, or the reverse.
    cpu_status: CapStatus,
    /// Operator-pinned CPU shares the learner won't touch. Independent of
    /// `pinned`, because every pin written before ADR-0019 pins memory alone.
    cpu_pinned: bool,
    peaks_runner: VecDeque<u64>,
    peaks_dind: VecDeque<u64>,
    cpu_peaks_runner: VecDeque<u64>,
    cpu_peaks_dind: VecDeque<u64>,
    /// Parallel to `peaks_runner` / `peaks_dind`: whether each sample was censored
    /// (an OOM stood in for the peak). ADR-0033 §1: a window holding one is not a
    /// distribution yet.
    censored_runner: VecDeque<bool>,
    censored_dind: VecDeque<bool>,
    /// The would-be p75 reservation of each container (ADR-0033 §1), in MiB:
    /// `min(cap, p75(window) × margin)`, equal to the cap while the window is not
    /// full, holds a censored sample, or the class is pinned. Measured only —
    /// admission debits the cap.
    shadow_runner_mib: u64,
    shadow_dind_mib: u64,
    /// Finished runs judged against the p75 reservation (those where it was below
    /// the cap for at least one container), and how many of them peaked above it.
    /// Rebuilt by the startup replay, so they need no storage of their own.
    p75_runs: u64,
    p75_trips: u64,
    /// The would-be p90 reservation of each container (ADR-0066 §1), in MiB:
    /// `min(cap, p90(window) × 1.1)`, equal to the cap in the same three cases as
    /// the p75 figure. Measured only.
    shadow_p90_runner_mib: u64,
    shadow_p90_dind_mib: u64,
    /// The p75 pair's twins for the p90 reservation.
    p90_runs: u64,
    p90_trips: u64,
    /// ADR-0053: the class was OOM-killed and wants more than the escalation
    /// threshold, so an OOMing container is held there. Set by [`apply_want`].
    oom_held: bool,
    /// While `oom_held`: the caps a pin needs to stop the OOMs — each proven
    /// container at its want, the other at its cap. Set by [`apply_want`].
    held_pin: (u64, u64),
}

impl ClassCap {
    /// A class nothing has been learned about yet: every cap and share at its
    /// profiling default.
    fn profiling(label: &str, defaults: Shares) -> Self {
        Self {
            label: label.to_string(),
            runner_mib: defaults.runner_mib,
            dind_mib: defaults.dind_mib,
            status: CapStatus::Profiling,
            pinned: false,
            runner_mcpu: defaults.runner_mcpu,
            dind_mcpu: defaults.dind_mcpu,
            cpu_status: CapStatus::Profiling,
            cpu_pinned: false,
            peaks_runner: VecDeque::new(),
            peaks_dind: VecDeque::new(),
            cpu_peaks_runner: VecDeque::new(),
            cpu_peaks_dind: VecDeque::new(),
            censored_runner: VecDeque::new(),
            censored_dind: VecDeque::new(),
            shadow_runner_mib: defaults.runner_mib,
            shadow_dind_mib: defaults.dind_mib,
            p75_runs: 0,
            p75_trips: 0,
            shadow_p90_runner_mib: defaults.runner_mib,
            shadow_p90_dind_mib: defaults.dind_mib,
            p90_runs: 0,
            p90_trips: 0,
            oom_held: false,
            held_pin: (0, 0),
        }
    }
}

/// One class's caps and CPU shares — stored, or the profiling defaults a class
/// that has never run would launch at.
#[derive(Debug, Clone, Copy)]
struct Shares {
    runner_mib: u64,
    dind_mib: u64,
    /// The would-be p75 reservations (ADR-0033), never debited.
    shadow_runner_mib: u64,
    shadow_dind_mib: u64,
    /// The would-be p90 reservations (ADR-0066), never debited.
    shadow_p90_runner_mib: u64,
    shadow_p90_dind_mib: u64,
    runner_mcpu: u64,
    dind_mcpu: u64,
}

impl Shares {
    /// The profiling defaults: the memory ceiling for both containers, the CPU
    /// ceiling for the runner, [`PROFILING_DIND_MCPU`] for dind.
    fn profiling(rules: &Rules) -> Self {
        Self {
            runner_mib: rules.profiling_cap_mib,
            dind_mib: rules.profiling_cap_mib,
            shadow_runner_mib: rules.profiling_cap_mib,
            shadow_dind_mib: rules.profiling_cap_mib,
            shadow_p90_runner_mib: rules.profiling_cap_mib,
            shadow_p90_dind_mib: rules.profiling_cap_mib,
            runner_mcpu: cpu_ceiling(&rules.cpu),
            dind_mcpu: PROFILING_DIND_MCPU,
        }
    }

    /// `key`'s stored caps, or `defaults` for a class never seen.
    fn of(classes: &HashMap<String, ClassCap>, key: &str, defaults: Shares) -> Self {
        match classes.get(key) {
            Some(c) => Self {
                runner_mib: c.runner_mib,
                dind_mib: c.dind_mib,
                shadow_runner_mib: c.shadow_runner_mib,
                shadow_dind_mib: c.shadow_dind_mib,
                shadow_p90_runner_mib: c.shadow_p90_runner_mib,
                shadow_p90_dind_mib: c.shadow_p90_dind_mib,
                runner_mcpu: c.runner_mcpu,
                dind_mcpu: c.dind_mcpu,
            },
            None => defaults,
        }
    }

    /// What admitting a job of this class debits. A class served by a profile that
    /// was granted no daemon pays for one container, in both units (issue #43),
    /// and is charged a light job's disk (ADR-0032 §1).
    fn reservation(self, dind: bool) -> Reservation {
        Reservation {
            mib: self.runner_mib + if dind { self.dind_mib } else { 0 },
            mcpu: self.runner_mcpu + if dind { self.dind_mcpu } else { 0 },
            disk_mib: disk_charge_mib(dind),
            shadow_mib: self.shadow_runner_mib + if dind { self.shadow_dind_mib } else { 0 },
            shadow_p90_mib: self.shadow_p90_runner_mib
                + if dind { self.shadow_p90_dind_mib } else { 0 },
        }
    }
}

/// How one about-to-be-minted runner should be sized: what its two containers are
/// capped at, and what the ledger debits for it. The two are deliberately
/// different — see [`Learner::sizing_for`].
#[derive(Debug, Clone, PartialEq)]
pub struct Sizing {
    /// Docker `--memory` for the runner and dind containers, and the runner's
    /// `--cpus` quota: the worst case over every class this runner could be handed.
    pub limits: Limits,
    /// What admission debits — the minted-for class's own reservation.
    pub reservation: Reservation,
    /// The minted-for class has never run: this is its profiling run.
    pub profiling: bool,
    /// Set when a *peer* class in the cohort, not the minted-for one, set the
    /// ceiling. Carries that class's label for the provisioning log line.
    pub raised_by: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CapStatus {
    /// No samples yet — runs at the bounded profiling ceiling.
    Profiling,
    /// Cap derived from observed peaks.
    Learned,
    /// Learned cap exceeded the escalation threshold; held at the ceiling pending
    /// operator confirmation.
    Warned,
    /// Operator-pinned; the learner won't touch it.
    Pinned,
}

/// The `[autolimit]` settings a class is learned under, copied out of the config so
/// the learner never reads it under the limiter's lock.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rules {
    margin: f64,
    window: usize,
    profiling_cap_mib: u64,
    escalation_frac: f64,
    cpu: CpuConfig,
}

impl Rules {
    pub fn of(cfg: &AutoLimitConfig) -> Self {
        Self {
            margin: cfg.margin,
            window: cfg.window,
            profiling_cap_mib: cfg.profiling_cap_mib,
            escalation_frac: cfg.escalation_frac,
            cpu: cfg.cpu,
        }
    }

    /// What a class nothing has been learned about yet reserves.
    pub fn unknown_reservation(&self, dind: bool) -> Reservation {
        Shares::profiling(self).reservation(dind)
    }
}

/// What to do with a class's panel warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Warning {
    /// The class is held: raise this text, in place of any earlier one.
    Raise(String),
    /// Nothing holds the class any more.
    Clear,
}

/// What a finished run or a pin changed, for the limiter to act on.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// The memory warning. `None` when the class's memory is pinned: the run left
    /// its caps alone, so no waiter has anything new to look at either.
    pub memory: Option<Warning>,
    /// The CPU warning. `None` leaves it as it stands.
    pub cpu: Option<Warning>,
    /// The (runner, dind) caps, in MiB, of a class an OOM bumped and nothing holds.
    pub oom_bumped: Option<(u64, u64)>,
}

/// The classes as the dashboard shows them, both lists read under one lock.
pub(crate) struct ClassViews {
    /// Largest reservation first.
    pub classes: Vec<ClassCapView>,
    /// Most OOMs first.
    pub oom_held: Vec<OomHeldView>,
}

/// The ADR-0033 §5 learner rule under `"p75"`: the report as the learner should
/// see it, or `None` to keep the run out of the learner altogether.
///
/// Under `"max"` the report is learned exactly as it always was. Under `"p75"` a
/// container whose latched hierarchical `memory.events` shows a host OOM
/// (`oom_kill` rose, `oom` did not) is not a class sample: its OOM flag is dropped
/// and its truncated peak with it. A raised `oom` — the runner's own, or dind's
/// local one — stays a class sample, censored and bumped as today. A run whose only
/// OOM signal was a host OOM is kept out entirely, like an idle reclaim or an infra
/// failure. A runner with no `memory.events` reading at all is never called a host
/// OOM, so an `OOMKilled` there stays a class OOM, which errs safe.
pub fn learnable_under(mode: ReserveMode, report: &RunReport) -> Option<RunReport> {
    if mode != ReserveMode::P75 {
        return Some(report.clone());
    }
    let runner_host = report.host_oom_runner();
    // dind's flag is its *local* `oom`: raised, it is a breach of dind's own cap.
    let dind_host = report.host_oom_dind() && !report.oom_dind;
    if !runner_host && !dind_host {
        return Some(report.clone());
    }
    let mut learned = report.clone();
    if runner_host {
        learned.oom_runner = false;
        learned.runner_peak_mib = None;
    }
    if dind_host {
        learned.dind_peak_mib = None;
    }
    (learned.oom_runner || learned.oom_dind).then_some(learned)
}

/// Every class faber has learned or the operator has pinned.
pub(crate) struct Learner {
    /// Locked last: the limiter calls in while it holds its config or its ledger,
    /// and nothing here takes another lock.
    classes: Mutex<HashMap<String, ClassCap>>,
}

impl Learner {
    pub fn new(rules: &Rules, pinned: &HashMap<String, Limits>) -> Self {
        let defaults = Shares::profiling(rules);
        let mut classes = HashMap::new();
        for (key, limits) in pinned {
            let mut cap = ClassCap::profiling(key, defaults);
            cap.runner_mib = limits.runner.memory_mib;
            cap.dind_mib = limits.dind.memory_mib;
            cap.status = CapStatus::Pinned;
            cap.pinned = true;
            pin_cpu(&mut cap, limits);
            refresh_shadow(&mut cap, rules.margin, rules.window);
            classes.insert(key.clone(), cap);
        }
        Self {
            classes: Mutex::new(classes),
        }
    }

    /// The per-container caps (and whether this is a profiling run) to launch a
    /// class's next job with. An unknown class profiles at the bounded ceiling.
    /// With CPU admission on, the runner also gets its class's CPU share as a
    /// `--cpus` quota (see [`Self::sizing_for`] for the cohort version).
    ///
    /// `dind` is the profile's daemon grant. A class served by a profile that was
    /// granted none is sized — and charged — for one container, because that is
    /// how many will exist. Without this the ledger would hold the whole profiling
    /// ceiling (gigabytes) against a container faber never starts, and, since no
    /// dind sample is ever taken for such a class, would keep holding it forever:
    /// the learner only lowers a cap on evidence, and there is none coming.
    ///
    /// Tests only: production sizes a container for its whole queued cohort
    /// ([`Self::sizing_for`]), which this is the one-class case of.
    #[cfg(test)]
    pub fn limits_for(&self, class: &str, dind: bool, rules: &Rules, ncpu: u64) -> (Limits, bool) {
        let classes = self.classes.lock().unwrap();
        let own = Shares::of(&classes, class, Shares::profiling(rules));
        let limits = container_limits(
            own.runner_mib,
            own.dind_mib,
            runner_quota(&rules.cpu, ncpu, own.runner_mcpu),
        );
        (without_dind(limits, dind), !classes.contains_key(class))
    }

    /// What a class's next job will reserve: runner + dind cap, and runner + dind
    /// CPU share.
    pub fn reservation_for(&self, class: &str, dind: bool, rules: &Rules) -> Reservation {
        let classes = self.classes.lock().unwrap();
        Shares::of(&classes, class, Shares::profiling(rules)).reservation(dind)
    }

    /// The CPU to charge for an adopted container that carries no
    /// `org.faber.reserved-mcpu` label — one a binary from before ADR-0019 minted:
    /// its class's current share, or nothing for a class this process knows
    /// nothing about. Unlike memory, a guess here cannot hurt the host: CPU is
    /// compressible, and the pressure gate sees what the ledger misses.
    pub fn known_mcpu_for(&self, class: &str, dind: bool) -> u64 {
        let classes = self.classes.lock().unwrap();
        classes
            .get(class)
            .map_or(0, |c| c.runner_mcpu + if dind { c.dind_mcpu } else { 0 })
    }

    /// Size a runner for **every job it could be handed**, not just the one it was
    /// minted for.
    ///
    /// A JIT runner is not job-pinned: faber mints it for one queued job, but
    /// GitHub dispatches whichever queued job it likes to the freshly-registered
    /// runner, and the two come apart routinely (a few percent of mints across a
    /// long live log; every mint in some short windows). Sizing the containers
    /// for the minted-for class alone therefore runs job B under the cgroup limit
    /// computed for job A — and when B is the heavier of the two, the kernel kills
    /// it mid-step. The same commit then passes or fails run to run depending on a
    /// pairing nothing in the workflow controls.
    ///
    /// So the **container ceiling** is the per-container max over `cohort` — the
    /// classes of every job currently queued that this runner's labels can serve.
    /// Whichever of them GitHub picks, the container is already big enough, so the
    /// OOM is structurally impossible rather than merely unlikely. The runner's
    /// `--cpus` quota (ADR-0019, only with CPU admission on) is the same max over
    /// the cohort's runner CPU shares, for the same reason: a quota sized for a
    /// light class would throttle the heavy job GitHub hands it into its timeouts.
    ///
    /// The **reservation** stays the minted-for class's own, deliberately decoupled
    /// from the ceiling. The ledger's job is to bound the *aggregate* footprint, and
    /// dispatch is a permutation: every cohort job runs exactly once, so the total
    /// memory the cohort consumes is the same whichever runner takes which job.
    /// Reserving the ceiling for every runner would instead count the single
    /// heaviest job once per runner — one 10 GiB class in a cohort of six would
    /// demand 60 GiB of an 18 GiB budget and collapse concurrency to one runner —
    /// while buying no protection for the one container that will actually hold it.
    /// What that leaves exposed is only an *ordering* effect (light-minted runners
    /// admitted first, then handed the heavy job), which is what Gate 2's live
    /// `MemAvailable` check, `headroom_mib` and `reserve_mib` are there to absorb.
    ///
    /// The ceiling maxes over each class's **stored** cap — already clamped by
    /// [`apply_want`] — never over a raw `want`, so a cohort can never grant a class
    /// more than the escalation guard would.
    pub fn sizing_for(
        &self,
        class: &str,
        cohort: &[String],
        dind: bool,
        rules: &Rules,
        ncpu: u64,
    ) -> Sizing {
        let classes = self.classes.lock().unwrap();
        // An unknown class would profile at the bounded ceiling, so a runner that
        // could be handed it must be able to hold that much too.
        let defaults = Shares::profiling(rules);
        let label_of = |key: &str| {
            classes
                .get(key)
                .map_or_else(|| key.to_string(), |c| c.label.clone())
        };
        let own = Shares::of(&classes, class, defaults);
        let profiling = !classes.contains_key(class);

        let mut runner_mib = own.runner_mib;
        let mut dind_mib = own.dind_mib;
        let mut runner_mcpu = own.runner_mcpu;
        // The peer that pushed the ceiling furthest above our own, for the log line.
        let mut raised_by: Option<(u64, String)> = None;
        // The peer holding the largest runner CPU share, if it beat our own.
        let mut quota_raised_by: Option<String> = None;
        for peer in cohort.iter().filter(|p| p.as_str() != class) {
            let s = Shares::of(&classes, peer, defaults);
            if s.runner_mib > runner_mib || s.dind_mib > dind_mib {
                let (r, d) = (s.runner_mib, s.dind_mib);
                if raised_by.as_ref().is_none_or(|(w, _)| r + d > *w) {
                    raised_by = Some((r + d, label_of(peer)));
                }
                runner_mib = runner_mib.max(r);
                dind_mib = dind_mib.max(d);
            }
            if s.runner_mcpu > runner_mcpu {
                runner_mcpu = s.runner_mcpu;
                quota_raised_by = Some(label_of(peer));
            }
        }
        let quota = runner_quota(&rules.cpu, ncpu, runner_mcpu);
        // A peer that raised only the quota still sized this runner; name it when
        // no memory peer did, and only when a quota is actually applied.
        let raised_by = raised_by
            .map(|(_, label)| label)
            .or(quota_raised_by.filter(|_| quota > 0.0));
        // Both numbers lose their dind half together when the profile was granted
        // no daemon — the cohort is one profile's queue, so every class in it is
        // served by the same grant and there is no peer whose dind could raise it.
        Sizing {
            limits: without_dind(container_limits(runner_mib, dind_mib, quota), dind),
            reservation: own.reservation(dind),
            profiling,
            raised_by,
        }
    }

    /// The human label already learned for `class`, if any.
    ///
    /// An adopted run has a class key but no workflow *name* (that never reached
    /// a container label, and the key carries only the workflow id). Reusing what
    /// the class already answers to is what stops an adoption from renaming a
    /// class in the dashboard to a degraded form of its own name.
    pub fn label_for(&self, class: &str) -> Option<String> {
        self.classes
            .lock()
            .unwrap()
            .get(class)
            .map(|c| c.label.clone())
    }

    /// Fold one finished run into the class's learned caps and CPU shares. Pinned
    /// caps and pinned shares are each left untouched, independently. Surfaces a
    /// warning when a run escalated.
    pub fn record_run(
        &self,
        class: &str,
        label: &str,
        report: &RunReport,
        rules: &Rules,
        budget: u64,
    ) -> Outcome {
        let Rules {
            margin,
            window,
            profiling_cap_mib: profiling_cap,
            escalation_frac,
            cpu,
        } = *rules;
        let defaults = Shares::profiling(rules);
        let mut outcome = Outcome::default();
        let mut classes = self.classes.lock().unwrap();
        let entry = classes
            .entry(class.to_string())
            .or_insert_with(|| ClassCap::profiling(label, defaults));
        entry.label = label.to_string();

        // CPU first: the memory pin's early return below must not freeze the CPU
        // shares as well. Learned in every CPU mode, so turning `auto` on starts
        // from history rather than from a profiling storm.
        if !entry.cpu_pinned {
            let runner = cpu_sample(
                report.runner_cpu,
                report.applied_runner_mcpu,
                entry.runner_mcpu,
            );
            let dind = cpu_sample(report.dind_cpu, report.applied_dind_mcpu, entry.dind_mcpu);
            if let Some(msg) = learn_cpu(entry, runner, dind, window, margin, cpu_ceiling(&cpu)) {
                // A held share only holds anything once CPU admission is on; before
                // that it would bury the memory warnings under advice with no effect.
                // The class still reads `warned`, so the dashboard shows what `auto`
                // would hold.
                outcome.cpu = Some(if cpu.mode.enabled() {
                    Warning::Raise(msg)
                } else {
                    Warning::Clear
                });
            } else if entry.cpu_status != CapStatus::Warned {
                outcome.cpu = Some(Warning::Clear);
            }
            // Same reasoning as the dind memory cap below: no share for a container
            // that does not exist.
            if report.dind == Some(false) {
                entry.dind_mcpu = 0;
            }
        }

        if entry.pinned {
            return outcome; // operator owns this cap
        }

        // An OOM is a censored sample: the true peak is at least the cap, so feed
        // the current cap (bumped) as the sample for the offending container.
        //
        // The cap to censor at is the one the container *actually ran under*, which
        // cohort sizing can raise above this class's own (see
        // [`Self::sizing_for`]). Censoring at the class cap instead would
        // under-bump a class killed at a much higher ceiling — it would "learn" a
        // value below the peak it had already demonstrably exceeded, and OOM again.
        let runner_cap = entry.runner_mib.max(report.applied_runner_mib);
        let dind_cap = entry.dind_mib.max(report.applied_dind_mib);
        let runner_sample = sample_for(report.runner_peak_mib, report.oom_runner, runner_cap);
        let dind_sample = sample_for(report.dind_peak_mib, report.oom_dind, dind_cap);
        // ADR-0033 rollout step 1: judge the run against the p75 reservation the
        // class held *before* it, then fold it in. Measurement only.
        judge_p75(
            entry,
            (report.runner_peak_mib, report.oom_runner),
            (report.dind_peak_mib, report.oom_dind),
        );
        judge_p90(
            entry,
            (report.runner_peak_mib, report.oom_runner),
            (report.dind_peak_mib, report.oom_dind),
        );
        if let Some(s) = runner_sample {
            push_sample(
                &mut entry.peaks_runner,
                &mut entry.censored_runner,
                s,
                report.oom_runner,
                window,
            );
        }
        if let Some(s) = dind_sample {
            push_sample(
                &mut entry.peaks_dind,
                &mut entry.censored_dind,
                s,
                report.oom_dind,
                window,
            );
        }

        // rolling-max × margin gives raise-fast (a new high lifts the max at once)
        // and lower-slow (the max only drops once every high sample ages out).
        let want_runner = cap_from(&entry.peaks_runner, margin);
        let want_dind = cap_from(&entry.peaks_dind, margin);

        // Escalation: a class wanting more than a budget fraction is held at the
        // profiling ceiling pending a pin, and warned — don't silently feed it.
        outcome.memory = Some(Warning::Clear);
        match apply_want(
            entry,
            want_runner,
            want_dind,
            profiling_cap,
            budget,
            escalation_frac,
        ) {
            Some(msg) => outcome.memory = Some(Warning::Raise(msg)),
            None => {
                if report.oom_runner || report.oom_dind {
                    outcome.oom_bumped = Some((entry.runner_mib, entry.dind_mib));
                }
            }
        }
        // A job that ran without a daemon has no dind cap to hold, and
        // `apply_want` would otherwise floor it at `MIN_CAP_MIB` off a sample
        // window that will never fill. The stored value no longer decides anything
        // — every read goes through `without_dind` — but the panel shows it, and a
        // cap for a container that does not exist is a lie in the one view an
        // operator uses to reason about the budget.
        //
        // Keyed on the report's own `dind` fact rather than on a zero
        // `applied_dind_mib`: a run that never reached a container reports zero
        // ceilings too, and that is not the same claim.
        if report.dind == Some(false) {
            entry.dind_mib = 0;
        }
        refresh_shadow(entry, margin, window);
        outcome
    }

    /// Pin a class to an operator-set cap the learner won't touch.
    ///
    /// Memory is always pinned. CPU is pinned only when `limits.runner.cpus` is
    /// set: every pin written before ADR-0019 carries `0.0` there, and must keep
    /// meaning exactly what it meant — memory only, CPU still learned. A zero
    /// therefore leaves the CPU side as it is rather than clearing a CPU pin, so a
    /// client that knows nothing about CPU cannot silently withdraw one; `unpin`
    /// is what releases both.
    pub fn pin(&self, class: &str, limits: Limits, rules: &Rules) -> Outcome {
        let mut classes = self.classes.lock().unwrap();
        let entry = classes
            .entry(class.to_string())
            .or_insert_with(|| ClassCap::profiling(class, Shares::profiling(rules)));
        entry.runner_mib = limits.runner.memory_mib.max(MIN_CAP_MIB);
        entry.dind_mib = limits.dind.memory_mib.max(MIN_CAP_MIB);
        entry.pinned = true;
        entry.status = CapStatus::Pinned;
        entry.oom_held = false;
        pin_cpu(entry, &limits);
        refresh_shadow(entry, rules.margin, rules.window);
        Outcome {
            memory: Some(Warning::Clear),
            cpu: entry.cpu_pinned.then_some(Warning::Clear),
            oom_bumped: None,
        }
    }

    /// Un-pin a class, returning its caps — and its CPU shares, if pinned — to
    /// learned control.
    pub fn unpin(&self, class: &str, rules: &Rules) {
        if let Some(entry) = self.classes.lock().unwrap().get_mut(class) {
            entry.pinned = false;
            entry.status = CapStatus::Learned;
            if entry.cpu_pinned {
                entry.cpu_pinned = false;
                entry.cpu_status = CapStatus::Learned;
            }
            refresh_shadow(entry, rules.margin, rules.window);
        }
    }

    /// The pinned caps, for persistence to the overrides file. `cpus` carries a
    /// class's pinned CPU shares, and stays `0.0` — "not pinned" — for a class
    /// whose CPU is learned.
    pub fn pinned_caps(&self) -> HashMap<String, Limits> {
        self.classes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, c)| c.pinned)
            .map(|(k, c)| {
                let pinned_cores = |mcpu: u64| if c.cpu_pinned { cores(mcpu) } else { 0.0 };
                let mut limits =
                    container_limits(c.runner_mib, c.dind_mib, pinned_cores(c.runner_mcpu));
                limits.dind.cpus = pinned_cores(c.dind_mcpu);
                (k.clone(), limits)
            })
            .collect()
    }

    /// Seed a class's rolling window from replayed audit history (startup only,
    /// so learned caps survive a restart without a re-profiling storm). Skips
    /// classes already pinned.
    ///
    /// It is told which replayed samples were censored by an OOM
    /// (ADR-0033 §1: without it a restart would forget the OOM and drop straight
    /// to p75). Each peak is pushed as given, so a censored one should be the
    /// sample the live run learned ([`replayed_sample`]), not the raw reading.
    pub fn seed_censored(
        &self,
        class: &str,
        label: &str,
        (runner_peak, runner_oom): (Option<u64>, bool),
        (dind_peak, dind_oom): (Option<u64>, bool),
        rules: &Rules,
        budget: u64,
    ) {
        let Rules {
            margin,
            window,
            profiling_cap_mib: profiling_cap,
            escalation_frac,
            ..
        } = *rules;
        let defaults = Shares::profiling(rules);
        let mut classes = self.classes.lock().unwrap();
        let entry = classes
            .entry(class.to_string())
            .or_insert_with(|| ClassCap::profiling(label, defaults));
        if entry.pinned {
            return;
        }
        judge_p75(entry, (runner_peak, runner_oom), (dind_peak, dind_oom));
        judge_p90(entry, (runner_peak, runner_oom), (dind_peak, dind_oom));
        if let Some(r) = runner_peak {
            push_sample(
                &mut entry.peaks_runner,
                &mut entry.censored_runner,
                r,
                runner_oom,
                window,
            );
        }
        if let Some(d) = dind_peak {
            push_sample(
                &mut entry.peaks_dind,
                &mut entry.censored_dind,
                d,
                dind_oom,
                window,
            );
        }
        if entry.peaks_runner.is_empty() && entry.peaks_dind.is_empty() {
            return; // nothing replayed for either container — stay Profiling
        }
        // Through the same guard a live run gets: replayed history must not be able
        // to seed a cap the escalation guard would never grant. Seeding runs before
        // the first budget probe, so the escalation branch is usually inert here
        // (`budget == 0`) and the ceiling clamp is what bounds the replay; the
        // first measured budget then re-evaluates every class ([`Self::relearn_all`]).
        relearn(
            entry,
            margin,
            window,
            profiling_cap,
            budget,
            escalation_frac,
        );
    }

    /// Re-run every learned class's window through [`apply_want`] against the
    /// budget now in force. Called once, when the budget is first measured: the
    /// startup replay ran with none, so it could neither grow an OOM-proven cap
    /// past the profiling ceiling (ADR-0053) nor judge the escalation threshold,
    /// and without this the first live run of every such class would be killed
    /// again at the ceiling before it learned anything.
    pub fn relearn_all(&self, rules: &Rules, budget: u64) {
        let Rules {
            margin,
            window,
            profiling_cap_mib: profiling_cap,
            escalation_frac,
            ..
        } = *rules;
        for entry in self.classes.lock().unwrap().values_mut() {
            if entry.pinned || (entry.peaks_runner.is_empty() && entry.peaks_dind.is_empty()) {
                continue;
            }
            relearn(
                entry,
                margin,
                window,
                profiling_cap,
                budget,
                escalation_frac,
            );
        }
    }

    /// Seed a class's CPU windows from one replayed outcome (startup only), through
    /// the same censoring rule a live run gets — so a sample that was throttled at
    /// its quota replays as "at least this much" rather than as the peak the quota
    /// forced. Skips classes whose CPU is pinned; memory pinning does not matter.
    ///
    /// `applied_runner_mcpu` is the runner quota the run recorded (`0` = none).
    /// dind is never under a quota, so its samples are never censored.
    pub fn seed_cpu(
        &self,
        class: &str,
        label: &str,
        runner: Option<CpuUsage>,
        applied_runner_mcpu: u64,
        dind: Option<CpuUsage>,
        rules: &Rules,
    ) {
        let Rules {
            margin,
            window,
            cpu,
            ..
        } = *rules;
        let defaults = Shares::profiling(rules);
        let mut classes = self.classes.lock().unwrap();
        let entry = classes
            .entry(class.to_string())
            .or_insert_with(|| ClassCap::profiling(label, defaults));
        if entry.cpu_pinned {
            return;
        }
        let runner = cpu_sample(runner, applied_runner_mcpu, entry.runner_mcpu);
        let dind = cpu_sample(dind, 0, entry.dind_mcpu);
        // Warnings are for live runs; a replay only restores the state they left.
        learn_cpu(entry, runner, dind, window, margin, cpu_ceiling(&cpu));
    }

    /// Take a new margin: the would-be p75 reservations move with it at once, the
    /// caps with each class's next run.
    pub fn refresh_shadows(&self, rules: &Rules) {
        for entry in self.classes.lock().unwrap().values_mut() {
            refresh_shadow(entry, rules.margin, rules.window);
        }
    }

    /// Every class, for the dashboard.
    pub fn views(&self) -> ClassViews {
        let (mut classes, mut oom_held): (Vec<ClassCapView>, Vec<OomHeldView>) = {
            let all = self.classes.lock().unwrap();
            let held = all
                .iter()
                .filter_map(|(k, c)| oom_held_view(k, c))
                .collect();
            (
                all.iter().map(|(key, c)| class_view(key, c)).collect(),
                held,
            )
        };
        oom_held.sort_by(|a, b| b.ooms.cmp(&a.ooms).then_with(|| a.label.cmp(&b.label)));
        classes.sort_by_key(|c| std::cmp::Reverse(c.reservation()));
        ClassViews { classes, oom_held }
    }
}

/// The runner `--cpus` quota (cores) for a CPU share of `mcpu`.
///
/// None unless CPU admission is on. Never above the VM's core count: Docker
/// refuses to start a container whose `--cpus` exceeds it, which would turn a
/// pin or a profiling share larger than a small VM into an infra error on every
/// launch. With the core count unknown there is nothing to bound it by, so no
/// quota is applied at all — fail open, like both CPU gates.
fn runner_quota(cpu: &CpuConfig, ncpu: u64, mcpu: u64) -> f64 {
    if !cpu.mode.enabled() || ncpu == 0 {
        return 0.0;
    }
    cores(mcpu.min(ncpu.saturating_mul(1000)))
}

/// Write a class's freshly computed want into its caps. Returns the warning to
/// surface when the want exceeds the escalation threshold.
///
/// A container with no OOM in its window is held at the profiling ceiling. The
/// ceiling is a **clamp, never a floor**: each container gets
/// `min(want, ceiling)`, so holding a class back can only ever *lower* its
/// reservation. Assigning the ceiling to both containers instead — the original
/// behavior — inflated the very classes the guard flagged. With a 4096 MiB
/// ceiling and a 12288 MiB budget, say, a dind that had never exceeded about
/// 600 MiB across a thousand runs was handed the whole ceiling, so a flagged
/// class reserved 8192 MiB: more than the want that tripped the guard (7168 MiB,
/// say), enough that only one such job could hold the pool at a time, and every
/// other claim parked behind it.
///
/// A container whose window holds an OOM (a censored sample), or a measured peak
/// above the profiling ceiling, has shown it needs more than the ceiling gives,
/// so the ceiling cannot be its limit: held
/// there, it is killed on every run (ADR-0053). Its ceiling is the escalation
/// threshold instead, less the other container's cap, so the class's whole
/// reservation stays within the threshold; it never drops below the profiling
/// ceiling. Past the threshold the class is held and `Warned`, and
/// [`ClassCap::oom_held`] puts it to the owner. With no budget measured yet there
/// is no threshold to grow to, so the profiling ceiling holds until there is one
/// ([`Learner::relearn_all`]).
fn apply_want(
    entry: &mut ClassCap,
    want_runner: u64,
    want_dind: u64,
    profiling_cap: u64,
    budget: u64,
    escalation_frac: f64,
) -> Option<String> {
    let threshold = (budget as f64 * escalation_frac) as u64;
    // Proof the ceiling is too low: an OOM in the window, or a measured peak above
    // the ceiling — reachable only under a cap already grown past it. Without the
    // second, a grown cap would fall back to the ceiling once its OOMs aged out of
    // the window, and the class would OOM again once per window, forever. A want
    // above the ceiling built from peaks *below* it is neither, and still clamps.
    let proven = |peaks: &VecDeque<u64>, censored: &VecDeque<bool>| {
        censored.iter().any(|c| *c) || peaks.iter().any(|p| *p > profiling_cap)
    };
    let oom_runner = proven(&entry.peaks_runner, &entry.censored_runner);
    let oom_dind = proven(&entry.peaks_dind, &entry.censored_dind);
    // An OOM-proven container grows into `room`, never below the profiling clamp.
    let grow = |want: u64, room: u64| want.min(room.max(profiling_cap)).max(MIN_CAP_MIB);
    let mut runner = want_runner.min(profiling_cap).max(MIN_CAP_MIB);
    let mut dind = want_dind.min(profiling_cap).max(MIN_CAP_MIB);
    if budget > 0 {
        match (oom_runner, oom_dind) {
            (true, false) => runner = grow(want_runner, threshold.saturating_sub(dind)),
            (false, true) => dind = grow(want_dind, threshold.saturating_sub(runner)),
            (true, true) => {
                // Both proven: the threshold is shared in proportion to the wants.
                let sum = want_runner + want_dind;
                let share = if sum <= threshold {
                    want_runner
                } else {
                    (u128::from(threshold) * u128::from(want_runner) / u128::from(sum.max(1)))
                        as u64
                };
                runner = grow(want_runner, share);
                dind = grow(want_dind, threshold.saturating_sub(runner));
            }
            (false, false) => {}
        }
    }
    // A container killed below the profiling ceiling runs its next runs at the
    // ceiling, as a new class would, until one of them measures what it needs.
    if reprofiles(&entry.peaks_runner, &entry.censored_runner) {
        runner = runner.max(profiling_cap);
    }
    if reprofiles(&entry.peaks_dind, &entry.censored_dind) {
        dind = dind.max(profiling_cap);
    }
    entry.runner_mib = runner;
    entry.dind_mib = dind;
    entry.oom_held = false;
    if budget > 0 && want_runner + want_dind > threshold {
        entry.status = CapStatus::Warned;
        // A proven container held below what it has shown it needs: the job keeps
        // failing until the owner pins it higher or makes it lighter. Whether to
        // ask the owner is `oom_held_view`'s call, on recent OOMs only.
        if (oom_runner && runner < want_runner) || (oom_dind && dind < want_dind) {
            entry.oom_held = true;
            entry.held_pin = held_pin(
                (runner, dind),
                (oom_runner, oom_dind),
                (want_runner, want_dind),
                budget,
            );
            return Some(format!(
                "{}: outgrew the profiling ceiling (OOM-killed, or peaked past it) and wants {} MiB, more than {:.0}% of budget ({threshold} MiB) — held at {} MiB (runner {} + dind {}); pin it higher or make the job lighter",
                entry.label,
                want_runner + want_dind,
                escalation_frac * 100.0,
                runner + dind,
                runner,
                dind,
            ));
        }
        return Some(format!(
            "{}: learned reservation {} MiB exceeds {:.0}% of budget ({threshold} MiB) — held at {} MiB (runner {} + dind {}), pin to allow",
            entry.label,
            want_runner + want_dind,
            escalation_frac * 100.0,
            runner + dind,
            runner,
            dind,
        ));
    }
    entry.status = CapStatus::Learned;
    None
}

/// Whether a container's last OOM is still unexplained, so it should be profiled
/// again at the ceiling rather than climb towards its need one OOM at a time.
///
/// The OOM must be among the container's last [`RECENT_OOM_RUNS`] samples, and no
/// run since may have measured a peak above the cap it was killed at (its
/// censored sample is that cap × [`OOM_BUMP`]). Such a peak is the measurement
/// the profiling run exists to take: the window then holds it, and the cap is
/// learned from it again. A window of small peaks says nothing about the run that
/// was killed: a job whose earlier runs skipped their heavy steps learns a cap
/// near the floor, and bumping that by a factor per OOM cost one failed run per
/// step of the climb.
fn reprofiles(peaks: &VecDeque<u64>, censored: &VecDeque<bool>) -> bool {
    let mut since = 0u64;
    let newest_first = peaks.iter().rev().zip(censored.iter().rev());
    for (peak, oom) in newest_first.take(RECENT_OOM_RUNS) {
        if *oom {
            return since as f64 * OOM_BUMP <= *peak as f64;
        }
        since = since.max(*peak);
    }
    false
}

/// Recompute a class's caps from its windows as they stand, outside a live run
/// (startup replay, the first measured budget). A container with no samples keeps
/// its current cap — the profiling default — rather than collapsing to the MIN
/// floor. The warning is not pushed: the next live run says it again if it holds.
fn relearn(
    entry: &mut ClassCap,
    margin: f64,
    window: usize,
    profiling_cap: u64,
    budget: u64,
    escalation_frac: f64,
) {
    let want_runner = if entry.peaks_runner.is_empty() {
        entry.runner_mib
    } else {
        cap_from(&entry.peaks_runner, margin)
    };
    let want_dind = if entry.peaks_dind.is_empty() {
        entry.dind_mib
    } else {
        cap_from(&entry.peaks_dind, margin)
    };
    // A class that ran without a daemon holds no dind cap (see `record_run`).
    let no_dind = entry.dind_mib == 0;
    apply_want(
        entry,
        want_runner,
        want_dind,
        profiling_cap,
        budget,
        escalation_frac,
    );
    if no_dind {
        entry.dind_mib = 0;
    }
    refresh_shadow(entry, margin, window);
}

/// One class as the dashboard and `/api/state` show it.
fn class_view(key: &str, c: &ClassCap) -> ClassCapView {
    ClassCapView {
        key: key.to_string(),
        label: c.label.clone(),
        runner_mib: c.runner_mib,
        dind_mib: c.dind_mib,
        status: c.status,
        pinned: c.pinned,
        samples: c.peaks_runner.len().max(c.peaks_dind.len()),
        runner_mcpu: c.runner_mcpu,
        dind_mcpu: c.dind_mcpu,
        cpu_status: c.cpu_status,
        cpu_pinned: c.cpu_pinned,
        reserve_p75_runner_mib: c.shadow_runner_mib,
        reserve_p75_dind_mib: c.shadow_dind_mib,
        reserve_p75_mib: c.shadow_runner_mib + c.shadow_dind_mib,
        p75_runs: c.p75_runs,
        p75_trips: c.p75_trips,
        reserve_p90_runner_mib: c.shadow_p90_runner_mib,
        reserve_p90_dind_mib: c.shadow_p90_dind_mib,
        reserve_p90_mib: c.shadow_p90_runner_mib + c.shadow_p90_dind_mib,
        p90_runs: c.p90_runs,
        p90_trips: c.p90_trips,
        peaks_runner_mib: c.peaks_runner.iter().copied().collect(),
        peaks_dind_mib: c.peaks_dind.iter().copied().collect(),
        censored_runner: c.censored_runner.iter().copied().collect(),
        censored_dind: c.censored_dind.iter().copied().collect(),
    }
}

/// The caps a pin needs to stop a held class's OOMs: each proven container at
/// its want, the other at its cap — but never more than the whole budget, which
/// no pin can be admitted past. A want past the budget is the job to make lighter.
fn held_pin(caps: (u64, u64), proven: (bool, bool), wants: (u64, u64), budget: u64) -> (u64, u64) {
    let (runner, dind) = caps;
    let mut pin_runner = if proven.0 {
        wants.0.max(runner)
    } else {
        runner
    };
    let mut pin_dind = if proven.1 { wants.1.max(dind) } else { dind };
    if pin_runner + pin_dind > budget {
        match proven {
            // Both proven: the budget is shared in proportion to the wants, as the
            // threshold is in `apply_want`.
            (true, true) => {
                let share = u128::from(budget) * u128::from(pin_runner)
                    / u128::from((pin_runner + pin_dind).max(1));
                pin_runner = (share as u64).max(runner);
                pin_dind = budget.saturating_sub(pin_runner).max(dind);
            }
            (true, false) => pin_runner = budget.saturating_sub(pin_dind).max(runner),
            (false, true) => pin_dind = budget.saturating_sub(pin_runner).max(dind),
            (false, false) => {}
        }
    }
    (pin_runner, pin_dind)
}

/// The owner's attention item for a class held at the escalation threshold with
/// an OOM among its last [`RECENT_OOM_RUNS`] runs (ADR-0053). It names the
/// container that is held below its want, which is the one being killed. An
/// older OOM still in the window keeps the cap up, but asks nothing of anyone.
fn oom_held_view(key: &str, c: &ClassCap) -> Option<OomHeldView> {
    if !c.oom_held || c.pinned {
        return None;
    }
    let dind_held = c.held_pin.1 > c.dind_mib && c.held_pin.0 <= c.runner_mib;
    let (container, censored, cap_mib) = if dind_held {
        ("dind", &c.censored_dind, c.dind_mib)
    } else {
        ("runner", &c.censored_runner, c.runner_mib)
    };
    if !censored.iter().rev().take(RECENT_OOM_RUNS).any(|o| *o) {
        return None;
    }
    Some(OomHeldView {
        key: key.to_string(),
        label: c.label.clone(),
        container,
        cap_mib,
        reservation_mib: c.runner_mib + c.dind_mib,
        pin_runner_mib: c.held_pin.0,
        pin_dind_mib: c.held_pin.1,
        ooms: censored.iter().filter(|o| **o).count(),
        runs: censored.len(),
    })
}

/// The CPU half of a pin (see [`Learner::pin`]): a set runner `cpus` pins the
/// runner share (floored) and, when set too, dind's; a zero runner `cpus` pins
/// nothing and leaves the CPU side exactly as it was.
fn pin_cpu(entry: &mut ClassCap, limits: &Limits) {
    if limits.runner.cpus > 0.0 {
        entry.runner_mcpu = docker::mcpu(limits.runner.cpus).max(MIN_RUNNER_MCPU);
        if limits.dind.cpus > 0.0 {
            entry.dind_mcpu = docker::mcpu(limits.dind.cpus);
        }
        entry.cpu_pinned = true;
        entry.cpu_status = CapStatus::Pinned;
    }
}

/// The CPU sample to record for one container, or `None` when its CPU was never
/// read.
///
/// A container that ran under a quota and was throttled in at least
/// [`THROTTLE_CENSOR`] of its periods hit that quota, so its measured peak is the
/// quota's doing, not the job's want: the sample is censored to
/// `max(peak, quota × CPU_BUMP)` so the share grows past it — the CPU analogue of
/// an OOM. The quota censored at is the larger of the class's share and the quota
/// the container actually ran under, which cohort sizing can raise (as memory does
/// with `applied_runner_mib`). With no quota there is nothing to have hit, so the
/// peak stands whatever the throttle counter says.
fn cpu_sample(usage: Option<CpuUsage>, applied_mcpu: u64, share_mcpu: u64) -> Option<u64> {
    let usage = usage?;
    if applied_mcpu > 0 && usage.throttled_ratio >= THROTTLE_CENSOR {
        let quota = share_mcpu.max(applied_mcpu);
        Some(usage.peak_mcpu.max((quota as f64 * CPU_BUMP) as u64))
    } else {
        Some(usage.peak_mcpu)
    }
}

/// Push a run's CPU samples and re-derive the class's shares: rolling max ×
/// `margin`, clamped to `[floor, ceiling]` per container.
///
/// A container with no samples keeps its current share — no reading is not a
/// reading of zero — and a class with none for either keeps its status too. A want
/// above `ceiling` is held at it and marks the class `warned`; the returned message
/// says what was held, for the caller to surface.
fn learn_cpu(
    entry: &mut ClassCap,
    runner: Option<u64>,
    dind: Option<u64>,
    window: usize,
    margin: f64,
    ceiling: u64,
) -> Option<String> {
    if let Some(s) = runner {
        push(&mut entry.cpu_peaks_runner, s, window);
    }
    if let Some(s) = dind {
        push(&mut entry.cpu_peaks_dind, s, window);
    }
    if entry.cpu_peaks_runner.is_empty() && entry.cpu_peaks_dind.is_empty() {
        return None; // never measured — stay at the profiling shares
    }
    let mut held = Vec::new();
    if !entry.cpu_peaks_runner.is_empty() {
        let want = cap_from(&entry.cpu_peaks_runner, margin);
        entry.runner_mcpu = want.min(ceiling).max(MIN_RUNNER_MCPU);
        if want > ceiling {
            held.push(format!(
                "runner wants {} cores, held at {}",
                fmt_cores(want),
                fmt_cores(entry.runner_mcpu)
            ));
        }
    }
    if !entry.cpu_peaks_dind.is_empty() {
        let want = cap_from(&entry.cpu_peaks_dind, margin);
        entry.dind_mcpu = want.min(ceiling).max(MIN_DIND_MCPU);
        if want > ceiling {
            held.push(format!(
                "dind wants {} cores, held at {}",
                fmt_cores(want),
                fmt_cores(entry.dind_mcpu)
            ));
        }
    }
    if held.is_empty() {
        entry.cpu_status = CapStatus::Learned;
        return None;
    }
    entry.cpu_status = CapStatus::Warned;
    Some(format!(
        "{}: {} — pin to allow",
        entry.label,
        held.join("; ")
    ))
}

/// The most a learned CPU share may grow to without a pin, and the runner share of
/// a class not yet measured: `profiling_cpus`, never below the runner floor.
fn cpu_ceiling(cpu: &CpuConfig) -> u64 {
    docker::mcpu(cpu.profiling_cpus).max(MIN_RUNNER_MCPU)
}

/// Millicores as a Docker `--cpus` value.
fn cores(mcpu: u64) -> f64 {
    mcpu as f64 / 1000.0
}

/// Zero the dind ceiling when the profile was granted no daemon, leaving the
/// runner's untouched. A zero `--memory` emits no flag, which is right in both
/// readings: nothing to cap, because nothing to run.
fn without_dind(mut limits: Limits, dind: bool) -> Limits {
    if !dind {
        limits.dind.memory_mib = 0;
    }
    limits
}

/// Build the [`Limits`] a job launches with: both memory caps, and the runner's
/// `--cpus` quota (`0.0` = none). dind never gets a quota — its CPU share is
/// reserved, not enforced (ADR-0019).
pub(crate) fn container_limits(runner_mib: u64, dind_mib: u64, runner_cpus: f64) -> Limits {
    Limits {
        runner: ResourceLimits {
            cpus: runner_cpus,
            memory_mib: runner_mib,
        },
        dind: ResourceLimits {
            cpus: 0.0,
            memory_mib: dind_mib,
        },
    }
}

/// The sample to record for a container: its measured peak, or — on OOM — the cap
/// it was killed at (a censored "at least this much"), so the cap force-bumps.
fn sample_for(measured: Option<u64>, oom: bool, cap: u64) -> Option<u64> {
    if oom {
        Some(measured.unwrap_or(0).max((cap as f64 * OOM_BUMP) as u64))
    } else {
        measured
    }
}

/// The sample a replayed outcome line stands for: what [`sample_for`] learned
/// from the run when it ended. A censored line that records the limit its
/// container ran under is bumped from that limit, as the live run was. A line
/// without one, written before the limit was recorded, replays its raw peak: a
/// lower bound below the cap the job was killed at, so a restart that replayed
/// raw peaks undid each OOM's bump and the cap climbed by the margin alone.
pub fn replayed_sample(peak: Option<u64>, oom: bool, limit: Option<u64>) -> Option<u64> {
    match limit {
        Some(cap) if oom => sample_for(peak, true, cap),
        _ => peak,
    }
}

fn push(window: &mut VecDeque<u64>, sample: u64, cap: usize) {
    window.push_back(sample);
    while window.len() > cap.max(1) {
        window.pop_front();
    }
}

/// [`push`] a sample together with whether it was censored by an OOM, keeping
/// the two windows the same length.
fn push_sample(
    window: &mut VecDeque<u64>,
    censored: &mut VecDeque<bool>,
    sample: u64,
    oom: bool,
    cap: usize,
) {
    push(window, sample, cap);
    censored.push_back(oom);
    while censored.len() > window.len() {
        censored.pop_front();
    }
}

/// The 75th percentile of a window, by nearest rank: the smallest sample with at
/// least 75% of the window at or below it. `0` for an empty window.
fn p75(window: &VecDeque<u64>) -> u64 {
    nearest_rank(window, 3, 4)
}

/// The 90th percentile of a window, by nearest rank: the smallest sample with at
/// least 90% of the window at or below it. `0` for an empty window.
fn p90(window: &VecDeque<u64>) -> u64 {
    nearest_rank(window, 9, 10)
}

fn nearest_rank(window: &VecDeque<u64>, num: usize, den: usize) -> u64 {
    if window.is_empty() {
        return 0;
    }
    let mut sorted: Vec<u64> = window.iter().copied().collect();
    sorted.sort_unstable();
    let rank = (sorted.len() * num).div_ceil(den);
    sorted[rank.max(1) - 1]
}

/// ADR-0066 §1's fixed multiplier on the p90. A constant of its own: it does not
/// follow `margin`.
const P90_MARGIN: f64 = 1.1;

/// The reservation ADR-0066 §1 would debit for one container:
/// `min(cap, p90(window) × 1.1)`, equal to the cap in the same three cases as
/// [`p75_reservation`]. Measured only.
fn p90_reservation(
    window: &VecDeque<u64>,
    censored: &VecDeque<bool>,
    cap: u64,
    full: usize,
    pinned: bool,
) -> u64 {
    if pinned || window.len() < full.max(1) || censored.iter().any(|c| *c) {
        return cap;
    }
    cap.min((p90(window) as f64 * P90_MARGIN).ceil() as u64)
}

/// The reservation ADR-0033 §1 would debit for one container:
/// `min(cap, p75(window) × margin)`.
///
/// Equal to the cap whenever the window is not full (`full` samples), holds a
/// censored sample, or the class is pinned — the cases where a p75 means little or
/// the operator has spoken. Measured only in this step: admission debits the cap.
fn p75_reservation(
    window: &VecDeque<u64>,
    censored: &VecDeque<bool>,
    cap: u64,
    margin: f64,
    full: usize,
    pinned: bool,
) -> u64 {
    if pinned || window.len() < full.max(1) || censored.iter().any(|c| *c) {
        return cap;
    }
    cap.min((p75(window) as f64 * margin).ceil() as u64)
}

/// Recompute a class's stored would-be p75 reservations from its windows.
fn refresh_shadow(entry: &mut ClassCap, margin: f64, full: usize) {
    entry.shadow_runner_mib = p75_reservation(
        &entry.peaks_runner,
        &entry.censored_runner,
        entry.runner_mib,
        margin,
        full,
        entry.pinned,
    );
    entry.shadow_dind_mib = p75_reservation(
        &entry.peaks_dind,
        &entry.censored_dind,
        entry.dind_mib,
        margin,
        full,
        entry.pinned,
    );
    entry.shadow_p90_runner_mib = p90_reservation(
        &entry.peaks_runner,
        &entry.censored_runner,
        entry.runner_mib,
        full,
        entry.pinned,
    );
    entry.shadow_p90_dind_mib = p90_reservation(
        &entry.peaks_dind,
        &entry.censored_dind,
        entry.dind_mib,
        full,
        entry.pinned,
    );
}

/// Judge a finished run against the p75 reservation its class held before it
/// (rollout step 1: "how often it would have tripped"). A run counts only where a
/// p75 reservation was actually below the cap, since otherwise `"p75"` and `"max"`
/// debit the same and nothing could trip. It trips when a container with such a
/// reservation was OOM-killed or peaked above it.
fn judge_p75(entry: &mut ClassCap, runner: (Option<u64>, bool), dind: (Option<u64>, bool)) {
    let exceeds = |(peak, oom): (Option<u64>, bool), reserved: u64, cap: u64| {
        (reserved < cap).then(|| oom || peak.is_some_and(|p| p > reserved))
    };
    let verdicts = [
        exceeds(runner, entry.shadow_runner_mib, entry.runner_mib),
        exceeds(dind, entry.shadow_dind_mib, entry.dind_mib),
    ];
    if verdicts.iter().any(Option::is_some) {
        entry.p75_runs += 1;
        if verdicts.contains(&Some(true)) {
            entry.p75_trips += 1;
        }
    }
}

/// [`judge_p75`] for the p90 reservation (ADR-0066): the same rule, its own
/// counters.
fn judge_p90(entry: &mut ClassCap, runner: (Option<u64>, bool), dind: (Option<u64>, bool)) {
    let exceeds = |(peak, oom): (Option<u64>, bool), reserved: u64, cap: u64| {
        (reserved < cap).then(|| oom || peak.is_some_and(|p| p > reserved))
    };
    let verdicts = [
        exceeds(runner, entry.shadow_p90_runner_mib, entry.runner_mib),
        exceeds(dind, entry.shadow_p90_dind_mib, entry.dind_mib),
    ];
    if verdicts.iter().any(Option::is_some) {
        entry.p90_runs += 1;
        if verdicts.contains(&Some(true)) {
            entry.p90_trips += 1;
        }
    }
}

fn cap_from(window: &VecDeque<u64>, margin: f64) -> u64 {
    let peak = window.iter().copied().max().unwrap_or(0);
    (peak as f64 * margin).ceil() as u64
}

// --- dashboard views -------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ClassCapView {
    pub key: String,
    pub label: String,
    pub runner_mib: u64,
    pub dind_mib: u64,
    pub status: CapStatus,
    pub pinned: bool,
    pub samples: usize,
    /// CPU shares in millicores (ADR-0019) — shown in every CPU mode.
    pub runner_mcpu: u64,
    pub dind_mcpu: u64,
    pub cpu_status: CapStatus,
    pub cpu_pinned: bool,
    /// What ADR-0033's p75 reservation would debit for this class, per container
    /// and together (MiB): `min(cap, p75 × margin)`, equal to the cap until the
    /// window is full, while it holds an OOM sample, and while pinned. Measured
    /// only — admission still debits `runner_mib` + `dind_mib`.
    pub reserve_p75_runner_mib: u64,
    pub reserve_p75_dind_mib: u64,
    pub reserve_p75_mib: u64,
    /// Finished runs that had a p75 reservation below the cap to be judged
    /// against, and how many of them peaked above it (or were OOM-killed): how
    /// often `"p75"` would have tripped.
    pub p75_runs: u64,
    pub p75_trips: u64,
    /// What ADR-0066's p90 reservation would debit for this class: `min(cap,
    /// p90 × 1.1)`, equal to the cap in the cases the p75 figure is. Measured only.
    pub reserve_p90_runner_mib: u64,
    pub reserve_p90_dind_mib: u64,
    pub reserve_p90_mib: u64,
    /// The p75 counters' twins, judged against the p90 reservation.
    pub p90_runs: u64,
    pub p90_trips: u64,
    /// The windows of measured peaks the caps are learned from, oldest first
    /// (MiB), bounded by the learner's `window`; empty until the class has
    /// samples. The two are separate windows, not one per run: a run that left
    /// no dind sample adds to the runner's window only.
    pub peaks_runner_mib: Vec<u64>,
    pub peaks_dind_mib: Vec<u64>,
    /// Parallel to `peaks_runner_mib` / `peaks_dind_mib`: true where that
    /// sample was an OOM stand-in, not a measurement.
    pub censored_runner: Vec<bool>,
    pub censored_dind: Vec<bool>,
}

impl ClassCapView {
    fn reservation(&self) -> u64 {
        self.runner_mib + self.dind_mib
    }

    /// What a job of this class with both containers asks admission for: the cap
    /// and the p75 figure it may debit instead, and the CPU shares.
    pub(crate) fn reserves(&self) -> Reservation {
        Reservation {
            mib: self.reservation(),
            mcpu: self.runner_mcpu + self.dind_mcpu,
            shadow_mib: self.reserve_p75_mib,
            shadow_p90_mib: self.reserve_p90_mib,
            disk_mib: DISK_CHARGE_MIB,
        }
    }
}

/// A class faber stopped growing (ADR-0053): it was OOM-killed among its last few
/// runs, and the cap it has shown it needs is past the escalation threshold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OomHeldView {
    pub key: String,
    pub label: String,
    /// The container that was killed: `"runner"` or `"dind"`.
    pub container: &'static str,
    /// That container's cap now, held at the threshold (MiB).
    pub cap_mib: u64,
    /// The class's whole reservation, runner + dind (MiB).
    pub reservation_mib: u64,
    /// The caps a pin needs to stop the OOMs (MiB): each killed container at
    /// what it has shown it wants, the other at its cap. The popover's Pin.
    pub pin_runner_mib: u64,
    pub pin_dind_mib: u64,
    /// OOMs of that container in the class's window, and the runs in it.
    pub ooms: usize,
    pub runs: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CpuMode;
    use crate::docker::MemEvents;
    use crate::limiter::tests::{
        cfg, cfg_cpu, cpu_report, host_killed_runner, pinned, report, usage,
    };

    /// A learner with the values the limiter would hand it. Its methods carry the
    /// limiter's names, so a test of learning reads the same on either side.
    struct Bench {
        learner: Learner,
        rules: Rules,
        /// `0` until [`Self::measure`], as before the first probe.
        budget_mib: u64,
        ncpu: u64,
    }

    impl Bench {
        fn new(cfg: AutoLimitConfig, pinned: &HashMap<String, Limits>) -> Self {
            let rules = Rules::of(&cfg);
            Self {
                learner: Learner::new(&rules, pinned),
                rules,
                budget_mib: 0,
                ncpu: 0,
            }
        }

        /// The first measured budget, which re-evaluates every class.
        fn measure(&mut self, budget_mib: u64) {
            self.budget_mib = budget_mib;
            self.learner.relearn_all(&self.rules, budget_mib);
        }

        fn limits_for(&self, class: &str, dind: bool) -> (Limits, bool) {
            self.learner.limits_for(class, dind, &self.rules, self.ncpu)
        }

        fn reservation_for(&self, class: &str, dind: bool) -> Reservation {
            self.learner.reservation_for(class, dind, &self.rules)
        }

        fn known_mcpu_for(&self, class: &str, dind: bool) -> u64 {
            self.learner.known_mcpu_for(class, dind)
        }

        fn sizing_for(&self, class: &str, cohort: &[String], dind: bool) -> Sizing {
            self.learner
                .sizing_for(class, cohort, dind, &self.rules, self.ncpu)
        }

        fn record_run(&self, class: &str, label: &str, report: &RunReport) -> Outcome {
            self.learner
                .record_run(class, label, report, &self.rules, self.budget_mib)
        }

        fn seed(&self, class: &str, label: &str, runner: Option<u64>, dind: Option<u64>) {
            self.seed_censored(class, label, (runner, false), (dind, false));
        }

        fn seed_censored(
            &self,
            class: &str,
            label: &str,
            runner: (Option<u64>, bool),
            dind: (Option<u64>, bool),
        ) {
            self.learner
                .seed_censored(class, label, runner, dind, &self.rules, self.budget_mib);
        }

        fn seed_cpu(
            &self,
            class: &str,
            label: &str,
            runner: Option<CpuUsage>,
            applied_runner_mcpu: u64,
            dind: Option<CpuUsage>,
        ) {
            self.learner
                .seed_cpu(class, label, runner, applied_runner_mcpu, dind, &self.rules);
        }

        fn pin(&self, class: &str, limits: Limits) -> Outcome {
            self.learner.pin(class, limits, &self.rules)
        }

        fn unpin(&self, class: &str) {
            self.learner.unpin(class, &self.rules);
        }

        fn pinned_caps(&self) -> HashMap<String, Limits> {
            self.learner.pinned_caps()
        }

        fn views(&self) -> ClassViews {
            self.learner.views()
        }
    }

    /// A learner under a measured budget of `budget_mib`, its threshold half.
    fn budgeted(c: AutoLimitConfig, budget_mib: u64) -> Bench {
        let mut lim = Bench::new(c, &HashMap::new());
        lim.measure(budget_mib);
        lim
    }

    /// A learner with memory to spare, on a VM of `ncpu` cores.
    fn cpu_bench(mode: CpuMode, ncpu: u64) -> Bench {
        let mut lim = budgeted(cfg_cpu(mode), 40_960 - 2048);
        lim.ncpu = ncpu;
        lim
    }

    fn class_view(lim: &Bench, key: &str) -> ClassCapView {
        lim.views()
            .classes
            .into_iter()
            .find(|c| c.key == key)
            .expect("class is known")
    }

    #[test]
    fn unknown_class_reserves_the_profiling_ceiling() {
        let lim = Bench::new(cfg(), &HashMap::new());
        // 2 × 4096 profiling ceiling.
        assert_eq!(lim.reservation_for("repo::1::build", true).mib, 8192);
        let (_, profiling) = lim.limits_for("repo::1::build", true);
        assert!(profiling);
    }

    // --- a profile granted no daemon (issue #43) ---------------------------

    #[test]
    fn a_class_without_a_daemon_pays_for_one_container() {
        // Without this the ledger holds the whole profiling ceiling against a
        // container faber never starts — and holds it forever, because no dind
        // sample is ever taken for such a class and the learner only lowers a cap
        // on evidence.
        let lim = Bench::new(cfg(), &HashMap::new());
        assert_eq!(lim.reservation_for("repo::1::build", true).mib, 8192);
        assert_eq!(lim.reservation_for("repo::1::build", false).mib, 4096);
        let (limits, _) = lim.limits_for("repo::1::build", false);
        assert_eq!(limits.runner.memory_mib, 4096);
        // Zero emits no `--memory` flag at all, which is the right shape for a
        // container that does not exist.
        assert_eq!(limits.dind.memory_mib, 0);
    }

    #[test]
    fn a_cohort_without_daemons_cannot_inflate_a_dind_ceiling() {
        // The cohort is one profile's queue, so every class in it shares a grant.
        // A heavy peer may still raise the *runner* ceiling — that is the whole
        // point of cohort sizing — but there is no dind for it to raise.
        let lim = budgeted(cfg(), 18432);
        lim.record_run("repo::1::light", "repo · ci · light", &report(300, 200));
        lim.record_run("repo::1::heavy", "repo · ci · heavy", &report(2000, 1500));
        let cohort = vec!["repo::1::light".to_string(), "repo::1::heavy".to_string()];
        let sizing = lim.sizing_for("repo::1::light", &cohort, false);
        assert_eq!(sizing.limits.runner.memory_mib, 3000, "2000 × 1.5");
        assert_eq!(sizing.limits.dind.memory_mib, 0);
        // Charged for its own runner alone (300 × 1.5), not for the peer's.
        assert_eq!(sizing.reservation.mib, 450);
    }

    #[test]
    fn a_run_without_a_daemon_learns_a_zero_dind_cap() {
        // The panel is the one place an operator reasons about the budget from, so
        // a cap for a container that does not exist is a lie there even once it
        // stops deciding anything. `MIN_CAP_MIB` would otherwise floor it at 256.
        let lim = budgeted(cfg(), 18432);
        lim.record_run(
            "repo::1::build",
            "repo · ci · build",
            &RunReport {
                job_ok: true,
                runner_peak_mib: Some(1000),
                dind_peak_mib: None,
                dind: Some(false),
                ..Default::default()
            },
        );
        let view = lim.views();
        let entry = view
            .classes
            .iter()
            .find(|c| c.key == "repo::1::build")
            .unwrap();
        assert_eq!(entry.runner_mib, 1500, "1000 × 1.5");
        assert_eq!(entry.dind_mib, 0);
    }

    #[test]
    fn a_report_that_never_reached_a_container_does_not_zero_a_dind_cap() {
        // `dind: None` is "no job ran", not "no daemon" — a claim reclaimed
        // mid-ramp reports zero ceilings too, and reading that as a denial would
        // wipe a real learned cap on the next reclaim.
        let lim = budgeted(cfg(), 18432);
        lim.record_run("repo::1::build", "repo · ci · build", &report(1000, 400));
        lim.record_run(
            "repo::1::build",
            "repo · ci · build",
            &RunReport {
                reclaimed: true,
                ..Default::default()
            },
        );
        let view = lim.views();
        let entry = view
            .classes
            .iter()
            .find(|c| c.key == "repo::1::build")
            .unwrap();
        assert_eq!(entry.dind_mib, 600, "400 × 1.5, untouched");
    }

    #[test]
    fn learns_cap_from_peak_times_margin() {
        let lim = budgeted(cfg(), 18432);
        lim.record_run("repo::1::build", "repo · ci · build", &report(1000, 400));
        // 1000 × 1.5 = 1500, 400 × 1.5 = 600.
        assert_eq!(lim.reservation_for("repo::1::build", true).mib, 2100);
        let (_, profiling) = lim.limits_for("repo::1::build", true);
        assert!(!profiling);
    }

    #[test]
    fn rolling_max_lowers_slowly() {
        let lim = budgeted(cfg(), 18432);
        let k = "repo::1::build";
        lim.record_run(k, "l", &report(2000, 100)); // high
        lim.record_run(k, "l", &report(100, 100)); // window still holds 2000
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 3000); // 2000×1.5
                                                                       // window=3; push two more lows to age the 2000 out.
        lim.record_run(k, "l", &report(100, 100));
        lim.record_run(k, "l", &report(100, 100));
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 256); // 100×1.5=150 → MIN floor
    }

    #[test]
    fn oom_force_bumps_the_cap() {
        let lim = budgeted(cfg(), 18432);
        let k = "repo::1::build";
        lim.record_run(k, "l", &report(1000, 400)); // runner cap → 1500
        let oom = RunReport {
            job_ok: false,
            oom_runner: true,
            runner_peak_mib: Some(1500),
            dind_peak_mib: Some(400),
            ..Default::default()
        };
        lim.record_run(k, "l", &oom);
        // Censored sample = cap × OOM_BUMP = 2250 → ×margin 1.5 = 3375.
        assert!(lim.limits_for(k, true).0.runner.memory_mib >= 3375);
    }

    #[test]
    fn escalation_clamps_to_ceiling_without_inflating_the_other_container() {
        // The live regression: a runner that genuinely wants more than the ceiling
        // is clamped to it, while a dind that wants almost nothing keeps its small
        // cap. The old guard assigned the ceiling to *both*, so this class reserved
        // 2 × ceiling and starved the pool. The peak stays under the ceiling, as a
        // capped run's must: a peak above it is proof the ceiling is too low
        // (ADR-0053), and grows the cap instead.
        let lim = budgeted(cfg(), 8192); // budget 8192, threshold 4096
        let k = "repo::1::visual";
        lim.record_run(k, "visual", &report(4000, 40)); // want 6000 + 60 > threshold
        let (limits, _) = lim.limits_for(k, true);
        assert_eq!(limits.runner.memory_mib, 4096); // clamped to the ceiling
        assert_eq!(limits.dind.memory_mib, 256); // 60 → MIN floor, NOT the ceiling
        assert_eq!(lim.reservation_for(k, true).mib, 4352);
        assert_eq!(lim.views().classes[0].status, CapStatus::Warned);
    }

    #[test]
    fn escalation_never_raises_the_reservation_it_refused() {
        // Property the old code violated: whatever the guard grants must never
        // exceed what it refused. Observed live: the grant came out larger than the
        // want it had refused.
        let lim = budgeted(cfg(), 20480); // budget 20480, threshold 10240
        for (i, (runner, dind)) in [(7000u64, 30u64), (9000, 300), (6900, 100)]
            .into_iter()
            .enumerate()
        {
            let k = format!("repo::1::c{i}");
            lim.record_run(&k, &k, &report(runner, dind));
            let want = (runner as f64 * 1.5).ceil() as u64 + (dind as f64 * 1.5).ceil() as u64;
            assert!(
                lim.reservation_for(&k, true).mib <= want,
                "class {k}: granted {} MiB for a want of {want} MiB",
                lim.reservation_for(&k, true).mib
            );
        }
    }

    #[test]
    fn seed_clamps_replayed_history_to_the_ceiling() {
        // Replay runs before the first budget probe, so the escalation branch is
        // inert — the ceiling clamp is the only bound, and it must apply. The old
        // `seed` wrote peak × margin straight through, so a restart could seed a cap
        // (13500 MiB here) that no live run would ever have been granted.
        let lim = Bench::new(cfg(), &HashMap::new());
        assert_eq!(lim.budget_mib, 0, "budget unprimed");
        lim.seed("repo::1::visual", "visual", Some(9000), Some(40));
        let (limits, _) = lim.limits_for("repo::1::visual", true);
        assert_eq!(limits.runner.memory_mib, 4096); // clamped, not 13500
        assert_eq!(limits.dind.memory_mib, 256);
    }

    #[test]
    fn seed_keeps_the_profiling_default_for_an_unsampled_container() {
        // Only a runner peak replayed: dind must keep its profiling default rather
        // than collapse to the MIN floor (which would OOM dind on ordinary startup).
        let lim = Bench::new(cfg(), &HashMap::new());
        lim.seed("repo::1::build", "build", Some(1000), None);
        let (limits, _) = lim.limits_for("repo::1::build", true);
        assert_eq!(limits.runner.memory_mib, 1500);
        assert_eq!(limits.dind.memory_mib, 4096);
    }

    #[test]
    fn seed_without_samples_stays_profiling() {
        let lim = Bench::new(cfg(), &HashMap::new());
        lim.seed("repo::1::build", "build", None, None);
        assert_eq!(lim.views().classes[0].status, CapStatus::Profiling);
        assert_eq!(lim.reservation_for("repo::1::build", true).mib, 8192);
    }

    // --- cohort sizing (issue #13) ----------------------------------------
    //
    // A JIT runner is not job-pinned: GitHub hands the freshly-registered runner
    // whichever queued job it likes, so the container must fit the heaviest class
    // it could be given, not the one it was minted for.

    /// A learned cohort, so every class below is `Learned` rather than profiling.
    fn learned(lim: &Bench, key: &str, runner: u64, dind: u64) {
        lim.record_run(key, key, &report(runner, dind));
    }

    #[test]
    fn cohort_ceiling_covers_the_heaviest_queued_peer() {
        // The live failure: a light class was minted while a heavy one sat queued,
        // GitHub gave the heavy job to the light runner, and the kernel killed it.
        let lim = budgeted(cfg(), 38912);
        learned(&lim, "repo::1::warm", 200, 100); // → 300 / 256
        learned(&lim, "repo::1::e2e", 2600, 400); // → 3900 / 600

        let cohort = vec!["repo::1::warm".to_string(), "repo::1::e2e".to_string()];
        let s = lim.sizing_for("repo::1::warm", &cohort, true);
        assert_eq!(
            s.limits.runner.memory_mib, 3900,
            "capped for the heavy peer"
        );
        assert_eq!(s.limits.dind.memory_mib, 600);
        // ...but the ledger still debits only our own class: reserving the ceiling
        // per runner would count the one heavy job once per cohort member.
        assert_eq!(s.reservation.mib, 556); // 300 + 256
        assert_eq!(s.raised_by.as_deref(), Some("repo::1::e2e"));
    }

    #[test]
    fn cohort_never_shrinks_a_class_below_its_own_cap() {
        // The heavy class itself must keep its own (larger) cap when the cohort is
        // otherwise light — the ceiling is a max, never an average or a swap.
        let lim = budgeted(cfg(), 38912);
        learned(&lim, "repo::1::lint", 200, 100);
        learned(&lim, "repo::1::e2e", 2600, 400);

        let cohort = vec!["repo::1::lint".to_string(), "repo::1::e2e".to_string()];
        let s = lim.sizing_for("repo::1::e2e", &cohort, true);
        assert_eq!(s.limits.runner.memory_mib, 3900);
        assert_eq!(s.limits.dind.memory_mib, 600);
        assert_eq!(s.reservation.mib, 4500);
        assert!(s.raised_by.is_none(), "nobody raised us");
    }

    #[test]
    fn cohort_sizes_the_two_containers_independently() {
        // The dind OOM signature in the issue (`unexpected EOF` on an image pull) is
        // its own failure: a heavy-dind peer must lift dind without dragging the
        // runner up with it, and vice versa.
        let lim = budgeted(cfg(), 38912);
        learned(&lim, "repo::1::a", 200, 100); // 300 / 256
        learned(&lim, "repo::1::big_runner", 2000, 100); // 3000 / 256
        learned(&lim, "repo::1::big_dind", 200, 1400); // 300 / 2100

        let cohort = vec![
            "repo::1::a".to_string(),
            "repo::1::big_runner".to_string(),
            "repo::1::big_dind".to_string(),
        ];
        let s = lim.sizing_for("repo::1::a", &cohort, true);
        assert_eq!(s.limits.runner.memory_mib, 3000);
        assert_eq!(s.limits.dind.memory_mib, 2100);
    }

    #[test]
    fn an_unprofiled_peer_lifts_the_cohort_to_the_profiling_ceiling() {
        // A class that has never run would itself launch at the bounded profiling
        // ceiling, so a runner that could be handed it must hold that much too.
        let lim = budgeted(cfg(), 38912);
        learned(&lim, "repo::1::lint", 200, 100);

        let cohort = vec![
            "repo::1::lint".to_string(),
            "repo::1::brand_new".to_string(),
        ];
        let s = lim.sizing_for("repo::1::lint", &cohort, true);
        assert_eq!(s.limits.runner.memory_mib, 4096);
        assert_eq!(s.limits.dind.memory_mib, 4096);
        assert_eq!(s.reservation.mib, 556, "reservation is still ours");
        assert!(!s.profiling, "*we* are learned; the peer isn't");
    }

    #[test]
    fn an_empty_cohort_sizes_exactly_as_before() {
        // Startup, an idle repo, or a scan that hasn't landed yet: degrade to the
        // minted-for class's own caps, never to something smaller.
        let lim = budgeted(cfg(), 38912);
        learned(&lim, "repo::1::lint", 200, 100);
        let s = lim.sizing_for("repo::1::lint", &[], true);
        assert_eq!(s.limits, lim.limits_for("repo::1::lint", true).0);
        assert_eq!(s.reservation, lim.reservation_for("repo::1::lint", true));

        // And an unknown class with no cohort still profiles at the ceiling.
        let s = lim.sizing_for("repo::1::unknown", &[], true);
        assert!(s.profiling);
        assert_eq!(s.reservation.mib, 8192);
    }

    #[test]
    fn cohort_cannot_re_inflate_a_cap_the_escalation_guard_clamped() {
        // Prior art: a guard bug that assigned the ceiling to *both* containers
        // doubled the reservations it meant to hold back. Cohort sizing maxes over
        // each class's *stored* (post-clamp) cap, never over its raw `want`, so a
        // flagged class can't smuggle its refused want into its neighbours.
        let lim = budgeted(cfg(), 8192); // budget 8192, threshold 4096
        learned(&lim, "repo::1::lint", 200, 100);
        // Peak under the ceiling, as a capped run's must be (see ADR-0053).
        lim.record_run("repo::1::hog", "hog", &report(4000, 40)); // want 6000 + 60
        assert_eq!(lim.views().classes[0].status, CapStatus::Warned);

        let cohort = vec!["repo::1::lint".to_string(), "repo::1::hog".to_string()];
        let s = lim.sizing_for("repo::1::lint", &cohort, true);
        assert_eq!(s.limits.runner.memory_mib, 4096, "the clamp, not the want");
        assert_eq!(
            s.limits.dind.memory_mib, 256,
            "hog's dind stayed at the floor"
        );
    }

    #[test]
    fn oom_censors_at_the_cap_the_container_actually_ran_under() {
        // With cohort sizing the applied ceiling can exceed the class's own cap. An
        // OOM is then evidence of a peak ≥ *that* ceiling; censoring at the class's
        // own cap would "learn" a value the job has already been shown to exceed,
        // and the very next run would OOM again.
        // A ceiling below the 2700 learned here, so the profiling run an OOM
        // under the ceiling buys does not hide the figure this test is about.
        let mut c = cfg();
        c.profiling_cap_mib = 2048;
        let lim = budgeted(c, 38912);
        let k = "repo::1::light";
        learned(&lim, k, 200, 100); // own cap 300 / 256
        lim.record_run(
            k,
            "light",
            &RunReport {
                job_ok: false,
                oom_runner: true,
                runner_peak_mib: None,
                dind_peak_mib: Some(100),
                applied_runner_mib: 1200, // launched at the cohort ceiling
                applied_dind_mib: 600,
                ..Default::default()
            },
        );
        // 1200 × OOM_BUMP 1.5 = 1800, × margin 1.5 = 2700. Censoring at our own
        // 300 MiB cap would have landed on 675 — below the peak just demonstrated.
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 2700);
    }

    // --- ADR-0053: an OOM at the profiling ceiling grows the cap ------------

    /// A run whose `runner` (or `dind`) was OOM-killed at the cap it ran under.
    fn oom_run(runner_oom: bool, dind_oom: bool, runner: u64, dind: u64) -> RunReport {
        RunReport {
            job_ok: false,
            oom_runner: runner_oom,
            oom_dind: dind_oom,
            runner_peak_mib: Some(runner),
            dind_peak_mib: Some(dind),
            ..Default::default()
        }
    }

    #[test]
    fn an_oom_at_the_profiling_ceiling_grows_the_cap_past_it() {
        // The live failure (#304): killed at the ceiling on every run, because the
        // bumped want was clamped straight back to the ceiling it was killed at.
        let lim = budgeted(cfg(), 20480); // threshold 10240
        let k = "repo::1::ci";
        lim.record_run(k, "ci", &report(3000, 100)); // want 4500 → clamped 4096
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 4096);
        let outcome = lim.record_run(k, "ci", &oom_run(true, false, 4090, 100));
        // 4096 × OOM_BUMP 1.5 = 6144, × margin 1.5 = 9216: past the 4096 ceiling,
        // within the 10240 threshold, so it is granted outright.
        let (limits, _) = lim.limits_for(k, true);
        assert_eq!(limits.runner.memory_mib, 9216);
        assert_eq!(
            limits.dind.memory_mib, 256,
            "dind is not dragged up with it"
        );
        let snap = lim.views();
        assert_eq!(snap.classes[0].status, CapStatus::Learned);
        assert!(snap.oom_held.is_empty(), "nothing to ask: it fits");
        assert_eq!(outcome.memory, Some(Warning::Clear));
    }

    #[test]
    fn a_want_above_the_ceiling_without_an_oom_still_clamps() {
        // The dind-inflation guard stays: a measured peak is not evidence the
        // ceiling is too low, only an OOM is.
        let lim = budgeted(cfg(), 20480); // threshold 10240
        let k = "repo::1::big";
        lim.record_run(k, "big", &report(3000, 3000)); // wants 4500 + 4500, no OOM
        let (limits, _) = lim.limits_for(k, true);
        assert_eq!(limits.runner.memory_mib, 4096);
        assert_eq!(limits.dind.memory_mib, 4096);
        let snap = lim.views();
        assert_eq!(snap.classes[0].status, CapStatus::Learned);
        assert!(snap.oom_held.is_empty());
    }

    #[test]
    fn the_held_pin_raises_only_proven_containers_and_stops_at_the_budget() {
        // Runner proven: to its want; dind keeps its cap.
        assert_eq!(
            held_pin((5888, 256), (true, false), (9216, 150), 16384),
            (9216, 256)
        );
        // Past the budget: the runner takes what dind leaves.
        assert_eq!(
            held_pin((5888, 256), (true, false), (20000, 150), 12288),
            (12032, 256)
        );
        // Both proven and past it: the budget shared in proportion to the wants
        // (9000 : 6000), never below either cap.
        assert_eq!(
            held_pin((4000, 2000), (true, true), (9000, 6000), 12288),
            (7372, 4916)
        );
        // Dind proven alone: dind to its want.
        assert_eq!(
            held_pin((3000, 3000), (false, true), (100, 7000), 16384),
            (3000, 7000)
        );
    }

    #[test]
    fn an_oom_past_the_threshold_holds_there_warns_and_asks_the_owner() {
        let lim = budgeted(cfg(), 12288); // threshold 6144
        let k = "repo::1::ci";
        lim.record_run(k, "owner/demo · ci · test", &report(3000, 100));
        let outcome = lim.record_run(
            k,
            "owner/demo · ci · test",
            &oom_run(true, false, 4090, 100),
        );
        // Wants 9216 + 150, past 6144: the runner is held at 6144 − dind's 256.
        let (limits, _) = lim.limits_for(k, true);
        assert_eq!(limits.runner.memory_mib, 5888);
        assert_eq!(limits.dind.memory_mib, 256);
        assert_eq!(
            lim.reservation_for(k, true).mib,
            6144,
            "exactly the threshold"
        );
        let snap = lim.views();
        assert_eq!(snap.classes[0].status, CapStatus::Warned);
        let Some(Warning::Raise(warning)) = outcome.memory else {
            panic!("held, so warned: {outcome:?}");
        };
        assert!(
            warning.contains("outgrew the profiling ceiling"),
            "{warning}"
        );
        assert!(warning.contains("pin it higher or make the job lighter"));
        assert_eq!(
            snap.oom_held,
            vec![OomHeldView {
                key: k.to_string(),
                label: "owner/demo · ci · test".to_string(),
                container: "runner",
                cap_mib: 5888,
                reservation_mib: 6144,
                pin_runner_mib: 9216,
                pin_dind_mib: 256,
                ooms: 1,
                runs: 2,
            }]
        );
        // The next OOM, at the held cap, does not grow it further.
        lim.record_run(
            k,
            "owner/demo · ci · test",
            &oom_run(true, false, 5880, 100),
        );
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 5888);
        assert_eq!(lim.views().oom_held[0].ooms, 2);
        // An OOM at the held cap bumps the want past the whole budget; the Pin it
        // offers stops at the budget, which no pin can be admitted past.
        let held = &lim.views().oom_held[0];
        assert_eq!(held.pin_runner_mib + held.pin_dind_mib, 12288, "{held:?}");
        // The popover's Pin takes the view's figures: the class runs at them, and
        // the owner is no longer asked.
        let held = lim.views().oom_held[0].clone();
        lim.pin(
            k,
            container_limits(held.pin_runner_mib, held.pin_dind_mib, 0.0),
        );
        let (limits, _) = lim.limits_for(k, true);
        assert_eq!(limits.runner.memory_mib, held.pin_runner_mib);
        assert!(held.pin_runner_mib > 5888, "{held:?}");
        assert!(lim.views().oom_held.is_empty());
    }

    #[test]
    fn an_oom_grown_cap_keeps_runner_and_dind_within_the_threshold() {
        let lim = budgeted(cfg(), 20480); // threshold 10240
        let k = "repo::1::ci";
        // dind wants 3000 and stays under the ceiling; the runner OOMs at 4096.
        lim.record_run(k, "ci", &report(3000, 2000));
        lim.record_run(k, "ci", &oom_run(true, false, 4090, 2000));
        let (limits, _) = lim.limits_for(k, true);
        assert_eq!(limits.dind.memory_mib, 3000);
        assert_eq!(limits.runner.memory_mib, 7240, "10240 − dind's 3000");
        assert_eq!(lim.reservation_for(k, true).mib, 10240);

        // Both containers OOM-proven: the threshold is shared by want, and the sum
        // still fits it.
        let both = "repo::1::both";
        lim.record_run(both, "both", &report(3000, 3000));
        lim.record_run(both, "both", &oom_run(true, true, 4090, 4090));
        let (limits, _) = lim.limits_for(both, true);
        assert_eq!(limits.runner.memory_mib, 5120);
        assert_eq!(limits.dind.memory_mib, 5120);
        assert!(lim.reservation_for(both, true).mib <= 10240);
    }

    #[test]
    fn an_oom_grown_cap_never_drops_below_the_profiling_ceiling() {
        // A threshold below 2 × the ceiling leaves an OOMing runner less room than
        // the clamp already gave it: growth must not become a shrink.
        let lim = budgeted(cfg(), 12288); // threshold 6144
        let k = "repo::1::ci";
        lim.record_run(k, "ci", &report(3000, 3000)); // 4096 / 4096
        lim.record_run(k, "ci", &oom_run(true, false, 4090, 3000));
        let (limits, _) = lim.limits_for(k, true);
        assert_eq!(
            limits.runner.memory_mib, 4096,
            "held, never below the clamp"
        );
        assert_eq!(limits.dind.memory_mib, 4096);
    }

    #[test]
    fn a_grown_cap_does_not_fall_back_once_its_ooms_age_out() {
        // Review finding on ADR-0053: with only OOMs as proof, a grown cap snapped
        // back to the ceiling once every OOM left the window, though the window
        // then held measured peaks above it — so it OOMed again once per window.
        let mut c = cfg();
        c.window = 20;
        let lim = budgeted(c, 20480); // threshold 10240
        let k = "repo::1::ci";
        lim.record_run(k, "ci", &oom_run(true, false, 4090, 100));
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 9216);
        for _ in 0..25 {
            lim.record_run(k, "ci", &report(5000, 100)); // above the 4096 ceiling
        }
        // Every OOM is out of the window; the measured 5000 × margin 1.5 holds.
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 7500);
        let snap = lim.views();
        assert_eq!(snap.classes[0].status, CapStatus::Learned);
        assert!(snap.oom_held.is_empty());
    }

    #[test]
    fn only_a_recent_oom_asks_the_owner() {
        // The cap stays held while the old OOM is in the window, but once the last
        // RECENT_OOM_RUNS runs passed at the held cap there is nothing failing to
        // put to anyone.
        let mut c = cfg();
        c.window = 10;
        let lim = budgeted(c, 12288); // threshold 6144
        let k = "repo::1::ci";
        lim.record_run(k, "ci", &oom_run(true, false, 4090, 100));
        assert_eq!(lim.views().oom_held.len(), 1);
        for _ in 0..RECENT_OOM_RUNS {
            lim.record_run(k, "ci", &report(5000, 100));
        }
        let snap = lim.views();
        assert_eq!(
            snap.classes[0].status,
            CapStatus::Warned,
            "the OOM still holds it up"
        );
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 5888);
        assert!(snap.oom_held.is_empty(), "{:?}", snap.oom_held);
    }

    #[test]
    fn a_pin_clears_the_oom_hold() {
        let lim = budgeted(cfg(), 12288);
        let k = "repo::1::ci";
        lim.record_run(k, "ci", &oom_run(true, false, 4090, 100));
        assert_eq!(lim.views().oom_held.len(), 1);
        lim.pin(k, container_limits(9000, 256, 0.0));
        assert!(lim.views().oom_held.is_empty());
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 9000);
        lim.record_run(k, "ci", &oom_run(true, false, 8990, 100));
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 9000, "pinned");
        assert!(lim.views().oom_held.is_empty());
    }

    // --- an OOM below the profiling ceiling profiles the job again -----------

    /// A run of a class that runs without a daemon: its runner peaked at `peak`
    /// under a `limit` MiB cap, and was OOM-killed there if `oom`.
    fn runner_run(peak: u64, limit: u64, oom: bool) -> RunReport {
        RunReport {
            job_ok: !oom,
            oom_runner: oom,
            runner_peak_mib: Some(peak),
            applied_runner_mib: limit,
            dind: Some(false),
            ..Default::default()
        }
    }

    /// Run a job that needs `need` MiB until it passes, each run at the cap the
    /// class holds then, and return the caps of the runs that were OOM-killed.
    fn killed_caps_until_it_passes(lim: &Bench, k: &str, need: u64) -> Vec<u64> {
        let mut killed = Vec::new();
        for _ in 0..10 {
            let cap = lim.limits_for(k, false).0.runner.memory_mib;
            if need <= cap {
                lim.record_run(k, "core", &runner_run(need, cap, false));
                return killed;
            }
            killed.push(cap);
            lim.record_run(k, "core", &runner_run(cap - 1, cap, true));
        }
        panic!("still killed after 10 runs, at {killed:?}");
    }

    /// The defaults' margin and window over the test ceiling of 4096 MiB.
    fn default_learning() -> AutoLimitConfig {
        let mut c = cfg();
        c.margin = 1.4;
        c.window = 20;
        c
    }

    #[test]
    fn a_class_learned_from_light_runs_climbs_out_of_an_oom_in_one_step() {
        // A watched repo's job skipped its heavy steps on its first two runs (peaks
        // near 100 MiB), so it learned the 256 MiB floor. The first run that built
        // was killed there, and every OOM after it bumped the cap by OOM_BUMP ×
        // margin: killed at 256, 538 and 752 MiB, about six failed runs short of
        // the few GiB a build needs. Profiling it again at the ceiling measures the
        // need on the next run.
        let lim = budgeted(default_learning(), 20480); // ceiling 4096, threshold 10240
        let k = "owner/demo::1::core";
        lim.record_run(k, "core", &runner_run(106, 4096, false));
        lim.record_run(k, "core", &runner_run(112, 4096, false));
        assert_eq!(lim.limits_for(k, false).0.runner.memory_mib, 256);

        assert_eq!(killed_caps_until_it_passes(&lim, k, 3000), vec![256]);
        // The measured 3000 × margin 1.4 is learned; the OOM in the window lets it
        // past the ceiling (ADR-0053).
        assert_eq!(lim.limits_for(k, false).0.runner.memory_mib, 4200);
        let snap = lim.views();
        assert_eq!(snap.classes[0].status, CapStatus::Learned);
        assert!(snap.oom_held.is_empty());
    }

    #[test]
    fn a_job_that_outgrows_the_ceiling_too_fails_twice_not_six_times() {
        // Profiled at the ceiling and killed there: ADR-0053 grows it on the next run.
        let lim = budgeted(default_learning(), 20480);
        let k = "owner/demo::1::core";
        lim.record_run(k, "core", &runner_run(106, 4096, false));
        assert_eq!(killed_caps_until_it_passes(&lim, k, 6000), vec![256, 4096]);
    }

    #[test]
    fn a_light_run_after_the_oom_keeps_the_ceiling_until_the_need_is_measured() {
        // A run that skips the heavy steps again measures nothing about the one
        // that was killed, so it does not drop the cap back to the floor.
        let lim = budgeted(default_learning(), 20480);
        let k = "owner/demo::1::core";
        lim.record_run(k, "core", &runner_run(106, 4096, false));
        lim.record_run(k, "core", &runner_run(250, 256, true));
        for _ in 0..RECENT_OOM_RUNS - 1 {
            lim.record_run(k, "core", &runner_run(110, 4096, false));
            assert_eq!(lim.limits_for(k, false).0.runner.memory_mib, 4096);
        }
        // RECENT_OOM_RUNS runs later the OOM is history: the bumped sample rules.
        lim.record_run(k, "core", &runner_run(110, 4096, false));
        assert_eq!(lim.limits_for(k, false).0.runner.memory_mib, 538);
    }

    #[test]
    fn a_dind_killed_below_the_ceiling_is_profiled_again_and_then_learned() {
        let lim = budgeted(default_learning(), 20480);
        let k = "owner/demo::1::e2e";
        lim.record_run(k, "e2e", &report(1000, 100));
        assert_eq!(lim.limits_for(k, true).0.dind.memory_mib, 256);
        lim.record_run(
            k,
            "e2e",
            &RunReport {
                applied_dind_mib: 256,
                ..oom_run(false, true, 1000, 250)
            },
        );
        let (limits, _) = lim.limits_for(k, true);
        assert_eq!(limits.dind.memory_mib, 4096);
        assert_eq!(
            limits.runner.memory_mib, 1400,
            "the runner is not dragged up"
        );
        // The profiling run measures 300, above the 256 it was killed at.
        lim.record_run(k, "e2e", &report(1000, 300));
        // max(the bumped 384, 300) × margin 1.4.
        assert_eq!(lim.limits_for(k, true).0.dind.memory_mib, 538);
    }

    #[test]
    fn a_restart_keeps_an_oom_bumped_and_profiles_the_class_again() {
        // The same history replayed after a restart. Raw peaks replayed as the
        // censored samples undid every bump: 537 × margin gave the 752 MiB cap the
        // job was killed at next. Bumped from the recorded limit, the replay learns
        // what the live runs learned, and the last OOM still sends the class to
        // the ceiling.
        assert_eq!(replayed_sample(Some(537), true, Some(538)), Some(807));
        assert_eq!(replayed_sample(Some(537), true, None), Some(537));
        assert_eq!(replayed_sample(Some(537), false, Some(538)), Some(537));
        assert_eq!(replayed_sample(None, true, Some(538)), Some(807));
        assert_eq!(replayed_sample(None, false, Some(538)), None);

        for limits in [[None; 3], [Some(256), Some(538), Some(752)]] {
            let mut lim = Bench::new(default_learning(), &HashMap::new());
            let k = "owner/demo::1::core";
            lim.seed_censored(k, "core", (Some(106), false), (None, false));
            lim.seed_censored(k, "core", (Some(112), false), (None, false));
            for (peak, limit) in [224, 537, 752].into_iter().zip(limits) {
                let sample = replayed_sample(Some(peak), true, limit);
                lim.seed_censored(k, "core", (sample, true), (None, false));
            }
            lim.measure(20480);
            assert_eq!(
                lim.limits_for(k, false).0.runner.memory_mib,
                4096,
                "limits {limits:?}"
            );
        }
    }

    // --- CPU shares (ADR-0019) ----------------------------------------------

    #[test]
    fn the_runner_quota_is_the_cohort_max_only_in_auto_and_dind_never_gets_one() {
        let learned_pair = |mode| {
            let lim = cpu_bench(mode, 12);
            lim.record_run("repo::1::light", "light", &cpu_report(1000, 200)); // 1500 / 300
            lim.record_run("repo::1::heavy", "heavy", &cpu_report(2400, 200)); // 3600 / 300
            lim
        };
        let cohort = vec!["repo::1::light".to_string(), "repo::1::heavy".to_string()];

        let lim = learned_pair(CpuMode::Auto);
        let s = lim.sizing_for("repo::1::light", &cohort, true);
        assert_eq!(s.limits.runner.cpus, 3.6, "sized for the heavy peer");
        assert_eq!(s.limits.dind.cpus, 0.0);
        assert_eq!(
            s.reservation.mcpu, 1800,
            "charged its own shares, not the peer's"
        );
        assert_eq!(
            s.raised_by.as_deref(),
            Some("heavy"),
            "only the quota was raised"
        );
        // Our own share when we are the heaviest, and via `limits_for` too.
        let (own, _) = lim.limits_for("repo::1::heavy", true);
        assert_eq!(own.runner.cpus, 3.6);
        assert_eq!(own.dind.cpus, 0.0);
        // A class nobody has measured would profile at the ceiling, so a runner
        // that could be handed it gets that quota.
        let with_new = vec!["repo::1::light".to_string(), "repo::1::new".to_string()];
        let s = lim.sizing_for("repo::1::light", &with_new, true);
        assert_eq!(s.limits.runner.cpus, 4.0);

        for mode in [CpuMode::Off, CpuMode::Unstated] {
            let lim = learned_pair(mode);
            let s = lim.sizing_for("repo::1::light", &cohort, true);
            assert_eq!(s.limits.runner.cpus, 0.0, "{mode:?}: no quota");
            assert_eq!(s.limits.dind.cpus, 0.0);
            assert_eq!(s.reservation.mcpu, 1800, "{mode:?}: still reserved");
            assert!(s.raised_by.is_none(), "{mode:?}: nothing was raised");
        }
    }

    #[test]
    fn the_runner_quota_never_exceeds_the_vm_and_needs_a_known_vm() {
        // Docker refuses to start a container whose `--cpus` exceeds the VM's
        // cores, so an oversized share must never reach `docker run` as one.
        let mut lim = cpu_bench(CpuMode::Auto, 2);
        lim.pin("repo::1::big", pinned(8.0, 0.0));
        assert_eq!(lim.limits_for("repo::1::big", true).0.runner.cpus, 2.0);
        // An unknown VM gives nothing to bound the quota by: none at all.
        lim.ncpu = 0;
        assert_eq!(lim.limits_for("repo::1::big", true).0.runner.cpus, 0.0);
    }

    #[test]
    fn cpu_shares_learn_the_unthrottled_peak_times_margin_in_every_mode() {
        // Learned with CPU admission off, so turning it on starts from history.
        let lim = Bench::new(cfg(), &HashMap::new());
        let k = "repo::1::build";
        lim.record_run(k, "build", &cpu_report(2000, 400));
        let c = class_view(&lim, k);
        assert_eq!(c.runner_mcpu, 3000, "2000 × 1.5");
        assert_eq!(c.dind_mcpu, 600, "400 × 1.5");
        assert_eq!(c.cpu_status, CapStatus::Learned);
        assert_eq!(lim.reservation_for(k, true).mcpu, 3600);
        assert_eq!(
            lim.reservation_for(k, false).mcpu,
            3000,
            "no daemon, no dind share"
        );
    }

    #[test]
    fn cpu_shares_have_floors() {
        let lim = Bench::new(cfg(), &HashMap::new());
        lim.record_run("repo::1::lint", "lint", &cpu_report(100, 10));
        let c = class_view(&lim, "repo::1::lint");
        assert_eq!(c.runner_mcpu, 1000, "150 → one core");
        assert_eq!(c.dind_mcpu, 100, "15 → the dind floor");
    }

    #[test]
    fn a_run_without_cpu_readings_keeps_the_profiling_shares() {
        // No reading is not a reading of zero: collapsing to the floors here would
        // throttle a heavy class the first time sampling missed.
        let lim = Bench::new(cfg(), &HashMap::new());
        lim.record_run("repo::1::build", "build", &report(1000, 400));
        let c = class_view(&lim, "repo::1::build");
        assert_eq!(c.runner_mcpu, 4000);
        assert_eq!(c.dind_mcpu, 1000);
        assert_eq!(c.cpu_status, CapStatus::Profiling);
        assert_eq!(c.status, CapStatus::Learned, "memory learned regardless");
    }

    #[test]
    fn a_throttled_run_is_a_censored_sample() {
        let lim = cpu_bench(CpuMode::Auto, 12);
        let k = "repo::1::test";
        let throttled = |peak, ratio, applied| RunReport {
            runner_cpu: usage(peak, ratio),
            applied_runner_mcpu: applied,
            ..cpu_report(0, 100)
        };
        lim.record_run(k, "test", &cpu_report(1000, 100)); // share 1500
        assert_eq!(class_view(&lim, k).runner_mcpu, 1500);

        // Throttled 25% at a 1500 quota: the peak is the quota's, not the job's.
        // Censored at 1500 × 1.5 = 2250, × margin = 3375.
        lim.record_run(k, "test", &throttled(1500, 0.25, 1500));
        assert_eq!(class_view(&lim, k).runner_mcpu, 3375);

        // Below the 10% line the peak stands (the window still holds 2250).
        let lim2 = cpu_bench(CpuMode::Auto, 12);
        lim2.record_run(k, "test", &cpu_report(1000, 100));
        lim2.record_run(k, "test", &throttled(1500, 0.05, 1500));
        assert_eq!(class_view(&lim2, k).runner_mcpu, 2250, "1500 × 1.5");

        // With no quota there was nothing to hit, whatever the counter says.
        let lim3 = cpu_bench(CpuMode::Off, 12);
        lim3.record_run(k, "test", &cpu_report(1000, 100));
        lim3.record_run(k, "test", &throttled(1500, 0.5, 0));
        assert_eq!(class_view(&lim3, k).runner_mcpu, 2250);

        // Censored at the quota the container actually ran under when cohort
        // sizing raised it above the class's share: 3000 × 1.5 = 4500, × 1.5 =
        // 6750, held at the four-core ceiling.
        let lim4 = cpu_bench(CpuMode::Auto, 12);
        lim4.record_run(k, "test", &cpu_report(1000, 100));
        lim4.record_run(k, "test", &throttled(2900, 0.2, 3000));
        let c = class_view(&lim4, k);
        assert_eq!(c.runner_mcpu, 4000);
        assert_eq!(c.cpu_status, CapStatus::Warned);
    }

    #[test]
    fn a_cpu_pin_freezes_cpu_learning() {
        let lim = Bench::new(cfg(), &HashMap::new());
        let k = "repo::1::pinned";
        lim.pin(k, pinned(2.0, 0.5));
        lim.record_run(k, "pinned", &cpu_report(6000, 3000));
        let c = class_view(&lim, k);
        assert!(c.cpu_pinned);
        assert_eq!(c.cpu_status, CapStatus::Pinned);
        assert_eq!((c.runner_mcpu, c.dind_mcpu), (2000, 500));
        let caps = lim.pinned_caps();
        assert_eq!(caps[k].runner.cpus, 2.0, "persisted for the next boot");
        assert_eq!(caps[k].dind.cpus, 0.5);

        // A sub-core runner pin is floored like a learned share.
        lim.pin("repo::1::tiny", pinned(0.25, 0.0));
        assert_eq!(class_view(&lim, "repo::1::tiny").runner_mcpu, 1000);

        // Unpinning hands both back to the learner.
        lim.unpin(k);
        let c = class_view(&lim, k);
        assert!(!c.cpu_pinned);
        assert_eq!(c.cpu_status, CapStatus::Learned);
        lim.record_run(k, "pinned", &cpu_report(2000, 400));
        assert_eq!(class_view(&lim, k).runner_mcpu, 3000);
    }

    #[test]
    fn a_memory_only_pin_leaves_cpu_learned() {
        // Every pin in an overrides file written before ADR-0019 carries `cpus:
        // 0.0`, and must mean what it meant: memory only.
        let k = "repo::1::mem";
        let legacy = HashMap::from([(k.to_string(), pinned(0.0, 0.0))]);
        let lim = Bench::new(cfg(), &legacy);
        lim.record_run(k, "mem", &cpu_report(2000, 400));
        let c = class_view(&lim, k);
        assert!(c.pinned && !c.cpu_pinned);
        assert_eq!(c.runner_mib, 1024, "memory stays pinned");
        assert_eq!(c.runner_mcpu, 3000, "CPU still learns");
        assert_eq!(c.cpu_status, CapStatus::Learned);
        assert_eq!(
            lim.pinned_caps()[k].runner.cpus,
            0.0,
            "and persists as none"
        );

        // Likewise through the live endpoint — and a memory-only re-pin of a
        // CPU-pinned class does not quietly withdraw its CPU pin.
        let lim = Bench::new(cfg(), &HashMap::new());
        lim.pin(k, pinned(0.0, 0.0));
        lim.record_run(k, "mem", &cpu_report(2000, 400));
        assert_eq!(class_view(&lim, k).runner_mcpu, 3000);
        lim.pin(k, pinned(3.0, 0.0));
        lim.pin(k, pinned(0.0, 0.0));
        let c = class_view(&lim, k);
        assert!(c.cpu_pinned);
        assert_eq!(c.runner_mcpu, 3000);
        assert_eq!(
            c.dind_mcpu, 600,
            "an unset dind pin keeps the learned share"
        );

        // A CPU pin read back from overrides is a CPU pin.
        let persisted = HashMap::from([(k.to_string(), pinned(3.0, 0.0))]);
        let lim = Bench::new(cfg(), &persisted);
        assert!(class_view(&lim, k).cpu_pinned);
    }

    #[test]
    fn seeding_replays_cpu_through_the_same_censoring_rule() {
        let lim = Bench::new(cfg(), &HashMap::new());
        let k = "repo::1::e2e";
        lim.seed_cpu(k, "e2e", usage(1000, 0.0), 0, usage(200, 0.0));
        let c = class_view(&lim, k);
        assert_eq!((c.runner_mcpu, c.dind_mcpu), (1500, 300));
        assert_eq!(c.cpu_status, CapStatus::Learned);

        // A sample throttled at its 3000 quota replays as ≥ 4500, not as 3000:
        // × margin 6750, held at the ceiling.
        lim.seed_cpu(k, "e2e", usage(3000, 0.3), 3000, None);
        let c = class_view(&lim, k);
        assert_eq!(c.runner_mcpu, 4000);
        assert_eq!(c.cpu_status, CapStatus::Warned);
        assert_eq!(c.dind_mcpu, 300, "an unsampled container keeps its share");

        // Nothing replayed: still profiling.
        lim.seed_cpu("repo::1::quiet", "quiet", None, 0, None);
        let c = class_view(&lim, "repo::1::quiet");
        assert_eq!(c.cpu_status, CapStatus::Profiling);
        assert_eq!((c.runner_mcpu, c.dind_mcpu), (4000, 1000));

        // A CPU-pinned class ignores its history.
        lim.pin("repo::1::held", pinned(2.0, 0.0));
        lim.seed_cpu("repo::1::held", "held", usage(9000, 0.0), 0, None);
        assert_eq!(class_view(&lim, "repo::1::held").runner_mcpu, 2000);
    }

    #[test]
    fn an_unlabelled_adoption_is_charged_its_classs_current_share() {
        let lim = Bench::new(cfg(), &HashMap::new());
        assert_eq!(lim.known_mcpu_for("repo::1::never", true), 0);
        lim.record_run("repo::1::known", "known", &cpu_report(2000, 400));
        assert_eq!(lim.known_mcpu_for("repo::1::known", true), 3600);
        assert_eq!(lim.known_mcpu_for("repo::1::known", false), 3000);
    }

    // --- ADR-0033 rollout step 1: the shadow p75 reservation -----------------
    //
    // Measured and shown, never debited. Each test below pins one clause of §1.

    fn window_of(samples: &[u64]) -> VecDeque<u64> {
        samples.iter().copied().collect()
    }

    fn clean(n: usize) -> VecDeque<bool> {
        std::iter::repeat_n(false, n).collect()
    }

    #[test]
    fn p75_is_the_nearest_rank_of_the_window() {
        assert_eq!(p75(&VecDeque::new()), 0);
        assert_eq!(p75(&window_of(&[7])), 7);
        // 20 samples: rank ceil(0.75 × 20) = 15.
        let w: Vec<u64> = (1..=20).collect();
        assert_eq!(p75(&window_of(&w)), 15);
        // Order does not matter.
        let mut rev = w.clone();
        rev.reverse();
        assert_eq!(p75(&window_of(&rev)), 15);
    }

    #[test]
    fn p90_is_the_nearest_rank_of_the_window() {
        assert_eq!(p90(&VecDeque::new()), 0);
        assert_eq!(p90(&window_of(&[7])), 7);
        // 10 samples: rank ceil(0.9 × 10) = 9.
        let ten: Vec<u64> = (1..=10).collect();
        assert_eq!(p90(&window_of(&ten)), 9);
        // 20 samples: rank 18, whatever the order.
        let mut w: Vec<u64> = (1..=20).collect();
        assert_eq!(p90(&window_of(&w)), 18);
        w.reverse();
        assert_eq!(p90(&window_of(&w)), 18);
    }

    #[test]
    fn the_p90_reservation_is_the_cap_until_full_or_with_an_oom_or_pinned() {
        let w = window_of(&[1000; 19]);
        assert_eq!(p90_reservation(&w, &clean(19), 5000, 20, false), 5000);
        let w = window_of(&[1000; 20]);
        let mut censored = clean(20);
        assert_eq!(p90_reservation(&w, &censored, 5000, 20, false), 1100);
        censored[3] = true;
        assert_eq!(p90_reservation(&w, &censored, 5000, 20, false), 5000);
        assert_eq!(p90_reservation(&w, &clean(20), 5000, 20, true), 5000);
    }

    #[test]
    fn a_full_window_reserves_min_of_cap_and_p90_times_one_point_one() {
        let w = window_of(&[1000; 20]);
        assert_eq!(p90_reservation(&w, &clean(20), 5000, 20, false), 1100);
        assert_eq!(p90_reservation(&w, &clean(20), 1050, 20, false), 1050);
        // `margin` moves the p75 figure and not this one.
        for margin in [1.2, 1.4, 2.0] {
            let mut c = cfg();
            c.window = 4;
            c.margin = margin;
            c.profiling_cap_mib = 16 * 1024;
            let lim = Bench::new(c, &HashMap::new());
            let k = "owner/demo::1::visual";
            for peak in [1000, 1000, 1000, 1000] {
                lim.record_run(k, "visual", &report(peak, 0));
            }
            let v = class_view(&lim, k);
            assert_eq!(v.reserve_p90_runner_mib, 1100, "margin {margin}");
        }
    }

    #[test]
    fn the_view_counts_how_often_p90_would_have_tripped() {
        let mut c = cfg();
        c.window = 10;
        c.margin = 1.0;
        c.profiling_cap_mib = 16 * 1024;
        let lim = Bench::new(c, &HashMap::new());
        let k = "owner/demo::1::visual";
        // p90 of nine 1000s and one 9000 is 1000 (rank 9); reserve 1100, cap 9000.
        for peak in [1000, 1000, 1000, 1000, 1000, 1000, 1000, 1000, 1000, 9000] {
            lim.record_run(k, "visual", &report(peak, 100));
        }
        let v = class_view(&lim, k);
        assert_eq!((v.runner_mib, v.reserve_p90_runner_mib), (9000, 1100));
        assert_eq!(
            v.reserve_p90_mib,
            v.reserve_p90_runner_mib + v.reserve_p90_dind_mib
        );
        let before = (v.p90_runs, v.p90_trips);
        lim.record_run(k, "visual", &report(900, 100));
        let v = class_view(&lim, k);
        assert_eq!((v.p90_runs, v.p90_trips), (before.0 + 1, before.1));
        lim.record_run(k, "visual", &report(3000, 100));
        let v = class_view(&lim, k);
        assert_eq!((v.p90_runs, v.p90_trips), (before.0 + 2, before.1 + 1));
        let class = serde_json::to_value(&v).unwrap();
        for key in [
            "reserve_p90_mib",
            "reserve_p90_runner_mib",
            "reserve_p90_dind_mib",
            "p90_runs",
            "p90_trips",
        ] {
            assert!(class.get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn a_restart_rebuilds_the_p90_figures_and_counters_from_seeded_runs() {
        let mut c = cfg();
        c.window = 3;
        let lim = Bench::new(c, &HashMap::new());
        let k = "owner/demo::1::build";
        lim.seed_censored(k, "build", (Some(1000), false), (Some(1000), false));
        lim.seed_censored(k, "build", (Some(1000), false), (Some(1000), false));
        lim.seed_censored(k, "build", (Some(1000), false), (Some(1000), false));
        let v = class_view(&lim, k);
        assert_eq!(
            (v.reserve_p90_runner_mib, v.reserve_p90_dind_mib),
            (1100, 1100)
        );
        lim.seed_censored(k, "build", (Some(900), false), (Some(1000), false));
        lim.seed_censored(k, "build", (Some(2000), false), (Some(1000), false));
        let v = class_view(&lim, k);
        assert_eq!((v.p90_runs, v.p90_trips), (2, 1));
        // An OOM sample in the window sends the figure back to the cap.
        lim.seed_censored(k, "build", (Some(1000), true), (Some(1000), false));
        let v = class_view(&lim, k);
        assert_eq!(v.reserve_p90_runner_mib, v.runner_mib);
    }

    #[test]
    fn the_reservation_is_the_cap_until_the_window_is_full() {
        let w = window_of(&[1000; 19]);
        assert_eq!(p75_reservation(&w, &clean(19), 5000, 1.4, 20, false), 5000);
    }

    #[test]
    fn the_reservation_is_the_cap_while_the_window_holds_an_oom() {
        let w = window_of(&[1000; 20]);
        let mut censored = clean(20);
        assert_eq!(p75_reservation(&w, &censored, 5000, 1.4, 20, false), 1400);
        censored[3] = true;
        assert_eq!(p75_reservation(&w, &censored, 5000, 1.4, 20, false), 5000);
    }

    #[test]
    fn the_reservation_is_the_cap_for_a_pinned_class() {
        let w = window_of(&[1000; 20]);
        assert_eq!(p75_reservation(&w, &clean(20), 5000, 1.4, 20, true), 5000);
    }

    #[test]
    fn a_full_window_reserves_min_of_cap_and_p75_times_margin() {
        let w = window_of(&[1000; 20]);
        assert_eq!(p75_reservation(&w, &clean(20), 5000, 1.4, 20, false), 1400);
        // Never above the cap, whatever the margin does to a flat window.
        assert_eq!(p75_reservation(&w, &clean(20), 1200, 1.4, 20, false), 1200);
    }

    /// The case the ADR is about: a class that is mostly ~2 GiB with one rare 9 GiB
    /// run reserves its worst case today.
    #[test]
    fn a_skewed_class_reserves_far_less_than_its_cap() {
        let mut c = cfg();
        c.window = 20;
        c.margin = 1.4;
        c.profiling_cap_mib = 16 * 1024;
        let lim = Bench::new(c, &HashMap::new());
        let k = "owner/demo::1::visual";
        for i in 0..20 {
            let peak = if i == 7 { 9 * 1024 } else { 2 * 1024 };
            lim.record_run(k, "visual", &report(peak, 100));
        }
        let view = class_view(&lim, k);
        // Cap: 9 GiB × 1.4. Shadow: p75 = 2 GiB × 1.4.
        assert_eq!(view.runner_mib, (9.0 * 1024.0 * 1.4_f64).ceil() as u64);
        assert_eq!(
            view.reserve_p75_runner_mib,
            (2.0 * 1024.0 * 1.4_f64).ceil() as u64
        );
        assert!(
            view.reserve_p75_runner_mib * 4 < view.runner_mib,
            "{} vs {}",
            view.reserve_p75_runner_mib,
            view.runner_mib
        );
        assert_eq!(
            view.reserve_p75_mib,
            view.reserve_p75_runner_mib + view.reserve_p75_dind_mib
        );
        assert!(view.reserve_p75_mib < view.runner_mib + view.dind_mib);
    }

    #[test]
    fn an_oom_run_holds_the_shadow_at_the_cap_until_it_ages_out() {
        let mut c = cfg();
        c.window = 4;
        c.margin = 1.5;
        let lim = Bench::new(c, &HashMap::new());
        let k = "owner/demo::1::build";
        for _ in 0..4 {
            lim.record_run(k, "build", &report(1000, 100));
        }
        lim.record_run(
            k,
            "build",
            &RunReport {
                oom_runner: true,
                ..report(1000, 100)
            },
        );
        let v = class_view(&lim, k);
        assert_eq!(
            v.reserve_p75_runner_mib, v.runner_mib,
            "an OOM is in the window"
        );
        // Four clean runs later it has aged out.
        for _ in 0..4 {
            lim.record_run(k, "build", &report(1000, 100));
        }
        let v = class_view(&lim, k);
        assert_eq!(v.reserve_p75_runner_mib, 1500);
    }

    #[test]
    fn the_view_carries_the_peak_window_and_censored_flags() {
        let mut c = cfg();
        c.window = 3;
        let lim = Bench::new(c, &HashMap::new());
        let k = "owner/demo::1::build";
        lim.seed_censored(k, "build", (Some(900), false), (Some(100), false));
        lim.seed_censored(k, "build", (Some(1000), true), (Some(110), false));
        lim.seed_censored(k, "build", (Some(800), false), (Some(120), false));
        let v = class_view(&lim, k);
        assert_eq!(v.peaks_runner_mib, vec![900, 1000, 800]);
        assert_eq!(v.peaks_dind_mib, vec![100, 110, 120]);
        assert_eq!(v.censored_runner, vec![false, true, false]);
        assert_eq!(v.censored_dind, vec![false, false, false]);
        // The window bound is the limiter's own: the oldest sample ages out.
        lim.seed_censored(k, "build", (Some(700), false), (Some(130), false));
        let v = class_view(&lim, k);
        assert_eq!(v.peaks_runner_mib, vec![1000, 800, 700]);
        assert_eq!(v.censored_runner, vec![true, false, false]);
        // A run with no dind sample adds to the runner's window only: the two
        // windows are separate, each with its own flags.
        lim.seed_censored(k, "build", (Some(600), true), (None, false));
        let v = class_view(&lim, k);
        assert_eq!(v.peaks_runner_mib, vec![800, 700, 600]);
        assert_eq!(v.censored_runner, vec![false, false, true]);
        assert_eq!(v.peaks_dind_mib, vec![110, 120, 130]);
        assert_eq!(v.censored_dind, vec![false, false, false]);
        // A class with no samples serves empty vectors.
        let fresh = Bench::new(cfg(), &HashMap::new());
        fresh.seed_censored(k, "build", (None, false), (None, false));
        let v = class_view(&fresh, k);
        assert!(v.peaks_runner_mib.is_empty() && v.peaks_dind_mib.is_empty());
        assert!(v.censored_runner.is_empty() && v.censored_dind.is_empty());
    }

    #[test]
    fn a_restart_replays_the_censored_flag() {
        let mut c = cfg();
        c.window = 3;
        c.margin = 1.5;
        let lim = Bench::new(c, &HashMap::new());
        let k = "owner/demo::1::build";
        lim.seed_censored(k, "build", (Some(1000), false), (Some(100), false));
        lim.seed_censored(k, "build", (Some(1000), true), (Some(100), false));
        lim.seed_censored(k, "build", (Some(1000), false), (Some(100), false));
        let v = class_view(&lim, k);
        assert_eq!(
            v.reserve_p75_runner_mib, v.runner_mib,
            "a restart must not forget the OOM and drop straight to p75"
        );
    }

    #[test]
    fn a_class_pinned_from_config_shadows_its_pin_from_boot() {
        let pins = HashMap::from([(
            "owner/demo::1::build".to_string(),
            container_limits(8000, 2000, 0.0),
        )]);
        let lim = Bench::new(cfg(), &pins);
        let v = class_view(&lim, "owner/demo::1::build");
        assert_eq!(
            (v.reserve_p75_runner_mib, v.reserve_p75_dind_mib),
            (8000, 2000)
        );
        let res = lim.reservation_for("owner/demo::1::build", true);
        assert_eq!((res.mib, res.shadow_mib), (10000, 10000));
    }

    #[test]
    fn a_pinned_class_shadows_its_pin() {
        let mut c = cfg();
        c.window = 3;
        let lim = Bench::new(c, &HashMap::new());
        let k = "owner/demo::1::build";
        for _ in 0..3 {
            lim.record_run(k, "build", &report(1000, 100));
        }
        lim.pin(k, container_limits(8000, 2000, 0.0));
        let v = class_view(&lim, k);
        assert_eq!(
            (v.reserve_p75_runner_mib, v.reserve_p75_dind_mib),
            (8000, 2000)
        );
        lim.unpin(k);
        let v = class_view(&lim, k);
        assert!(v.reserve_p75_runner_mib <= v.runner_mib);
    }

    #[test]
    fn the_view_counts_how_often_p75_would_have_tripped() {
        let mut c = cfg();
        c.window = 4;
        c.margin = 1.0;
        c.profiling_cap_mib = 16 * 1024;
        let lim = Bench::new(c, &HashMap::new());
        let k = "owner/demo::1::visual";
        // Fill the window: 3 × 1000 and one 9000. p75 = 1000 (rank 3), cap 9000.
        for peak in [1000, 1000, 9000, 1000] {
            lim.record_run(k, "visual", &report(peak, 100));
        }
        let v = class_view(&lim, k);
        assert_eq!((v.runner_mib, v.reserve_p75_runner_mib), (9000, 1000));
        let before = (v.p75_runs, v.p75_trips);
        // Under the would-be reservation: judged, no trip.
        lim.record_run(k, "visual", &report(900, 100));
        let v = class_view(&lim, k);
        assert_eq!((v.p75_runs, v.p75_trips), (before.0 + 1, before.1));
        // Over it, though well under the cap: judged, and it would have tripped.
        lim.record_run(k, "visual", &report(3000, 100));
        let v = class_view(&lim, k);
        assert_eq!((v.p75_runs, v.p75_trips), (before.0 + 2, before.1 + 1));
        // The JSON carries the counters and fields additively.
        let class = serde_json::to_value(&v).unwrap();
        for key in [
            "reserve_p75_mib",
            "reserve_p75_runner_mib",
            "reserve_p75_dind_mib",
            "p75_runs",
            "p75_trips",
        ] {
            assert!(class.get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn a_class_still_at_its_cap_is_never_judged() {
        let lim = Bench::new(cfg(), &HashMap::new());
        let k = "owner/demo::1::build";
        // Window of 3 not yet full for the first runs: shadow == cap.
        lim.record_run(k, "build", &report(1000, 100));
        lim.record_run(k, "build", &report(5000, 100));
        let v = class_view(&lim, k);
        assert_eq!((v.p75_runs, v.p75_trips), (0, 0));
    }

    // --- ADR-0033 §5: the learner under "p75" only --------------------------

    #[test]
    fn under_max_a_host_oom_is_learned_exactly_as_today() {
        let r = host_killed_runner();
        let learned = learnable_under(ReserveMode::Max, &r).expect("learned");
        assert!(learned.oom_runner, "still a censored OOM");
        assert_eq!(learned.runner_peak_mib, Some(5000));
    }

    #[test]
    fn under_p75_a_host_oom_is_kept_out_of_the_learner() {
        assert!(learnable_under(ReserveMode::P75, &host_killed_runner()).is_none());
        // A dind whose subtree saw a host kill, its own cap not breached.
        let dind_host = RunReport {
            dind_mem_events: Some(MemEvents {
                oom: 0,
                oom_kill: 2,
            }),
            ..report(1000, 900)
        };
        assert!(learnable_under(ReserveMode::P75, &dind_host).is_none());
    }

    #[test]
    fn under_p75_a_raised_oom_stays_a_class_sample() {
        // The runner's own cap: `oom` raised.
        let breach = RunReport {
            oom_runner: true,
            runner_mem_events: Some(MemEvents {
                oom: 1,
                oom_kill: 1,
            }),
            ..report(5000, 200)
        };
        assert!(
            learnable_under(ReserveMode::P75, &breach)
                .unwrap()
                .oom_runner
        );
        // No reading at all: an OOMKilled runner is a class OOM, as today.
        let unread = RunReport {
            oom_runner: true,
            ..report(5000, 200)
        };
        assert!(
            learnable_under(ReserveMode::P75, &unread)
                .unwrap()
                .oom_runner
        );
        // A host kill in the runner beside dind's own cap breach: dind is still
        // learned as a censored OOM, the runner's truncated sample is dropped.
        let both = RunReport {
            oom_dind: true,
            ..host_killed_runner()
        };
        let learned = learnable_under(ReserveMode::P75, &both).expect("dind's breach");
        assert!(!learned.oom_runner && learned.oom_dind);
        assert_eq!(learned.runner_peak_mib, None);
        // A run with no OOM at all is untouched.
        let plain = report(1000, 100);
        assert_eq!(
            learnable_under(ReserveMode::P75, &plain)
                .unwrap()
                .runner_peak_mib,
            Some(1000)
        );
    }
}
