//! What Docker admission decides, apart from what it does about it.
//!
//! [`decide`] is every gate a Docker job passes, in order, over [`Facts`] somebody
//! has already read. It takes no lock, reads no clock and writes nothing, so two
//! callers can ask it the same question:
//!
//! - [`Limiter::try_admit_charged`](super::Limiter) asks for a real claim, and
//!   then applies the answer: the ledgers, the freeze flags, the disk-grow clock.
//! - [`forecast`] asks for one typical job after another, on a copy of the facts,
//!   to say how much more work would go in and which gate stops it.
//!
//! The forecast once had a list of gates of its own, and the two drifted: it
//! promised room behind a disk grow and a red wall, and denied it on an idle host.
//! A gate belongs in `decide`, and nowhere else.
//!
//! macOS VM jobs are a separate policy, [`crate::vm::admit::decide_macos`].

use std::borrow::Cow;

use super::{
    cpu_hysteresis, debit_mib, light_extra_fits, DiskLedger, HeadroomView, Pause, Reservation,
    Wait, DISK_CHARGE_MIB,
};
use crate::config::CpuConfig;
use crate::vm::admit::VmRefusal;

/// Everything [`decide`] judges a job on, read at one moment
/// ([`Limiter::facts`](super::Limiter)).
#[derive(Clone)]
pub(super) struct Facts<'a> {
    /// When these were read (epoch ms): what the disk reading's age and the ramp
    /// are judged at.
    pub now_ms: u64,
    /// The operator's hold, as the reason they gave.
    pub held: Option<String>,
    pub paused: Option<Pause>,
    /// A grow of the Linux VM's disk is restarting it (ADR-0061 §3).
    pub grow_hold: bool,
    /// The machine's hold, as the refusal it gives, while it has one.
    pub machine: Option<Wait>,
    /// `[host] machine_hold_light_extras`.
    pub light_extras_on: bool,
    pub docker_inflight: usize,
    /// How many of `docker_inflight` are light extras.
    pub light_extras: usize,
    pub macos_running: usize,
    pub docker_reachable: bool,
    /// Why the memory probe fails although Docker answers, while it does.
    pub probe_fault: Option<String>,
    /// Borrowed for one decision; the forecast's copy is its own to charge.
    pub disk: Cow<'a, DiskLedger>,
    /// The wall's refusal, where Docker is behind it and it is not green.
    pub wall: Option<VmRefusal>,
    pub ceiling: Option<usize>,
    pub adoption_pending: bool,
    /// The ledger debits the p75 reservation (ADR-0033), not the cap.
    pub p75: bool,
    /// Zero until the VM is measured.
    pub budget_mib: u64,
    pub reserved_mib: u64,
    pub cpu: CpuConfig,
    /// `None` until the VM's cores are probed: it has no CPU budget to speak of,
    /// and memory still bounds it.
    pub cpu_budget_mcpu: Option<u64>,
    pub reserved_mcpu: u64,
    /// What an older claim's room takes off both ledgers.
    pub set_aside: SetAside,
    /// The VM's `MemAvailable`, `None` while it is unknown.
    pub available_mib: Option<u64>,
    pub headroom_mib: u64,
    pub band_mib: u64,
    /// Gate 2's freeze as it was last left.
    pub frozen: bool,
    /// VM CPU pressure (percent), `None` without a reading.
    pub pressure: Option<f64>,
    /// CPU Gate 2's freeze as it was last left.
    pub cpu_frozen: bool,
}

/// The room the longest-waiting claim has set aside, which only that claim may
/// spend. Zero for the head itself, and where nothing waits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SetAside {
    pub mib: u64,
    pub mcpu: u64,
    /// Held for a priority repo's claim that the one asking, being from another
    /// repo, queues behind (ADR-0036).
    pub priority: bool,
}

/// [`decide`]'s answer, and what its caller has to record.
#[derive(Debug, PartialEq)]
pub(super) struct Decision {
    /// How the job goes in, or the first gate that said no.
    pub verdict: Result<Pass, Wait>,
    pub after: After,
}

/// How an admitted job goes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Pass {
    /// What the memory ledger debits: the cap, or the p75 reservation in force.
    pub debit_mib: u64,
    /// It is a light extra beside a machine hold's one job.
    pub extra: bool,
}

/// What deciding moved. A gate behind the one that refused was never reached, and
/// leaves its part as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct After {
    /// What the disk gate said, `None` when an earlier gate refused: the disk-grow
    /// clock counts only the answers it gave (ADR-0061 §2).
    pub disk_gate: Option<DiskGate>,
    pub frozen: bool,
    pub cpu_frozen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DiskGate {
    Refused,
    Passed,
}

/// Would a job reserving `res` be admitted on these facts?
///
/// A refusal names the first gate that said no, with the numbers it said no
/// on. The hold is checked first: it is the operator's word, and the gates
/// below it are only the machine's. Pause comes next: a deliberate stop too,
/// but a passing one, where the hold names why and lasts until released. Then
/// the machine's own memory (ADR-0021 §2c), which holds macOS VM jobs too, and
/// then the host itself — a live daemon, then room on its disk — before any of
/// the ledgers.
pub(super) fn decide(facts: &Facts<'_>, res: &Reservation) -> Decision {
    let mut after = After {
        disk_gate: None,
        frozen: facts.frozen,
        cpu_frozen: facts.cpu_frozen,
    };
    let verdict = gates(facts, res, &mut after);
    Decision { verdict, after }
}

fn gates(f: &Facts<'_>, res: &Reservation, after: &mut After) -> Result<Pass, Wait> {
    // What the ledger debits. Gate 1 reads it; Gate 2 still asks for room for the
    // cap.
    let need = debit_mib(res, f.p75);
    if let Some(reason) = &f.held {
        return Err(Wait::Held {
            reason: reason.clone(),
        });
    }
    if let Some(by) = f.paused {
        return Err(Wait::Paused { by });
    }
    if f.grow_hold {
        return Err(Wait::Held {
            reason: crate::vm::grow::HOLD_REASON.to_string(),
        });
    }
    // The machine before the daemon (ADR-0021 §2c): it stops CI adding work to
    // a machine that is already paging, whatever the VM's own gates say.
    //
    // Both machine holds keep a floor of one job (#160): the VM never returns
    // memory, so with nothing running the pressure cannot fall, and a gate that
    // held at zero would take the host out of the pool for good. Growing swap
    // keeps the same floor (ADR-0021, amendment of 2026-11-27): on a machine
    // with other tenants it kept growing with no CI job running, so stopping
    // CI did not clear it.
    //
    // With `[host] machine_hold_light_extras` on, a light claim may also run
    // beside that job (ADR-0021, amendment of 2026-11-28): judged on its cap,
    // `res.mib`, never the p75 debit, so what the machine pays is known
    // whatever `reserve` is in force. Every gate below still binds it.
    let mut extra = false;
    if let Some(wait) = &f.machine {
        let running = f.docker_inflight + f.macos_running;
        if running > 0 {
            extra = f.light_extras_on && light_extra_fits(res.mib, running, f.light_extras);
            if !extra {
                return Err(wait.clone());
            }
        }
    }

    // Gate 0 — liveness. A dead Docker is indistinguishable from an idle one
    // to the gates below: the budget keeps its last good value and `reserved_mib`
    // drops to zero as the dead jobs' guards release, so the ledger reads
    // "plenty of room" and Gate 2 is skipped for want of a probe. Admitting
    // there mints claims whose every `docker` call is doomed. Fail closed
    // instead: no daemon, no admission.
    if !f.docker_reachable {
        return Err(Wait::DockerUnreachable);
    }
    // Docker answers but the probe cannot run. Still closed: nothing reads the
    // VM's memory, which a p75 reservation leans on (ADR-0033 §3), and a Docker
    // that cannot start the probe may not start a job either.
    if let Some(why) = &f.probe_fault {
        return Err(Wait::MemoryProbe { why: why.clone() });
    }

    // The disk gate — ADR-0024 §1, right behind liveness because it guards the
    // same thing: a VM that can keep running what it already has. The memory
    // gates below know nothing of disk. On the incident host they admitted
    // several jobs into a volume with little free, then another at even less,
    // and the jobs filled it until containerd's own writes failed. A reading
    // that is stale, failed or missing is no evidence, and the gate stays open.
    //
    // The job is charged its own disk as well as the window's (ADR-0032 §1): a
    // dind job admitted alone, with free space barely over the floor, once got
    // in on a charge of nothing and filled the disk inside minutes.
    if let Some(refusal) = f.disk.refusal(f.now_ms, res.disk_mib) {
        after.disk_gate = Some(DiskGate::Refused);
        return Err(refusal);
    }
    after.disk_gate = Some(DiskGate::Passed);
    // The wall, once Docker runs in a VM behind it (ADR-0026): no admission
    // while its verdict is not green. Jobs already running finish.
    if let Some(refusal) = &f.wall {
        return Err(Wait::Vm(refusal.clone()));
    }

    if let Some(max) = f.ceiling {
        if f.docker_inflight >= max {
            return Err(Wait::Ceiling {
                inflight: f.docker_inflight,
                max,
            });
        }
    }
    // Gate 0b — ADR-0011 §5. Until adoption has said what is already running,
    // the ledger below is not a claim about this host, it is an absence of one.
    if f.adoption_pending {
        return Err(Wait::Adoption);
    }
    // Gate 1 — reservation ledger. A zero budget means "not probed yet";
    // don't admit against an unknown ceiling.
    if f.budget_mib == 0 || f.reserved_mib + need + f.set_aside.mib > f.budget_mib {
        return Err(Wait::Memory {
            need_mib: need,
            reserved_mib: f.reserved_mib,
            budget_mib: f.budget_mib,
            setaside_mib: f.set_aside.mib,
            setaside_priority: f.set_aside.priority,
        });
    }
    // CPU Gate 1 — the same ledger in millicores (ADR-0019). A need larger than
    // the whole budget is clamped to it, so a class that wants more than the VM
    // has still runs — alone — rather than never. A VM whose reserve consumes
    // its entire budget therefore admits CPU work one job at a time.
    if let Some(budget) = f.cpu_budget_mcpu.filter(|_| f.cpu.mode.enabled()) {
        let need = res.mcpu.min(budget);
        if f.reserved_mcpu + need + f.set_aside.mcpu > budget {
            return Err(Wait::Cpu {
                need_mcpu: need,
                reserved_mcpu: f.reserved_mcpu,
                budget_mcpu: budget,
                setaside_mcpu: f.set_aside.mcpu,
                setaside_priority: f.set_aside.priority,
            });
        }
    }
    // Gate 2 — live pressure, with freeze hysteresis. Skipped entirely while
    // availability is unknown (probe failing) — Gate 1 still bounds us.
    if let Some(available) = f.available_mib {
        after.frozen = memory_hysteresis(f.frozen, available, f.headroom_mib, f.band_mib);
        if after.frozen || available < res.mib + f.headroom_mib {
            return Err(Wait::VmMemory {
                need_mib: res.mib,
                available_mib: available,
                headroom_mib: f.headroom_mib,
                resume_mib: f.headroom_mib + f.band_mib,
                frozen: after.frozen,
            });
        }
    }
    // CPU Gate 2 — VM CPU pressure (PSI `some avg60`), with its own hysteresis.
    // Sees the co-tenant stacks and opaque containers the ledger cannot name.
    // No reading (no PSI, probe failing) fails open, as Gate 2 does.
    if let Some(pct) = f.pressure {
        after.cpu_frozen = cpu_hysteresis(f.cpu_frozen, pct, &f.cpu);
        if f.cpu.mode.enabled() && after.cpu_frozen {
            return Err(Wait::CpuPressure {
                pressure: pct,
                resume: f.cpu.resume_pressure,
            });
        }
    }
    Ok(Pass {
        debit_mib: need,
        extra,
    })
}

/// Gate 2's freeze after a reading of `available_mib`: on below the headroom, off
/// from a band above it, and as it was in between.
pub(super) fn memory_hysteresis(
    frozen: bool,
    available_mib: u64,
    headroom_mib: u64,
    band_mib: u64,
) -> bool {
    if available_mib < headroom_mib {
        true
    } else if available_mib >= headroom_mib + band_mib {
        false
    } else {
        frozen
    }
}

impl Facts<'_> {
    /// These facts once the job just decided on is running.
    ///
    /// The ledgers move as an admission moves them. Live memory does not move at an
    /// admission, only as the job uses it, so here it falls by the job's whole cap:
    /// that is what the job may come to use, and what Gate 2 asks to be free.
    fn admit(&mut self, res: &Reservation, pass: Pass, after: After) {
        self.reserved_mib += pass.debit_mib;
        self.reserved_mcpu += res.mcpu;
        self.docker_inflight += 1;
        if pass.extra {
            self.light_extras += 1;
        }
        self.available_mib = self.available_mib.map(|mib| mib.saturating_sub(res.mib));
        let baseline = self.disk.docker_reading(self.now_ms);
        self.disk
            .to_mut()
            .admitted(self.now_ms, res.disk_mib, baseline);
        self.frozen = after.frozen;
        self.cpu_frozen = after.cpu_frozen;
    }
}

/// Where [`forecast`] stops counting, so that a tiny typical job cannot make a
/// snapshot slow. Far above what one host runs.
const FORECAST_MAX: u64 = 1000;

/// How many typical jobs admission would take on these facts, one after another,
/// and the gate that refuses the next. `classes` is what each learned class
/// reserves and `unknown` what a class never seen would. `None` before the budget
/// is measured.
///
/// A count that reaches [`FORECAST_MAX`] was stopped by no gate. It names
/// `memory`, the one gate that ends the count on every host.
pub(super) fn forecast(
    mut facts: Facts<'_>,
    classes: &[Reservation],
    unknown: Reservation,
) -> Option<HeadroomView> {
    if facts.budget_mib == 0 {
        return None;
    }
    let job = typical_job(classes, unknown, facts.p75);
    let mut jobs = 0;
    let binds = loop {
        if jobs == FORECAST_MAX {
            break "memory".to_string();
        }
        let Decision { verdict, after } = decide(&facts, &job);
        match verdict {
            Ok(pass) => facts.admit(&job, pass, after),
            Err(wait) => break wait.view().gate,
        }
        jobs += 1;
    };
    Some(HeadroomView {
        jobs,
        binds,
        job_mib: debit_mib(&job, facts.p75),
        job_mcpu: job.mcpu,
    })
}

/// The typical job is the median learned class, so one outlier does not set the
/// count; with no classes, an unknown class's profiling reservation. The median is
/// of what admission debits, and the cap is that same class's. CPU is a median of
/// its own. Every job is charged a light job's disk, as the disk gauge's mark is.
fn typical_job(classes: &[Reservation], unknown: Reservation, p75: bool) -> Reservation {
    let mut sizes = classes.to_vec();
    sizes.sort_unstable_by_key(|r| (debit_mib(r, p75), r.mib));
    let mut mcpu: Vec<u64> = classes.iter().map(|r| r.mcpu).collect();
    mcpu.sort_unstable();
    let middle = classes.len() / 2;
    Reservation {
        mcpu: mcpu.get(middle).copied().unwrap_or(unknown.mcpu),
        disk_mib: DISK_CHARGE_MIB,
        ..sizes.get(middle).copied().unwrap_or(unknown)
    }
}
