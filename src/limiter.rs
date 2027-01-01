//! The autolimiter — budget admission control + per-class cap learning.
//!
//! Replaces the old fixed-`concurrency` semaphore for Docker jobs. Concurrency is
//! emergent: a job is admitted only if it fits a memory budget — and, once
//! `autolimit.cpu = "auto"`, a CPU budget too (ADR-0019). See
//! `guide/autolimiter.md` for the full design; the short version:
//!
//! - **Gate 1** (feed-forward, faber-internal): `Σ reservations + next ≤ budget`,
//!   debited at admission so a batch is counted before it ramps.
//! - **Gate 2** (feedback, external-aware): `MemAvailable ≥ next + headroom`, with
//!   an anti-flap freeze band — sees dev stacks the ledger can't.
//! - A job's **reservation** is its class's Docker `--memory` **cap** (runner +
//!   dind), so the ledger bounds the cohort's aggregate footprint and an
//!   over-hungry job OOMs in isolation.
//! - Under `[autolimit] reserve = "p75"` (ADR-0033) the ledger debits a smaller
//!   number than the cap — `min(cap, p75 × margin)` — while the container's limit
//!   stays the cap. A memory freeze ([`crate::freeze`]) and a fallback to max with
//!   a doubling cool-off ([`crate::reserve`]) catch the bet when it loses. Absent or
//!   `"max"`, every debit is the cap, as before.
//! - **CPU is reserved the same way** (ADR-0019), in millicores: each class learns
//!   a runner and a dind share, the runner's share is enforced as its `--cpus`
//!   quota, and a VM CPU-pressure gate (PSI) pauses admission when the host is
//!   saturated anyway. "CPU is compressible" held for correctness but not for time:
//!   a memory budget alone admitted more heavy jobs than the VM had cores, each
//!   sized its worker pools to every core, and jobs failed on their own timeouts.
//! - The **cap a container is launched with** is sized for the whole *cohort* of
//!   queued jobs the runner could be handed, not just the one it was minted for —
//!   GitHub, not faber, decides which job a JIT runner gets. See
//!   [`Limiter::sizing_for`].
//! - Caps are **per-class** and learned: `rolling-max(recent peaks) × margin`
//!   (raise-fast via the max, lower-slow as highs age out); an OOM force-bumps; an
//!   unlearned class profiles at a bounded ceiling; a cap over a budget fraction
//!   escalates to a warning instead of auto-applying. CPU shares learn by the same
//!   rule, with a throttled run standing in for an OOM. All of it lives in
//!   [`crate::learner`]; this module asks it what a class reserves.
//! - **Free disk** gates it too, once `[host] disk_admission_floor_gib` is set
//!   (ADR-0024): the Docker volume is measured every few seconds apart from any
//!   Docker call, and a job is admitted only if free space stays at or above the
//!   floor once two charges are taken off — those of the jobs admitted in the last
//!   ten minutes, and its own (ADR-0032 §1). One burst of admissions reads one
//!   figure, while a job's disk arrives over its first minutes. A job whose
//!   profile grants dind is charged 10 GiB, any other 3 GiB.
//! - **The machine** has a share too, once `[host] keep_memory_gib` / `keep_cpus`
//!   are stated (ADR-0021): Gate 1 and the CPU budget plan within what the share
//!   leaves CI of the machine, and admission pauses — macOS VM jobs included,
//!   and down to one job, never zero — while the machine reports memory
//!   pressure or its swap is growing (ADR-0032 §3). See [`crate::machine`].
//! - With that share declared, Gate 1's reserve is **measured** too (ADR-0021
//!   §3): the larger of `reserve_mib` and the 24-hour peak of what the VM uses
//!   beyond faber's own containers, sampled once a minute. See
//!   [`crate::cotenant`].
//!
//! A single serialized arbiter owns the ledger, so admission never races. It's
//! woken by job completion (`AdmissionGuard::drop`) and by a periodic memory-tick.
//!
//! Ahead of every gate sits the operator's **hold** (issue #66): a named, dated
//! stop on new admissions that survives restarts. Right behind it sits **pause**
//! (ADR-0023): transient and global, the operator's or the janitor's, and while it
//! lasts nothing new starts at all — no Docker admission, and no VM admission either.
//! And a refusal is never silent — each one is a [`Wait`] naming the gate that
//! said no, which a parked claim carries to the dashboard, and which a per-gate
//! tally counts for `/api/state` (issue #85, [`crate::parking`]).

mod admission;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::audit::now_ms;
use crate::config::{AutoLimitConfig, CpuConfig, DiskAdmission, HardCeiling, Hold};
use crate::cotenant::{self, CoTenantPeak, CoTenantView};
use crate::docker::{self, Limits};
use crate::host::{self, DiskReading, ShortOfRoom};
use crate::learner::{ClassViews, Learner, Outcome, Rules, Warning};
use crate::machine::{
    MachineHold, MachineReading, MachineShare, MachineSize, MachineState, MachineView,
    PressureLevel,
};
use crate::parking::{GateCount, GateTally};
use crate::reserve::{self, Fallback, ReserveMode, ReserveView, TripCause};
use crate::vm::admit::{
    self, docker_wall_refusal, MacosInput, SessionMode, VmRefusal, VmSession, WallGate,
    MACOS_VM_DISK_CHARGE_MIB,
};
use crate::vm::proto::{StopReason, VmKind, VmRecord, VmState};
use crate::vm::verify::{Standing, Summary};
use crate::wall::report::Judgement;
use admission::{decide, Decision, DiskGate, Facts, SetAside};

pub use crate::learner::{CapStatus, ClassCapView, FinishedRun, OomHeldView, Sizing};

/// A per-class key: `repo::workflow_id::job_name`. Stable across runs (matrix
/// cells stay distinct via `job_name`), immutable across renames (`workflow_id`).
pub fn class_key(repo: &str, workflow_id: u64, job_name: &str) -> String {
    format!("{repo}::{workflow_id}::{job_name}")
}

/// Millicores as a short core count for log lines and warnings: `4000` → `4`,
/// `1250` → `1.25`.
pub fn fmt_cores(mcpu: u64) -> String {
    let s = format!("{:.2}", mcpu as f64 / 1000.0);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// `available_mib` sentinel for "not probed yet / probe failing" — Gate 2 then
/// fails open (Gate 1 still bounds faber's own footprint).
const AVAILABLE_UNKNOWN: u64 = u64::MAX;
/// The [`crate::logline::Repeats`] key of the VM-larger-than-the-share warning.
const ENCROACHMENT_KEY: &str = "machine:encroachment";
/// The [`crate::logline::Repeats`] key of the failing VM-pressure probe.
const PRESSURE_PROBE_KEY: &str = "autolimiter:pressure-probe";
/// Consecutive failed availability probes before Gate 0 stops admitting.
///
/// The probe runs a throwaway container, so a failure alone does not say Docker is
/// down: a missing image fails it too. So after each failure faber asks the daemon
/// itself ([`docker::daemon_answers`]). Only a run of failures with no answer makes
/// Docker *unreachable* ([`Limiter::docker_reachable`]), the one state that can end
/// in a restart (ADR-0007). A run in which Docker answered is the probe's own fault
/// ([`Limiter::probe_fault`]): admission is refused all the same, for that reason.
///
/// Requiring a run keeps a transient miss from stalling CI. One success clears it.
const UNHEALTHY_AFTER: u32 = 3;
/// `cpu_pressure` sentinel for "no PSI reading" — CPU Gate 2 then fails open.
const PRESSURE_UNKNOWN: u64 = u64::MAX;
/// How often the memory-tick re-probes availability and re-checks waiters.
const MEM_TICK: Duration = Duration::from_secs(8);
/// How often (in ticks) to also re-probe the VM total and core count (tracks a
/// Docker resize).
const TOTAL_EVERY: u32 = 8;
/// Bounded wait between admission retries — a backstop so a missed wake only
/// costs a short delay, never a hang.
const ADMIT_RETRY: Duration = Duration::from_secs(1);
/// Warnings kept for the panel: one per class and kind, the newest last.
const WARN_CAP: usize = 20;
/// How often the disk loop re-reads free space on the Docker volume (ADR-0024
/// §1). The gate reads the stored figure, so this bounds how late it sees the
/// disk change.
const DISK_TICK: Duration = Duration::from_secs(10);
/// How much the co-tenant reserve in force must move before it is logged again
/// (ADR-0021 §3). The peak rises in small steps while a co-tenant ramps up.
const RESERVE_LOG_STEP_MIB: u64 = 512;

/// Cadence of the machine reading (ADR-0021 §1). Local `sysctl` or `/proc`
/// reads, independent of Docker, and frequent enough that 5 minutes of swap
/// growth is thirty readings.
const MACHINE_TICK: Duration = Duration::from_secs(10);
/// Cadence of the co-tenant sample (ADR-0021 §3). Each takes two `docker stats`
/// passes and a probe container, so it runs on a loop of its own rather than
/// stretching the memory-tick Gate 2 reads, and a minute is plenty for a 24-hour
/// peak of stacks that stay up for hours.
const COTENANT_TICK: Duration = Duration::from_secs(60);
/// How long a Docker admission keeps counting against free disk (ADR-0024 §1).
///
/// A job writes most of its disk in its first minutes — a dependency tarball
/// restored from its cache volume, then the workspace — and a free-space reading
/// taken as a batch is admitted sees none of it. On the incident host a batch of
/// admissions took about 2 GiB each within the first few minutes: the window
/// sits above that on purpose.
const DISK_RAMP_WINDOW_MS: u64 = 10 * 60 * 1000;
/// What a Docker job whose profile grants no daemon is charged against free disk,
/// from its own admission until [`DISK_RAMP_WINDOW_MS`] after it (ADR-0032 §1):
/// above the ≈2 GiB per job ADR-0024 measured, on purpose. A constant until faber
/// measures per-job disk, when a learned per-class figure can replace it the way
/// memory's is learned.
pub const DISK_CHARGE_MIB: u64 = 3 * 1024;
/// The same charge for a job whose profile grants dind (ADR-0013) — `Unstated`
/// included, since that grants too (ADR-0032 §1). Its daemon pulls and builds
/// images into a volume of its own: the job that filled a builder's disk in
/// October 2026 wrote gigabytes within minutes of starting.
pub const DISK_CHARGE_DIND_MIB: u64 = 10 * 1024;
/// Bound on the admissions remembered for their ramp charges, far past any
/// admission rate a host sustains for ten minutes, so the record cannot grow
/// without limit whatever the clock does.
const DISK_RAMP_CAP: usize = 256;
/// Ticket for a caller that isn't queued as a waiter, so the fairness set-aside
/// treats it as "never the head". Only reachable from tests, which drive
/// [`Limiter::try_admit`] directly rather than through [`Limiter::admit`].
#[cfg(test)]
const NO_TICKET: u64 = u64::MAX;

/// What admitting one job debits from the ledger: memory in MiB and CPU in
/// millicores (1000 = one core), both held for the job's life — and the disk it
/// is charged against free space while it ramps (ADR-0032 §1), which is held
/// only while the job runs, and ages out of [`DISK_RAMP_WINDOW_MS`].
///
/// The CPU half is debited whatever `autolimit.cpu` says, so the dashboard shows
/// what a host is committing before anyone turns the CPU gates on; only the gates
/// themselves wait for `cpu = "auto"`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reservation {
    pub mib: u64,
    pub mcpu: u64,
    /// The disk gate's charge for this job, in MiB: [`DISK_CHARGE_DIND_MIB`] when
    /// its profile grants dind, [`DISK_CHARGE_MIB`] otherwise. Zero for an
    /// adoption, which is not an admission and adds nothing to the ramp.
    pub disk_mib: u64,
    /// What `mib` would have been under ADR-0033's p75 reservation: measured, never
    /// debited. The ledger reads `mib` only; this rides along so the dashboard can
    /// total what the running jobs would hold under `"p75"` (rollout step 1).
    /// Equal to `mib` wherever no p75 figure exists (an adoption, a profiling
    /// class).
    pub shadow_mib: u64,
    /// The same for ADR-0066's p90 reservation, `min(cap, p90 × 1.1)`: measured,
    /// never debited, equal to `mib` wherever no p90 figure exists.
    pub shadow_p90_mib: u64,
}

/// A memory-only reservation — the shape every admission had before ADR-0019, so
/// the ledger tests written against it still read as what they test. Its disk
/// charge is a light job's (ADR-0032 §1), which is what the disk gate's tests
/// built on it were written for.
#[cfg(test)]
impl From<u64> for Reservation {
    fn from(mib: u64) -> Self {
        Self {
            mib,
            mcpu: 0,
            disk_mib: DISK_CHARGE_MIB,
            shadow_mib: mib,
            shadow_p90_mib: mib,
        }
    }
}

/// What a job is charged against free disk while it ramps (ADR-0032 §1): more
/// when its profile grants a daemon, which pulls and builds images into a volume
/// of its own. The grant is the profile's, so every class in one sizing cohort is
/// charged alike, whichever of them GitHub hands the runner.
pub(crate) fn disk_charge_mib(dind: bool) -> u64 {
    if dind {
        DISK_CHARGE_DIND_MIB
    } else {
        DISK_CHARGE_MIB
    }
}

/// Which learner a panel warning came from. A class can be held on memory and
/// on CPU at once, and each clears on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WarnKind {
    Memory,
    Cpu,
}

/// A panel warning's identity: the class key and the learner that held it.
type WarnKey = (String, WarnKind);

/// The panel's warnings, the newest last.
type Warnings = VecDeque<(WarnKey, String)>;

/// A panel warning as the snapshot serves it: `key` is `memory:<class>` or
/// `cpu:<class>`, stable across restarts; `text` is the message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WarningItem {
    pub key: String,
    pub text: String,
}

/// The [`crate::logline::Repeats`] key of a class's hold warning of `kind`.
fn hold_key(class: &str, kind: WarnKind) -> String {
    format!("class-hold:{kind:?}:{class}")
}

/// Log a warning and keep it for the panel, replacing the class's earlier
/// warning of the same kind: a class held run after run is one warning, not
/// a list that buries every other class. The log gets it once per hold, and
/// hourly while it stands, not once per run: its figures move with every run,
/// so only a change in its wording (a learned hold turning into an OOM one)
/// logs it again, and the panel carries the current text.
fn push_warning(w: &mut Warnings, class: &str, kind: WarnKind, msg: String) {
    let wording = crate::logline::wording(&msg);
    if crate::logline::repeats().fresh(&hold_key(class, kind), &wording, std::time::Instant::now())
    {
        warn!("{msg}");
    }
    w.retain(|((c, k), _)| !(c == class && *k == kind));
    w.push_back(((class.to_string(), kind), msg));
    while w.len() > WARN_CAP {
        w.pop_front();
    }
}

/// Drop a class's warning of this kind: the learner or a pin no longer holds it.
fn clear_warning(w: &mut Warnings, class: &str, kind: WarnKind) {
    crate::logline::repeats().cleared(&hold_key(class, kind));
    w.retain(|((c, k), _)| !(c == class && *k == kind));
}

#[derive(Default)]
struct Inner {
    /// Sum of reservations of admitted-and-running Docker jobs.
    reserved_mib: u64,
    /// What the same jobs would hold under ADR-0033's p75 reservation. Measured
    /// beside the ledger, read by nothing that admits.
    shadow_reserved_mib: u64,
    /// The same for ADR-0066's p90 reservation.
    shadow_reserved_p90_mib: u64,
    /// The CPU half of the same sum, in millicores. Tracked in every CPU mode.
    reserved_mcpu: u64,
    /// Count of admitted-and-running Docker jobs (for the hard ceiling + readout).
    docker_inflight: usize,
    /// How many of `docker_inflight` were admitted as light extras beside a
    /// machine hold's one job (ADR-0021, amendment of 2026-11-28). Under this
    /// lock, beside the floor's count, so two claims arriving at once cannot
    /// both take the last place.
    light_extras: usize,
    /// How many of the jobs holding a slot (Docker and macOS VM) are known to
    /// belong to each repository, lowercased (#80). A job whose repository was
    /// never told (an adoption) is absent, so a count short of the running total
    /// reads as "not all of one repository".
    repo_running: BTreeMap<String, usize>,
    /// Gate 2 freeze hysteresis: once available < headroom, stay frozen until it
    /// climbs back above headroom + band.
    frozen: bool,
    /// CPU Gate 2 freeze hysteresis: set once VM CPU pressure reaches
    /// `pause_pressure`, cleared once it falls to `resume_pressure`.
    cpu_frozen: bool,
    /// Parked admission requests: ticket → reservation. Tickets are monotonic, so
    /// the first entry is the longest-waiting request — the fairness "head" whose
    /// memory and CPU younger waiters may not occupy. Entries are removed on
    /// admission and on cancel (the `WaiterTicket` guard), so this is the live
    /// parked set.
    waiters: BTreeMap<u64, Reservation>,
    /// Tickets of parked claims from a priority repo (ADR-0036), a subset of
    /// `waiters`. The head is the oldest of these when there is one, else the
    /// oldest waiter: empty means today's strict first-come-first-served.
    priority_tickets: BTreeSet<u64>,
    /// Tickets of parked claims demoted as likely wasted (ADR-0063 §5), a subset
    /// of `waiters` disjoint from `priority_tickets`. They rank below every other
    /// claim, in their own ticket order.
    waste_tickets: BTreeSet<u64>,
    /// Next ticket to hand out.
    next_ticket: u64,
    /// The disk gate's inputs (ADR-0024 §1). Under this lock, beside the ledger,
    /// so an admission and the ramp entry it adds are one step: two claims can
    /// never both pass the gate on room only one of them will get.
    disk: DiskLedger,
    /// What VMs add to admission (ADR-0026 slice 8b). Under this lock, beside the
    /// disk ledger, so a VM job's count and its disk charge are one step.
    vm: VmLedger,
}

impl Inner {
    /// The fairness set-aside against the claim holding `ticket`: unless it *is*
    /// the longest-waiting caller, the head's reservation is off-limits, so freed
    /// memory accumulates toward it instead of being taken by whoever happens to
    /// fit. Only the head is protected, so smaller jobs still fill whatever room is
    /// left beyond it.
    ///
    /// A head that cannot fit the whole budget is unsatisfiable and is *not* set
    /// aside — protecting it would wedge the pool for everyone, forever. That
    /// goes for its CPU too: it is never admitted, so CPU held for it is idle.
    ///
    /// The head's CPU is set aside clamped to the CPU budget, exactly as CPU Gate
    /// 1 clamps its need — so a CPU-heavy head is protected until the ledger has
    /// drained enough for it to run, alone if it must, and never wedges.
    ///
    /// The head is the oldest waiter of the highest tier (ADR-0036): the oldest
    /// priority claim if any is parked, else the oldest claim not demoted as
    /// likely wasted, else the oldest demoted one (ADR-0063 §5). With no
    /// priority repos declared and nothing demoted that is the first entry,
    /// exactly as before.
    fn set_aside(&self, ticket: u64, p75: bool, budget_mib: u64, cpu_budget: u64) -> SetAside {
        let head = self
            .priority_tickets
            .iter()
            .next()
            .and_then(|t| self.waiters.get_key_value(t))
            .or_else(|| {
                self.waiters
                    .iter()
                    .find(|(t, _)| !self.waste_tickets.contains(t))
            })
            .or_else(|| self.waiters.iter().next());
        let head_is_priority = head.is_some_and(|(h, _)| self.priority_tickets.contains(h));
        let priority = head_is_priority && !self.priority_tickets.contains(&ticket);
        let (mib, mcpu) = match head {
            Some((&head, res)) if head != ticket && debit_mib(res, p75) <= budget_mib => {
                (debit_mib(res, p75), res.mcpu.min(cpu_budget))
            }
            _ => (0, 0),
        };
        SetAside {
            mib,
            mcpu,
            priority,
        }
    }
}

/// The VM half of admission (ADR-0026): the wall's verdict, whether Docker is
/// behind it, and what macOS VM jobs and the Linux VM hold.
#[derive(Default)]
struct VmLedger {
    /// The wall's latest judgement. Starts [`WallGate::Unread`], which refuses.
    wall: WallGate,
    /// When it was judged (epoch ms): an `Open` older than
    /// [`admit::WALL_MAX_AGE_MS`] reads as red, so a dead poller fails closed.
    wall_at_ms: u64,
    /// The macOS VM session's supervisor (ADR-0051). [`VmSession::NotRequired`]
    /// until [`Limiter::require_vm_session`]: a host whose record names no
    /// session account keeps admitting as before.
    session: VmSession,
    /// The session account's reboot mode, from the record, for the words of
    /// a refusal.
    session_mode: SessionMode,
    /// Docker runs in the Linux VM faber owns, so Docker admission needs the wall
    /// too. Off by default: Docker Desktop's jobs are not behind it, and a host
    /// that never installed the wall must not lose Docker admission to a release
    /// that added it (AGENTS.md).
    wall_required: bool,
    /// macOS VM jobs holding a slot ([`VmRun`]).
    macos_running: usize,
    /// What those jobs are charged against the share, MiB: the sum of each
    /// [`VmRun`]'s own charge ([`admit::vm_charge_mib`]), not a count times one
    /// figure (#21).
    macos_charged_mib: u64,
    /// The largest `macos-vm` profile's memory, MiB, read from the config at
    /// boot; zero when there is none. Sizes the macOS allowance of the
    /// encroachment warning.
    largest_macos_profile_mib: u64,
    /// The long-lived Linux VM's memory, MiB, reserved inside the machine share.
    linux_vm_mib: u64,
    /// Whether a `macos-vm` profile is configured, so a macOS VM can start here
    /// at all. Without one the share holds nothing back for macOS VMs.
    runs_macos_vms: bool,
    /// The per-host VM layout (ADR-0051): the macOS class's cap and what each of
    /// its VMs takes of the share. Defaults to Apple's two at 8 GiB each.
    layout: crate::config::VmLayout,
    /// While a switched-off Linux VM waits for the docker jobs left in it
    /// (ADR-0051, [`crate::vm::engine::keep_off`]): the `/api/state` notice.
    linux_vm_waiting: Option<String>,
    /// The supervisor's latest list of VMs, for `/api/state` only: nothing here
    /// gates admission.
    vms: Vec<VmRow>,
    /// When each kind's supervisor list last answered (epoch ms), for
    /// `vm.listed_age_s`. A kind is absent until its supervisor has answered.
    listed_at_ms: HashMap<VmKind, u64>,
    /// The Linux VM's size `(vCPUs, MiB)` from `[linux_vm]`, set at boot where the
    /// engine runs. Its row carries it: the one Linux VM is always started at the
    /// engine's size (popover/vms/anatomy.md O1).
    linux_vm_size: Option<(u8, u32)>,
    /// Whether each VM image matches the pinned one, for `/api/state` only.
    images: ImagesView,
    /// Whether macOS jobs need a verified golden image (ADR-0049 §7): set at boot
    /// on a host with a `macos-vm` profile. Off by default, so a limiter told
    /// nothing of images gates none.
    golden_required: bool,
    /// How each golden image stands, by name. An image absent here is
    /// [`Standing::Unknown`], which refuses once `golden_required`.
    golden: BTreeMap<String, Standing>,
    /// Each verified image's identity and where it lives: admission re-checks it
    /// every time ([`crate::vm::verify::Identity`]), so an image changed since its
    /// pass is refused at once.
    golden_pins: BTreeMap<String, (std::path::PathBuf, crate::vm::verify::Identity)>,
    /// What the runner-image loader last found wrong (ADR-0026, "The runner
    /// image moves first"), for `/api/state` only; `None` while nothing is.
    runner_image: Option<String>,
}

/// A macOS VM job counted against the class cap, the share and the disk floor;
/// released on drop, which wakes the claims waiting on any of them.
pub struct VmRun {
    limiter: Arc<Limiter>,
    /// This admission's entry in the disk ledger. `None` for an adopted VM, which
    /// is not an admission and adds nothing to the ramp (ADR-0024 §1).
    ramp: Option<u64>,
    /// What this VM is charged against the share, MiB (#21); returned on drop.
    charge_mib: u64,
    /// The repository told with [`Self::for_repo`] (#80).
    repo: Option<String>,
}

impl VmRun {
    /// Say which repository this job serves ([`AdmissionGuard::for_repo`]).
    pub fn for_repo(mut self, repo: &str) -> Self {
        self.repo = Some(self.limiter.count_repo(repo));
        self
    }

    /// The macOS VM supervisor this admission was let through to did not answer
    /// when its VM was to start, `why` (#393). Where the "no VM session" gate is
    /// in force (ADR-0051) it closes at once, so the claims behind this one wait
    /// for the next probe's handshake rather than each meeting the same closed
    /// socket, and this answers `true`. `false`, and nothing changed, where
    /// nothing is gated: there the gap is no session's, and stays a fault.
    pub fn session_lost(&self, why: String) -> bool {
        let gated = self.limiter.inner.lock().unwrap().vm.session != VmSession::NotRequired;
        if gated {
            self.limiter
                .set_vm_session_from(|mode, before| admit::session_lost(before, mode, why));
        }
        gated
    }
}

impl Drop for VmRun {
    fn drop(&mut self) {
        {
            let mut inner = self.limiter.inner.lock().unwrap();
            inner.vm.macos_running = inner.vm.macos_running.saturating_sub(1);
            inner.vm.macos_charged_mib = inner.vm.macos_charged_mib.saturating_sub(self.charge_mib);
            if let Some(repo) = &self.repo {
                uncount_repo(&mut inner.repo_running, repo);
            }
            if let Some(ramp) = self.ramp {
                inner.disk.release(ramp);
            }
        }
        self.limiter.wake.notify_waiters();
    }
}

/// Take one job off `repo`'s count in [`Inner::repo_running`].
fn uncount_repo(counts: &mut BTreeMap<String, usize>, repo: &str) {
    if let Some(n) = counts.get_mut(repo) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            counts.remove(repo);
        }
    }
}

/// What the disk gate reads (ADR-0024 §1): the operator's floor, the latest
/// measurement of the Docker volume, and the recent admissions still counted as
/// writing their first gigabytes.
#[derive(Clone, Default)]
struct DiskLedger {
    admission: DiskAdmission,
    /// The latest *successful* reading of the host volume. A failed one replaces
    /// nothing, so this ages out rather than vanishing (see
    /// [`Limiter::observe_disk_free`]). On a macOS SYSTEM host it is the Mac's
    /// volume holding the VM disks, and on its own it gates macOS VM jobs and
    /// revival.
    reading: Option<DiskReading>,
    /// The latest successful reading of the Linux VM's disk, where Docker's data
    /// root is, on a host that has one (#410). Ages out as `reading` does.
    vm: Option<DiskReading>,
    /// Why the last attempt to read the Linux VM's disk failed, while it did.
    /// Surfaced, and never acted on: the gate falls back to `reading`.
    vm_unreadable: Option<String>,
    /// Each recent Docker admission, oldest first: when it was made and what it
    /// was charged. Each keeps its own charge, so a window holding dind and light
    /// jobs at once sums what each was charged (ADR-0032 §1). Recorded in every
    /// mode, so the dashboard shows what a floor would hold before anyone sets
    /// one. An adoption is not an admission and is not in it: its container ran
    /// before the restart, and how far into its first minutes it is, nothing here
    /// knows.
    ramp: VecDeque<Ramping>,
    /// The id the next admission's ramp entry gets, so the guard that admission
    /// returns can give its own entry back (#89).
    next_ramp: u64,
    /// Whether the last reading found the gate closed to every job, so a crossing
    /// is logged once rather than every tick.
    closed: bool,
}

/// One admission still counted against free disk (ADR-0032 §1).
#[derive(Debug, Clone, Copy)]
struct Ramping {
    /// Which admission this is, for [`DiskLedger::release`].
    id: u64,
    /// When it was admitted (epoch ms).
    at_ms: u64,
    /// What it was charged (MiB): [`DISK_CHARGE_DIND_MIB`] or [`DISK_CHARGE_MIB`].
    charge_mib: u64,
    /// The fresh reading of the volume it writes to, as it was admitted: what
    /// [`DiskLedger::held_against`] measures its writes from. None when there was
    /// no fresh reading, and then the whole charge stands for its window.
    baseline: Option<DiskReading>,
}

impl DiskLedger {
    /// The reading a Docker job is gated on: the tighter of the host volume and
    /// the Linux VM's disk while both are evidence (#410). Docker's data root is
    /// in the VM, and the VM's disk file is on the host volume, so a job can run
    /// either out.
    fn docker_reading(&self, now_ms: u64) -> Option<DiskReading> {
        host::tighter(self.reading, self.vm, now_ms)
    }

    /// The admissions still inside [`DISK_RAMP_WINDOW_MS`] at `now_ms`, against
    /// the reading a Docker job is gated on: how many, and what they have yet to
    /// write between them.
    fn held(&self, now_ms: u64) -> (usize, u64) {
        self.held_against(now_ms, self.docker_reading(now_ms))
    }

    /// The admissions still inside [`DISK_RAMP_WINDOW_MS`] at `now_ms`: how many,
    /// and what they have yet to write against `reading` — their charges, less
    /// what the volume has lost since they were admitted.
    ///
    /// A charge stands for disk a job has not written *yet*. Once the job writes
    /// it, `reading` already shows it gone, and holding the whole charge on top
    /// counts the same gigabytes twice: on a small Linux VM disk that held three
    /// or four jobs' worth of room for ten minutes and admitted in batches. So the
    /// drop in free space since the oldest admission measured on this volume is
    /// taken off the charges of it and every later one on the volume, down to
    /// zero. That is the gate judging free space as it was before the window
    /// started writing, less every charge in it, or as it is now if that is less.
    /// What else wrote in the window (an older job, an image pull) is credited to
    /// the window too; it was never charged, and once the window ends the reading
    /// counts it in full.
    fn held_against(&self, now_ms: u64, reading: Option<DiskReading>) -> (usize, u64) {
        let live: Vec<&Ramping> = self
            .ramp
            .iter()
            .filter(|r| now_ms.saturating_sub(r.at_ms) < DISK_RAMP_WINDOW_MS)
            .collect();
        let charged = live
            .iter()
            .fold(0u64, |mib, r| mib.saturating_add(r.charge_mib));
        let written = reading
            .filter(|now| now.fresh_free_mib(now_ms).is_some())
            .and_then(|now| {
                let on_volume = |r: &&&Ramping| r.baseline.is_some_and(|b| b.volume == now.volume);
                let first = live.iter().find(on_volume)?.baseline?;
                let creditable = live
                    .iter()
                    .filter(on_volume)
                    .fold(0u64, |mib, r| mib.saturating_add(r.charge_mib));
                Some(first.free_mib.saturating_sub(now.free_mib).min(creditable))
            })
            .unwrap_or(0);
        (live.len(), charged - written)
    }

    /// The gate's refusal at `now_ms` of a job charged `charge_mib`, if it
    /// refuses: the floor is on, the reading is fresh, and free space less what
    /// the window holds *and* less the job's own charge is below the floor
    /// (ADR-0032 §1). Before the job's own charge was taken, a job admitted alone
    /// was charged nothing, and a dind job got in with free space barely over the
    /// floor.
    fn refusal(&self, now_ms: u64, charge_mib: u64) -> Option<Wait> {
        self.admission.floor_gib()?;
        let (ramping, held_mib) = self.held(now_ms);
        host::short_of_room(
            self.admission,
            self.docker_reading(now_ms),
            held_mib.saturating_add(charge_mib),
            now_ms,
        )
        .map(|short| Wait::Disk {
            free_mib: short.free_mib,
            volume: short.volume,
            ramping,
            held_mib,
            charge_mib,
            floor_gib: short.floor_gib,
        })
    }

    /// Count one admission made at `now_ms` and charged `charge_mib`, against
    /// `baseline`, the reading of the volume it writes to, forgetting those that
    /// have had the whole window to write. The id names its entry for
    /// [`Self::release`].
    fn admitted(&mut self, now_ms: u64, charge_mib: u64, baseline: Option<DiskReading>) -> u64 {
        self.ramp
            .retain(|r| now_ms.saturating_sub(r.at_ms) < DISK_RAMP_WINDOW_MS);
        let id = self.next_ramp;
        self.next_ramp += 1;
        self.ramp.push_back(Ramping {
            id,
            at_ms: now_ms,
            charge_mib,
            baseline: baseline.filter(|r| r.fresh_free_mib(now_ms).is_some()),
        });
        while self.ramp.len() > DISK_RAMP_CAP {
            self.ramp.pop_front();
        }
        id
    }

    /// Give back the charge of admission `id`: its job is over, or never started
    /// a container, so it will write nothing more (#89, #161). A no-op once the
    /// entry has aged out or was already given back.
    fn release(&mut self, id: u64) {
        self.ramp.retain(|r| r.id != id);
    }

    /// The gate as the dashboard reads it. `parked` is every parked claim's own
    /// charge, longest-waiting first: the first of them the gate refuses is the
    /// charge it is holding a claim back for.
    fn view(&self, now_ms: u64, parked: impl IntoIterator<Item = u64>) -> DiskView {
        let (ramping, held_mib) = self.held(now_ms);
        let reading = self.docker_reading(now_ms);
        DiskView {
            mode: self.admission.as_str(),
            floor_gib: self.admission.floor_gib(),
            free_mib: reading.map(|r| r.free_mib),
            volume: reading.map(|r| r.volume),
            reading_age_s: reading.map(|r| r.age_ms(now_ms) / 1000),
            fresh: reading.is_some_and(|r| r.fresh_free_mib(now_ms).is_some()),
            host_free_mib: self.reading.map(|r| r.free_mib),
            vm_free_mib: self.vm.map(|r| r.free_mib),
            vm_reading_age_s: self.vm.map(|r| r.age_ms(now_ms) / 1000),
            vm_unreadable: self.vm_unreadable.clone(),
            ramping,
            held_mib,
            charge_mib: parked
                .into_iter()
                .find(|&charge| self.refusal(now_ms, charge).is_some()),
            closed: self.refusal(now_ms, DISK_CHARGE_MIB).is_some(),
            vm_grow: crate::vm::grow::global().view(),
        }
    }
}

/// Who paused faber (ADR-0023). Either way nothing new starts until it resumes —
/// no Docker admission, no VM admission — and running jobs finish. The two differ
/// only in who may lift the pause and in what a parked claim says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pause {
    /// The operator: `POST /api/pause`, or Pause in the dashboard or the tray.
    Operator,
    /// The janitor, for the length of a bulk reclamation (ADR-0007): reclaiming
    /// disk, or evicting cold runner-image variants.
    Reclaim,
}

/// One memory-tick reading of the VM's `MemAvailable`, as the memory freeze
/// (ADR-0033 §3) decides on it: `None` when the probe failed. `seq` counts
/// readings, so a watcher that missed some still knows it is looking at a new one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemReading {
    pub seq: u64,
    pub available_mib: Option<u64>,
    pub at_ms: u64,
}

/// The most memory, MiB, a light extra's cap may set its container to: the
/// claims a machine hold may admit beside its one job (ADR-0021, amendment of
/// 2026-11-28). A constant, not a key, as that ADR's figures are.
pub const LIGHT_EXTRA_MAX_MIB: u64 = 1024;

/// How long a claim parks before faber says so out loud (#80): one `warn` line
/// for any gate, and, at a machine hold with only its own repository's jobs
/// holding the floor, the possible wait-on cycle in `waiting.detail`. A
/// constant, as [`LIGHT_EXTRA_MAX_MIB`] is.
pub const PARKED_LONG_MS: u64 = 10 * 60 * 1000;

/// How many light extras may run at once beside a machine hold's one job
/// (ADR-0021, amendment of 2026-11-28).
pub const LIGHT_EXTRAS_MAX: usize = 2;

/// Whether a claim capped at `mib` may run as a light extra while a machine
/// hold has `running` jobs in (Docker and macOS VM), `extras` of them extras
/// already. It must be light, there must be a place left, and a job that is
/// not an extra must still run: once only extras are left, the next claim
/// waits for them and then takes the floor, so a heavy claim waits at most as
/// long as the extras already running, never behind a stream of new ones.
fn light_extra_fits(mib: u64, running: usize, extras: usize) -> bool {
    mib <= LIGHT_EXTRA_MAX_MIB && extras < LIGHT_EXTRAS_MAX && running > extras
}

/// What [`Limiter::try_admit_charged`] hands back on a pass.
struct Admitted {
    /// The admission's entry in the disk ledger, which its guard gives back
    /// when its job ends (#89, #161).
    ramp: u64,
    /// The reservation as debited: its `mib` is the p75 reservation while
    /// `"p75"` is in force (ADR-0033 §1), the cap otherwise.
    reservation: Reservation,
    /// Admitted as a light extra beside a machine hold's one job.
    extra: bool,
}

/// The part of admission's [`Facts`] that is read before `inner` is taken
/// ([`Limiter::preset`]).
struct Preset {
    p75: bool,
    held: Option<String>,
    paused: Option<Pause>,
    grow_hold: bool,
    headroom_mib: u64,
    band_mib: u64,
    ceiling: Option<usize>,
    cpu: CpuConfig,
}

/// What the ledger debits for `res` (ADR-0033 §1): its cap, or its p75 shadow
/// while `"p75"` is in force. A reservation with no p75 figure (`shadow_mib` 0)
/// debits its cap.
fn debit_mib(res: &Reservation, p75: bool) -> u64 {
    if p75 && res.shadow_mib > 0 {
        res.shadow_mib.min(res.mib)
    } else {
        res.mib
    }
}

/// The autolimiter. Held behind an `Arc` (the guard credits back on drop).
pub struct Limiter {
    cfg: RwLock<AutoLimitConfig>,
    /// `MemTotal − reserve`, in MiB. Recomputed when the reserve changes or the
    /// VM total is re-probed.
    budget_mib: AtomicU64,
    /// Last probed VM total (MiB), so a reserve change can recompute the budget.
    mem_total_mib: AtomicU64,
    /// The VM's core count (`docker info`), `0` until probed. Unknown skips CPU
    /// Gate 1 and applies no `--cpus` quota: memory still bounds admission.
    ncpu: AtomicU64,
    /// `ncpu × 1000 × overcommit − reserve_cpus × 1000` millicores, saturating at
    /// zero. Recomputed alongside `budget_mib`.
    cpu_budget_mcpu: AtomicU64,
    /// Last VM CPU PSI `some avg60` in hundredths of a percent, or
    /// [`PRESSURE_UNKNOWN`].
    cpu_pressure: AtomicU64,
    /// ADR-0011 §5: while set, Gate 1 refuses everything.
    ///
    /// Raised at startup on a host with a Docker profile and lowered only once
    /// adoption has enumerated what is already running. Admitting before that
    /// would spend a budget whose ledger still reads zero while real containers
    /// hold real memory — the same over-admission ADR-0007 exists to stop, just
    /// arriving through ignorance rather than through a dead daemon.
    ///
    /// Default *false*: a `Limiter` is not born waiting for anything, so nothing
    /// that constructs one without an adoption pass (every test, a host with no
    /// Docker profile) is affected. `main` raises it deliberately.
    adoption_pending: AtomicBool,
    /// The operator's hold (issue #66): while set, no new Docker job is admitted,
    /// whatever the gates below would say. Adoption ignores it — a running
    /// container is not an admission.
    hold: Mutex<Option<Hold>>,
    /// A grow of the Linux VM's disk is restarting it (ADR-0061 §3): no new
    /// Docker job is admitted, and a parked claim says why. macOS VM jobs are not
    /// held, and the operator's hold stays the operator's.
    grow_hold: AtomicBool,
    /// Who has paused faber, if anyone (ADR-0023). While set nothing is admitted,
    /// Docker or VM. It is the only pause flag: the orchestrator's pause is this
    /// one, so claiming and admission can never disagree about whether faber is
    /// paused. Adoption ignores
    /// it, as it does the hold.
    pause: watch::Sender<Option<Pause>>,
    /// The machine faber runs on and the share declared for it (ADR-0021).
    /// Locked last: [`Self::facts`] reads it while `inner` is held, so nothing may
    /// take `inner` or `cfg` while it holds this.
    machine: Mutex<MachineState>,
    /// Why the machine is holding admission, if it is: its memory pressure or
    /// growing swap. A channel rather than a flag so that a wait can hear the
    /// hold lift ([`Limiter::machine_signal`]).
    machine_hold: watch::Sender<Option<MachineHold>>,
    /// `[host] machine_hold_light_extras`: whether a machine hold admits light
    /// extras beside its one job ([`light_extra_fits`]). Off unless stated.
    light_extras_on: AtomicBool,
    /// Where the co-tenant window is kept across restarts (ADR-0021 §3). `None`
    /// until [`Limiter::restore_cotenant`] names it, which only `main`'s path
    /// does: a test never writes the operator's file.
    cotenant_path: Mutex<Option<PathBuf>>,
    /// The co-tenant reserve last logged, so only a real move is logged.
    reserve_logged: AtomicU64,
    /// Per-gate counters of every claim parked since this process started (issue
    /// #85). Each claim's parking cell counts into it.
    gates: Arc<GateTally>,
    /// Last probed `MemAvailable` (MiB), or [`AVAILABLE_UNKNOWN`].
    available_mib: AtomicU64,
    /// Consecutive availability-probe failures in which Docker itself did not
    /// answer either; at [`UNHEALTHY_AFTER`] Gate 0 treats Docker as unreachable
    /// and refuses admission.
    probe_misses: AtomicU32,
    /// The run of failed probes, whoever was at fault ([`Limiter::probe_fault`]).
    /// Never held while another lock is taken.
    probe_failures: Mutex<ProbeFailures>,
    /// Why faber's Linux VM is not serving Docker (ADR-0026), from the engine
    /// driver ([`crate::vm::engine`]); `None` while it is in service, and always on
    /// a host without one. Gate 0 refuses while it is set.
    engine_fault: Mutex<Option<String>>,
    inner: Mutex<Inner>,
    /// What is known per job class. It has a lock of its own, always the last taken.
    learner: Learner,
    /// The panel's warnings, keyed by class and kind: a class that warns again
    /// replaces its entry rather than adding one, and loses it once the learner
    /// or a pin no longer holds it. Held across a call into the learner that can
    /// raise or clear one, so that two runs of a class cannot apply theirs out of
    /// the order they were learned in.
    warnings: Mutex<Warnings>,
    wake: tokio::sync::Notify,
    /// The p75 fallback (ADR-0033 §4). Locked on its own, never while `inner` is
    /// held.
    fallback: Mutex<Fallback>,
    /// Fallback trips and re-arms the probe loop saw, waiting for the memory
    /// freeze loop to audit them.
    reserve_events: Mutex<Vec<reserve::Event>>,
    /// Changes of the machine's pressure level and swap holds, waiting to be
    /// audited as `machine` lines.
    machine_events: Mutex<Vec<crate::machine::MachineEvent>>,
    /// Every memory-tick reading, for the memory freeze to decide on (§3).
    readings: watch::Sender<MemReading>,
}

/// A shared service server's memory (ADR-0046 §7), held while the server runs
/// and charged to no job. It debits the Docker budget like an admitted job's
/// reservation, so admission sees the server's memory as spent, but it is not a
/// job: it does not touch `docker_inflight`, so it takes no slot under the
/// concurrency ceiling and does not keep the host from reading as idle. Credited
/// back, and the parked claims woken, on drop.
pub struct ServiceHold {
    limiter: Arc<Limiter>,
    mib: u64,
}

impl Drop for ServiceHold {
    fn drop(&mut self) {
        {
            let mut inner = self.limiter.inner.lock().unwrap();
            inner.reserved_mib = inner.reserved_mib.saturating_sub(self.mib);
        }
        self.limiter.wake.notify_waiters();
    }
}

/// Held for a job's lifetime; releases its reservation back to the ledger on drop.
///
/// The disk charge is for what the job writes in its first minutes, so it stands
/// for the ramp window only while the job runs. The guard drops once the backend
/// has torn the job's containers down, and the charge goes back with its memory
/// (#161): what the job wrote is then in the free-space reading or freed by the
/// teardown, and keeping the charge counted it twice. Short jobs closed the gate
/// with plenty of space free. The same holds for a provision that failed or
/// bailed before any container existed (#89): a burst of failed
/// `generate-jitconfig` calls held 3 GiB each for ten minutes and closed the
/// gate on a near-empty disk.
pub struct AdmissionGuard {
    limiter: Arc<Limiter>,
    reservation: Reservation,
    /// This admission's entry in the disk ledger. `None` for an adoption, which
    /// was never charged.
    ramp: Option<u64>,
    /// The ticket this admission queued on. `None` for an adoption, which never
    /// queued.
    ticket: Option<u64>,
    /// Admitted as a light extra beside a machine hold's one job, so it leaves
    /// [`Inner::light_extras`] as well as the inflight count. Never for an
    /// adoption, which counts as a job of its own.
    extra: bool,
    /// The repository told with [`Self::for_repo`], counted in
    /// [`Inner::repo_running`] until the guard drops.
    repo: Option<String>,
}

impl AdmissionGuard {
    /// Say which repository this job serves, so a claim parked at a machine hold
    /// can tell that every job holding the floor is its own (#80).
    pub fn for_repo(mut self, repo: &str) -> Self {
        self.repo = Some(self.limiter.count_repo(repo));
        self
    }

    /// The ticket this admission queued on, which a demote keeps (ADR-0063 §5).
    pub fn ticket(&self) -> Option<u64> {
        self.ticket
    }

    /// What this admission debits: `mib` is what the ledger holds for it — the
    /// cap, or the p75 reservation under `"p75"` (ADR-0033 §1) — and so what its
    /// `org.faber.reserved-mib` label must say for an adoption to re-charge it.
    pub fn reservation(&self) -> Reservation {
        self.reservation
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        {
            let mut inner = self.limiter.inner.lock().unwrap();
            inner.reserved_mib = inner.reserved_mib.saturating_sub(self.reservation.mib);
            inner.shadow_reserved_mib = inner
                .shadow_reserved_mib
                .saturating_sub(self.reservation.shadow_mib);
            inner.shadow_reserved_p90_mib = inner
                .shadow_reserved_p90_mib
                .saturating_sub(self.reservation.shadow_p90_mib);
            inner.reserved_mcpu = inner.reserved_mcpu.saturating_sub(self.reservation.mcpu);
            inner.docker_inflight = inner.docker_inflight.saturating_sub(1);
            if self.extra {
                inner.light_extras = inner.light_extras.saturating_sub(1);
            }
            if let Some(repo) = &self.repo {
                uncount_repo(&mut inner.repo_running, repo);
            }
            if let Some(id) = self.ramp {
                inner.disk.release(id);
            }
        }
        // A freed reservation may let a waiter in — re-check every parked admit.
        self.limiter.wake.notify_waiters();
    }
}

/// Where a claim queues: the tier that decides who is the head (ADR-0036,
/// ADR-0063 §5). Every gate binds every tier alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rank {
    /// A repo on `[autolimit] priority_repos`: ahead of everything else.
    Priority,
    /// Every other claim.
    Normal,
    /// Demoted as likely wasted: below every other claim, on `ticket`, the one
    /// it took when it first queued, so demoted claims keep their order.
    Waste { ticket: u64 },
}

/// A place in the admission queue, held for as long as a caller is parked in
/// [`Limiter::admit`]. Dropping it leaves the queue — which must happen on the
/// cancel path too (the `admit` future is dropped when a claim is reclaimed while
/// parked), or a vanished waiter would keep set-aside memory reserved forever.
struct WaiterTicket {
    limiter: Arc<Limiter>,
    id: u64,
}

impl Drop for WaiterTicket {
    fn drop(&mut self) {
        let mut inner = self.limiter.inner.lock().unwrap();
        inner.waiters.remove(&self.id);
        inner.priority_tickets.remove(&self.id);
        inner.waste_tickets.remove(&self.id);
        drop(inner);
        // The head may have just left: younger waiters can stop setting its
        // reservation aside, so re-check every parked admit.
        self.limiter.wake.notify_waiters();
    }
}

impl Limiter {
    pub fn new(cfg: AutoLimitConfig, pinned: &HashMap<String, Limits>) -> Arc<Self> {
        let learner = Learner::new(&Rules::of(&cfg), pinned);
        Arc::new(Self {
            cfg: RwLock::new(cfg),
            budget_mib: AtomicU64::new(0),
            mem_total_mib: AtomicU64::new(0),
            ncpu: AtomicU64::new(0),
            cpu_budget_mcpu: AtomicU64::new(0),
            cpu_pressure: AtomicU64::new(PRESSURE_UNKNOWN),
            adoption_pending: AtomicBool::new(false),
            hold: Mutex::new(None),
            grow_hold: AtomicBool::new(false),
            pause: watch::Sender::new(None),
            machine: Mutex::new(MachineState::default()),
            machine_hold: watch::Sender::new(None),
            light_extras_on: AtomicBool::new(false),
            cotenant_path: Mutex::new(None),
            reserve_logged: AtomicU64::new(0),
            gates: Arc::default(),
            available_mib: AtomicU64::new(AVAILABLE_UNKNOWN),
            probe_misses: AtomicU32::new(0),
            probe_failures: Mutex::default(),
            engine_fault: Mutex::new(None),
            inner: Mutex::new(Inner::default()),
            learner,
            warnings: Mutex::new(VecDeque::new()),
            wake: tokio::sync::Notify::new(),
            fallback: Mutex::new(Fallback::default()),
            reserve_events: Mutex::new(Vec::new()),
            machine_events: Mutex::new(Vec::new()),
            readings: watch::Sender::new(MemReading::default()),
        })
    }

    // --- ADR-0033: the reserve mode and its fallback ---------------------------

    /// The configured `[autolimit] reserve` mode (an unknown value is `"max"`).
    pub fn reserve_mode(&self) -> ReserveMode {
        self.cfg.read().unwrap().reserve.mode()
    }

    /// Whether admission debits the p75 reservation at `now_ms`: `"p75"` is
    /// configured and the fallback is not cooling off.
    pub fn reserving_p75(&self, now_ms: u64) -> bool {
        let mode = self.reserve_mode();
        self.fallback.lock().unwrap().reserves_p75(mode, now_ms)
    }

    /// Whether the memory freeze (§3) may freeze a job at `now_ms`.
    pub fn may_freeze_for_memory(&self, now_ms: u64) -> bool {
        let mode = self.reserve_mode();
        self.fallback.lock().unwrap().may_freeze(mode, now_ms)
    }

    /// Gate 2's `headroom_mib` and `band_mib`, which the memory freeze is set
    /// relative to (§3).
    pub fn memory_thresholds(&self) -> (u64, u64) {
        let cfg = self.cfg.read().unwrap();
        (cfg.headroom_mib, cfg.band_mib)
    }

    /// Rebuild the fallback from the audit log's `reserve` lines (startup only).
    pub fn restore_reserve(&self, entries: &[crate::audit::Entry]) {
        *self.fallback.lock().unwrap() = Fallback::replay(entries);
    }

    /// A restart found a job still frozen for memory: the squeeze that froze it is
    /// not over, so the memory freeze stays possible through a cool-off until a
    /// reading above `headroom_mib + band_mib` (ADR-0033 §3).
    pub fn resume_squeeze(&self) {
        self.fallback.lock().unwrap().resume_squeeze();
    }

    /// Trip the fallback for `cause` (a memory freeze, a host OOM). `None` when
    /// nothing tripped: not `"p75"`, or the same squeeze.
    pub fn trip_reserve(&self, cause: TripCause, now_ms: u64) -> Option<reserve::Event> {
        let mode = self.reserve_mode();
        let event = self.fallback.lock().unwrap().trip(mode, cause, now_ms);
        if event.is_some() {
            self.wake.notify_waiters();
        }
        event
    }

    /// The trips and re-arms the probe loop saw since the last call, for the
    /// caller to audit.
    pub fn take_reserve_events(&self) -> Vec<reserve::Event> {
        std::mem::take(&mut *self.reserve_events.lock().unwrap())
    }

    /// The `machine` events the machine loop saw since the last call, for the
    /// caller to audit.
    pub fn take_machine_events(&self) -> Vec<crate::machine::MachineEvent> {
        std::mem::take(&mut *self.machine_events.lock().unwrap())
    }

    /// Every memory reading as it is taken, for the memory freeze.
    pub fn memory_readings(&self) -> watch::Receiver<MemReading> {
        self.readings.subscribe()
    }

    /// Fold one memory reading (`None` = the probe failed) into the fallback and
    /// hand it to the memory freeze. Called on every memory tick.
    fn observe_memory(&self, available_mib: Option<u64>, now_ms: u64) {
        let mode = self.reserve_mode();
        let (headroom, band) = self.memory_thresholds();
        let events =
            self.fallback
                .lock()
                .unwrap()
                .observe(mode, available_mib, headroom, band, now_ms);
        if !events.is_empty() {
            // A re-arm shrinks every parked claim's debit: let them re-check.
            self.wake.notify_waiters();
            self.reserve_events.lock().unwrap().extend(events);
        }
        self.readings.send_modify(|r| {
            r.seq += 1;
            r.available_mib = available_mib;
            r.at_ms = now_ms;
        });
    }

    /// Feed a memory reading as the probe loop would: the stored availability
    /// Gate 2 reads, and the fallback.
    #[cfg(test)]
    pub(crate) fn observe_memory_for_test(&self, available_mib: Option<u64>, now_ms: u64) {
        self.available_mib
            .store(available_mib.unwrap_or(AVAILABLE_UNKNOWN), Ordering::SeqCst);
        self.observe_memory(available_mib, now_ms);
    }

    /// Set `[autolimit] reserve` as a restart with it in the config would.
    #[cfg(test)]
    pub(crate) fn set_reserve_for_test(&self, setting: crate::config::ReserveSetting) {
        self.cfg.write().unwrap().reserve = setting;
    }

    /// The settings a class is learned under, as configured now.
    fn rules(&self) -> Rules {
        Rules::of(&self.cfg.read().unwrap())
    }

    /// See [`Learner::limits_for`].
    #[cfg(test)]
    pub fn limits_for(&self, class: &str, dind: bool) -> (Limits, bool) {
        let ncpu = self.ncpu.load(Ordering::SeqCst);
        self.learner.limits_for(class, dind, &self.rules(), ncpu)
    }

    /// What a class's next job will reserve: see [`Learner::reservation_for`].
    pub fn reservation_for(&self, class: &str, dind: bool) -> Reservation {
        self.learner.reservation_for(class, dind, &self.rules())
    }

    /// The CPU to charge for an adopted container that carries no
    /// `org.faber.reserved-mcpu` label: see [`Learner::known_mcpu_for`].
    pub fn known_mcpu_for(&self, class: &str, dind: bool) -> u64 {
        self.learner.known_mcpu_for(class, dind)
    }

    /// Size a runner for **every job it could be handed**, not just the one it was
    /// minted for: see [`Learner::sizing_for`].
    pub fn sizing_for(&self, class: &str, cohort: &[String], dind: bool) -> Sizing {
        let ncpu = self.ncpu.load(Ordering::SeqCst);
        self.learner
            .sizing_for(class, cohort, dind, &self.rules(), ncpu)
    }

    /// Wait until `reservation` fits every gate, then admit. The returned guard
    /// holds the reservation until dropped (job teardown).
    ///
    /// Admission is **first-come-first-served with a head set-aside**: the caller
    /// takes a ticket, and Gate 1 refuses anyone whose reservation would encroach
    /// on what the longest-waiting caller needs. Without it, admission is a lottery
    /// every waiter re-enters each second — and a large reservation loses it
    /// indefinitely, because a stream of small jobs keeps the ledger just full
    /// enough that the big one never fits (observed live: a large claim parked
    /// for over an hour while small ones were served continuously).
    ///
    /// `on_wait` hears every refusal, so a caller can say which gate it is parked
    /// behind — and a stall always has a name rather than only a duration.
    pub async fn admit(
        self: &Arc<Self>,
        reservation: Reservation,
        on_wait: impl FnMut(&Wait),
    ) -> AdmissionGuard {
        self.admit_as(reservation, false, on_wait).await
    }

    /// [`admit`](Self::admit) for a claim whose repo is (`priority`) or is not on
    /// `[autolimit] priority_repos` (ADR-0036). A priority claim queues ahead of
    /// every non-priority one, first-come-first-served within each tier; every
    /// gate still applies to it, and nothing already admitted is preempted.
    pub async fn admit_as(
        self: &Arc<Self>,
        reservation: Reservation,
        priority: bool,
        on_wait: impl FnMut(&Wait),
    ) -> AdmissionGuard {
        let rank = if priority {
            Rank::Priority
        } else {
            Rank::Normal
        };
        self.admit_ranked(reservation, rank, on_wait).await
    }

    /// [`admit`](Self::admit) at `rank`: the tiers of ADR-0036, and the waste tier
    /// of ADR-0063 below them both. A [`Rank::Waste`] claim re-queues on the
    /// ticket it first took, so demoted claims go in the order they arrived.
    pub async fn admit_ranked(
        self: &Arc<Self>,
        reservation: Reservation,
        rank: Rank,
        mut on_wait: impl FnMut(&Wait),
    ) -> AdmissionGuard {
        // Dropped on both exits below — admission and cancel — so the queue only
        // ever holds callers that are still parked.
        let ticket = self.take_ticket_ranked(reservation, rank);
        loop {
            match self.try_admit_charged(ticket.id, reservation) {
                Ok(admitted) => {
                    return AdmissionGuard {
                        limiter: self.clone(),
                        reservation: admitted.reservation,
                        ramp: Some(admitted.ramp),
                        ticket: Some(ticket.id),
                        extra: admitted.extra,
                        repo: None,
                    }
                }
                Err(wait) => on_wait(&wait),
            }
            let _ = tokio::time::timeout(ADMIT_RETRY, self.wake.notified()).await;
        }
    }

    /// Hold new Docker admissions for `reason` until
    /// [`release_hold`](Self::release_hold) — the operator's stop (issue #66).
    ///
    /// Holding again replaces the reason and keeps the original `since_ms`, so
    /// "held since" keeps meaning when admission stopped; `now_ms` dates only a
    /// hold that is new. Restoring a persisted hold at startup passes its own
    /// `since_ms` here, which is exactly that case.
    ///
    /// Stops only what [`admit`](Self::admit) would start: admitted and adopted
    /// containers run on, and a claim taken while held parks and says it is held.
    pub fn hold(&self, reason: String, now_ms: u64) {
        {
            let mut hold = self.hold.lock().unwrap();
            let since_ms = hold.as_ref().map_or(now_ms, |h| h.since_ms);
            *hold = Some(Hold { reason, since_ms });
        }
        // Parked claims re-check at once, so they report the hold now rather than
        // at their next retry.
        self.wake.notify_waiters();
    }

    /// Lift the hold, if one is placed; `true` when there was one. Parked claims
    /// re-check at once rather than at their next retry.
    pub fn release_hold(&self) -> bool {
        let released = self.hold.lock().unwrap().take().is_some();
        if released {
            self.wake.notify_waiters();
        }
        released
    }

    /// Hold or release Docker admission for a grow of the Linux VM's disk
    /// (ADR-0061 §3). Parked claims re-check at once.
    pub fn set_grow_hold(&self, on: bool) {
        if self.grow_hold.swap(on, Ordering::SeqCst) != on {
            self.wake.notify_waiters();
        }
    }

    /// The hold in force, if any.
    pub fn current_hold(&self) -> Option<Hold> {
        self.hold.lock().unwrap().clone()
    }

    /// Pause: nothing new starts until [`resume`](Self::resume) — no Docker or VM
    /// job is admitted (ADR-0023). Admitted and adopted containers are not starts, and run on.
    ///
    /// The operator's pause always takes, replacing the janitor's, so the end of a
    /// reclamation can never lift what the operator asked for. The janitor's takes
    /// only on an unpaused faber. `true` when the pause in force is now the
    /// caller's and was not before — for the janitor, whether it is its own to lift.
    pub fn pause(&self, by: Pause) -> bool {
        let took = self.pause.send_if_modified(|pause| {
            let take = match by {
                Pause::Operator => *pause != Some(Pause::Operator),
                Pause::Reclaim => pause.is_none(),
            };
            if take {
                *pause = Some(by);
            }
            take
        });
        if took {
            // Parked claims re-check at once, so they report the pause now rather
            // than at their next retry.
            self.wake.notify_waiters();
        }
        took
    }

    /// Lift a pause; every parked claim re-checks at once. The operator's resume
    /// lifts any pause, the janitor's included, as it always has. The janitor's
    /// lifts only its own. `true` when this call lifted one.
    pub fn resume(&self, by: Pause) -> bool {
        let lifted = self.pause.send_if_modified(|pause| {
            let lift = match by {
                Pause::Operator => pause.is_some(),
                Pause::Reclaim => *pause == Some(Pause::Reclaim),
            };
            if lift {
                *pause = None;
            }
            lift
        });
        if lifted {
            self.wake.notify_waiters();
        }
        lifted
    }

    /// Who has paused faber, if anyone.
    pub fn current_pause(&self) -> Option<Pause> {
        *self.pause.borrow()
    }

    /// Refuse every admission until [`adoption_settled`](Self::adoption_settled).
    /// Called once at startup, before the reconcile loop can claim anything.
    pub fn hold_for_adoption(&self) {
        self.adoption_pending.store(true, Ordering::SeqCst);
    }

    /// Adoption has enumerated the host; admission may proceed (ADR-0011 §5).
    pub fn adoption_settled(&self) {
        if self.adoption_pending.swap(false, Ordering::SeqCst) {
            self.wake.notify_waiters();
        }
    }

    /// Whether admission is still held shut waiting on adoption — for the
    /// dashboard, so "nothing is starting" has a visible reason.
    pub fn awaiting_adoption(&self) -> bool {
        self.adoption_pending.load(Ordering::SeqCst)
    }

    /// The human label already learned for `class`, if any: see
    /// [`Learner::label_for`].
    pub fn label_for(&self, class: &str) -> Option<String> {
        self.learner.label_for(class)
    }

    /// Charge a reservation for a container that is **already running** — a claim
    /// rebuilt from Docker after a restart (ADR-0011).
    ///
    /// Unlike [`admit`](Self::admit) this never waits and consults no gate. The
    /// memory is already spent: the container holds it whatever the ledger says,
    /// and refusing here would free nothing — it would only make the ledger lie
    /// about a host that is genuinely full. The gates still bind every *new*
    /// claim, which is the point: they now queue behind an honest number instead
    /// of a zero.
    ///
    /// The returned guard releases on drop exactly like an admitted one, so an
    /// adopted run and a minted one leave the ledger by the same path.
    pub fn adopt(self: &Arc<Self>, reservation: Reservation) -> AdmissionGuard {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.reserved_mib += reservation.mib;
            inner.shadow_reserved_mib += reservation.shadow_mib;
            inner.shadow_reserved_p90_mib += reservation.shadow_p90_mib;
            inner.reserved_mcpu += reservation.mcpu;
            inner.docker_inflight += 1;
        }
        AdmissionGuard {
            limiter: self.clone(),
            reservation,
            ramp: None,
            ticket: None,
            extra: false,
            repo: None,
        }
    }

    /// Hold `mib` of the Docker budget for a shared service server
    /// ([`ServiceHold`]). Like [`adopt`](Self::adopt) it never waits and consults
    /// no gate: the caller holds it for a server it is about to run or already
    /// runs, and the gates bind the jobs that come after.
    pub fn hold_service(self: &Arc<Self>, mib: u64) -> ServiceHold {
        self.inner.lock().unwrap().reserved_mib += mib;
        ServiceHold {
            limiter: self.clone(),
            mib,
        }
    }

    /// Size the budget as if the VM had `total_mib`, for a test with no Docker to
    /// probe. A limiter starts with a zero budget, which Gate 1 reads as "not probed
    /// yet" and admits nothing against.
    #[cfg(test)]
    pub(crate) fn set_vm_total_for_test(&self, total_mib: u64) {
        self.mem_total_mib.store(total_mib, Ordering::SeqCst);
        self.recompute_budget();
    }

    /// Size the CPU budget as if the VM had `ncpu` cores (`0` = unprobed).
    #[cfg(test)]
    pub(crate) fn set_ncpu_for_test(&self, ncpu: u64) {
        self.ncpu.store(ncpu, Ordering::SeqCst);
        self.recompute_budget();
    }

    /// Feed a VM CPU-pressure reading as the probe loop would (`None` = no PSI).
    #[cfg(test)]
    pub(crate) fn set_cpu_pressure_for_test(&self, some_avg60: Option<f64>) {
        self.observe_cpu_pressure(some_avg60);
    }

    /// Feed a free-space reading of the Docker volume as the disk loop would,
    /// taken at `at_ms` (`None` = a measurement that failed).
    #[cfg(test)]
    pub(crate) fn set_disk_free_for_test(&self, free_mib: Option<u64>, at_ms: u64) {
        self.observe_disk_free(free_mib, at_ms);
    }

    /// Feed what a read of the Linux VM's disk came to, as the disk loop would.
    #[cfg(test)]
    pub(crate) fn set_vm_disk_for_test(&self, vm: host::VmDisk, at_ms: u64) {
        self.observe_vm_disk(vm, at_ms);
    }

    /// Feed a co-tenant sample as the probe loop would, taken at `at_ms`.
    #[cfg(test)]
    pub(crate) fn observe_cotenant_for_test(&self, mib: u64, at_ms: u64) {
        self.observe_cotenant(mib, at_ms);
    }

    /// Feed a reading of the machine as the machine loop would, taken at `at_ms`
    /// (`None` = one that failed).
    #[cfg(test)]
    pub(crate) fn set_machine_for_test(&self, reading: Option<MachineReading>, at_ms: u64) {
        self.observe_machine(reading, at_ms);
    }

    /// Close Gate 0 as a run of failed availability probes would, or open it as
    /// one good probe does.
    #[cfg(test)]
    pub(crate) fn set_docker_reachable_for_test(&self, reachable: bool) {
        let misses = if reachable { 0 } else { UNHEALTHY_AFTER };
        self.probe_misses.store(misses, Ordering::SeqCst);
    }

    /// How many callers are parked in [`Self::admit`] right now.
    #[cfg(test)]
    pub(crate) fn parked(&self) -> usize {
        self.inner.lock().unwrap().waiters.len()
    }

    /// Join the admission queue as a non-priority claim. Tests only: production
    /// joins through [`admit_as`](Self::admit_as), which names the tier.
    #[cfg(test)]
    fn take_ticket(self: &Arc<Self>, reservation: impl Into<Reservation>) -> WaiterTicket {
        self.take_ticket_ranked(reservation, Rank::Normal)
    }

    /// Whether `repo` is on `[autolimit] priority_repos` (ADR-0036). Case-insensitive.
    pub fn is_priority_repo(&self, repo: &str) -> bool {
        let repo = repo.trim();
        self.cfg
            .read()
            .unwrap()
            .priority_repos
            .iter()
            .any(|p| p.trim().eq_ignore_ascii_case(repo))
    }

    fn take_ticket_ranked(
        self: &Arc<Self>,
        reservation: impl Into<Reservation>,
        rank: Rank,
    ) -> WaiterTicket {
        let mut inner = self.inner.lock().unwrap();
        let id = match rank {
            // Tickets are never handed out twice, and the one a demoted claim took
            // left the queue with its admission, so it is free to take back.
            Rank::Waste { ticket } => {
                inner.waste_tickets.insert(ticket);
                ticket
            }
            Rank::Normal | Rank::Priority => {
                let id = inner.next_ticket;
                inner.next_ticket += 1;
                if rank == Rank::Priority {
                    inner.priority_tickets.insert(id);
                }
                id
            }
        };
        inner.waiters.insert(id, reservation.into());
        WaiterTicket {
            limiter: self.clone(),
            id,
        }
    }

    /// Whether the Docker daemon is answering, per the availability probe's recent
    /// record. `false` only after [`UNHEALTHY_AFTER`] consecutive misses, so a
    /// one-off failure doesn't read as an outage, and a probe that fails while the
    /// daemon answers is not a miss at all ([`Self::probe_fault`]).
    ///
    /// Also `false` while faber's Linux VM is not in service ([`Self::engine_fault`]):
    /// the Docker it serves is unreachable then whatever a probe says, and the fault
    /// says why.
    pub fn docker_reachable(&self) -> bool {
        self.probe_misses.load(Ordering::SeqCst) < UNHEALTHY_AFTER && self.engine_fault().is_none()
    }

    /// Why the memory probe has failed [`UNHEALTHY_AFTER`] times in a row although
    /// Docker answers: a missing or broken `probe_image`, say. Gate 0 refuses while
    /// it is set, because nothing then reads the VM's memory, and nothing restarts
    /// Docker for it. `None` while Docker is unreachable, which is its own fault.
    pub fn probe_fault(&self) -> Option<String> {
        if !self.docker_reachable() {
            return None;
        }
        let failures = self.probe_failures.lock().unwrap();
        // A run this long always has a reason while Docker is reachable: without
        // one, every failure in it was a miss.
        (failures.run >= UNHEALTHY_AFTER)
            .then(|| failures.answered.clone())
            .flatten()
    }

    /// Why faber's Linux VM is not serving Docker, while it is not (ADR-0026).
    pub fn engine_fault(&self) -> Option<String> {
        self.engine_fault.lock().unwrap().clone()
    }

    /// The engine driver's report: `None` once its VM is in service. A change wakes
    /// the parked claims, so admission reopens the moment it serves.
    pub fn set_engine_fault(&self, fault: Option<String>) {
        let changed = {
            let mut g = self.engine_fault.lock().unwrap();
            let changed = *g != fault;
            *g = fault;
            changed
        };
        if changed {
            self.wake.notify_waiters();
        }
    }

    /// Set the machine's share (ADR-0021 §2) from `[host] keep_memory_gib` and
    /// `keep_cpus`. Called once at startup: like the rest of `[host]`, it applies
    /// on restart.
    pub fn set_machine_share(&self, share: MachineShare) {
        self.machine.lock().unwrap().set_share(share);
        self.recompute_budget();
        self.wake.notify_waiters();
    }

    /// Whether a machine hold admits light extras beside its one job, from
    /// `[host] machine_hold_light_extras` (ADR-0021, amendment of 2026-11-28).
    /// Called once at startup, beside [`Self::set_machine_share`].
    pub fn set_light_extras(&self, on: bool) {
        self.light_extras_on.store(on, Ordering::SeqCst);
        self.machine.lock().unwrap().set_light_extras(on);
        self.wake.notify_waiters();
    }

    /// The machine's memory and cores, once read — what the settings save checks
    /// a share against.
    pub fn machine_size(&self) -> Option<MachineSize> {
        self.machine.lock().unwrap().size()
    }

    /// Record the wall's latest judgement (ADR-0026). Called by whatever polls the
    /// verdict file; a judgement that stops coming goes stale in the reader
    /// ([`crate::wall::report::judge`]) and so arrives as red.
    pub fn observe_wall(&self, judgement: Judgement) {
        let gate = WallGate::from_judgement(judgement);
        let changed = {
            let mut inner = self.inner.lock().unwrap();
            let changed = inner.vm.wall.as_str() != gate.as_str();
            inner.vm.wall = gate.clone();
            inner.vm.wall_at_ms = now_ms();
            changed
        };
        if changed {
            match gate.detail() {
                Some(why) => warn!(
                    "autolimiter: wall {} — starting no VM job: {why}",
                    gate.as_str()
                ),
                None => info!("autolimiter: wall is green — VM admission open"),
            }
        }
        self.wake.notify_waiters();
    }

    /// Gate macOS VM jobs on the session account's supervisor (ADR-0051), in
    /// reboot mode `mode`: set at boot where the record names the account and a
    /// `macos-vm` profile is configured. Closed until the first probe answers.
    pub fn require_vm_session(&self, mode: SessionMode) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.vm.session_mode = mode;
            inner.vm.session = VmSession::Unprobed(mode);
        }
        self.wake.notify_waiters();
    }

    /// Record a probe of the session supervisor: `Ok` when it answered the
    /// handshake, else why not. Ignored unless [`Self::require_vm_session`] was
    /// called; logged only when the state changes.
    pub fn observe_vm_session(&self, probe: Result<(), String>) {
        self.set_vm_session(|mode| match probe {
            Ok(()) => VmSession::Up,
            Err(why) => VmSession::Down { mode, why },
        });
    }

    /// Record a probe of the session supervisor with what the probe saw of the
    /// session account (#95): a failure while it is logged in is its agent's,
    /// and is told apart from a missing session ([`admit::session_state`]).
    pub fn observe_vm_session_probe(
        &self,
        probe: Result<(), admit::ProbeFailure>,
        presence: admit::Presence,
        uid: u32,
    ) {
        self.set_vm_session(|mode| admit::session_state(mode, probe, presence, uid));
    }

    /// Record that the record's session account is not this host's
    /// `_faber_mac` (`why` says how), so faber does not connect to it.
    pub fn observe_no_session_account(&self, why: String) {
        self.set_vm_session(|_| VmSession::NoAccount(why));
    }

    fn set_vm_session(&self, next: impl FnOnce(SessionMode) -> VmSession) {
        self.set_vm_session_from(|mode, _| next(mode));
    }

    /// [`Self::set_vm_session`], given the session as it stands too.
    fn set_vm_session_from(&self, next: impl FnOnce(SessionMode, &VmSession) -> VmSession) {
        let (before, after) = {
            let mut inner = self.inner.lock().unwrap();
            if inner.vm.session == VmSession::NotRequired {
                return;
            }
            let next = next(inner.vm.session_mode, &inner.vm.session);
            let before = std::mem::replace(&mut inner.vm.session, next.clone());
            (before, next)
        };
        if before.as_str() != after.as_str() {
            match &after {
                VmSession::Up => {
                    info!("autolimiter: the macOS VM session answers — macOS VM admission open")
                }
                VmSession::Down { mode, why } => warn!(
                    "autolimiter: no macOS VM session ({why}) — starting no macOS VM job: {}",
                    mode.action()
                ),
                VmSession::AgentDown { uid, probe } => warn!(
                    "autolimiter: {} — starting no macOS VM job",
                    admit::agent_down_detail(*uid, probe)
                ),
                VmSession::NoAccount(why) => {
                    warn!("autolimiter: {why} — starting no macOS VM job")
                }
                _ => {}
            }
        }
        self.wake.notify_waiters();
    }

    /// The Linux VM's size as the engine starts it, for its `/api/state` row
    /// (popover/vms/anatomy.md O1: no protocol change, the daemon joins sizes in).
    pub fn set_linux_vm_size(&self, cpus: u8, memory_mib: u32) {
        self.inner.lock().unwrap().vm.linux_vm_size = Some((cpus, memory_mib));
    }

    /// Publish the supervisor's list of VMs to `/api/state` (display only),
    /// replacing every row.
    pub fn observe_vms(&self, records: &[VmRecord]) {
        self.publish_vms(None, records);
    }

    /// Publish one supervisor's list, replacing only the rows of `kind`. A host
    /// can reach two supervisors (the Linux VM's and the macOS jobs' session
    /// one); each lists its own kind, so neither list may clear the other's rows.
    pub fn observe_vms_of(&self, kind: VmKind, records: &[VmRecord]) {
        self.publish_vms(Some(kind), records);
    }

    fn publish_vms(&self, only: Option<VmKind>, records: &[VmRecord]) {
        let mut inner = self.inner.lock().unwrap();
        let linux = inner.vm.linux_vm_size;
        let fresh = records
            .iter()
            .filter(|r| only.is_none_or(|k| r.kind == k))
            .map(|r| {
                let (cpus, memory_mib) = match (r.kind, linux) {
                    (VmKind::Linux, Some((c, m))) => (Some(c), Some(m)),
                    _ => (None, None),
                };
                VmRow {
                    slot: r.slot.get(),
                    kind: r.kind,
                    state: r.state,
                    stop_reason: r.stop_reason,
                    started_unix: r.started_unix.get(),
                    cpus,
                    memory_mib,
                    job: None,
                    claim: r.claim.as_str().to_string(),
                }
            });
        inner.vm.vms = match only {
            None => fresh.collect(),
            Some(k) => {
                let mut rows: Vec<VmRow> = inner.vm.vms.drain(..).filter(|r| r.kind != k).collect();
                rows.extend(fresh);
                rows
            }
        };
        let now = now_ms();
        match only {
            None => {
                inner.vm.listed_at_ms.insert(VmKind::Linux, now);
                inner.vm.listed_at_ms.insert(VmKind::Macos, now);
            }
            Some(k) => {
                inner.vm.listed_at_ms.insert(k, now);
            }
        }
    }

    /// Gate macOS VM jobs on their golden image's verification (ADR-0049 §7):
    /// set at boot on a host with a `macos-vm` profile. Every image is
    /// [`Standing::Unknown`], and refuses, until [`Self::observe_golden`].
    pub fn require_verified_images(&self) {
        self.inner.lock().unwrap().vm.golden_required = true;
        self.wake.notify_waiters();
    }

    /// Record how golden image `image` stands, and publish the images' standing
    /// as one in `vm.images.macos` (#268). Logged when it changes.
    pub fn observe_golden(&self, image: &str, standing: Standing) {
        let changed = {
            let mut inner = self.inner.lock().unwrap();
            if !standing.admits() {
                inner.vm.golden_pins.remove(image);
            }
            let before = inner.vm.golden.insert(image.to_string(), standing.clone());
            inner.vm.images.macos = Summary::worst(inner.vm.golden.values().map(Standing::summary));
            before.as_ref() != Some(&standing)
        };
        if changed {
            match standing.detail(image) {
                None => {
                    info!("autolimiter: golden image {image} is verified — macOS jobs may use it")
                }
                Some(why) if standing == Standing::Verifying => info!("autolimiter: {why}"),
                Some(why) => warn!("autolimiter: starting no macOS job on it: {why}"),
            }
        }
        self.wake.notify_waiters();
    }

    /// Pin verified image `image` to `identity`, at `dir`: from now on admission
    /// checks the image and the host against it before it admits a job.
    pub fn pin_golden(
        &self,
        image: &str,
        dir: std::path::PathBuf,
        identity: crate::vm::verify::Identity,
    ) {
        self.inner
            .lock()
            .unwrap()
            .vm
            .golden_pins
            .insert(image.to_string(), (dir, identity));
    }

    /// Re-check a pinned image against what is on disk now, outside the lock: a
    /// drift makes it unverified at once and asks the verifier to run.
    fn recheck_golden(&self, image: &str) {
        let pinned = self
            .inner
            .lock()
            .unwrap()
            .vm
            .golden_pins
            .get(image)
            .cloned();
        let Some((dir, verified)) = pinned else {
            return;
        };
        let why = match crate::vm::verify::Identity::now(&dir) {
            Ok(now) => verified.drift(&now),
            Err(e) => Some(crate::vm::verify::Why::Unreadable(e)),
        };
        if let Some(why) = why {
            self.observe_golden(image, Standing::Unverified(why));
            let _ = crate::vm::verify::request(image);
        }
    }

    /// How golden image `image` stands, as [`Self::observe_golden`] last said.
    pub fn golden(&self, image: &str) -> Standing {
        self.inner
            .lock()
            .unwrap()
            .vm
            .golden
            .get(image)
            .cloned()
            .unwrap_or_default()
    }

    /// Publish what the runner-image loader found wrong in the Linux VM's Docker,
    /// or `None` once nothing is (display only: the engine driver holds Docker
    /// back itself while a load runs).
    pub fn observe_runner_image(&self, problem: Option<String>) {
        self.inner.lock().unwrap().vm.runner_image = problem;
    }

    /// Publish the Linux image's standing alone, leaving the golden image's as
    /// it is: each image is judged by its own owner (display only).
    pub fn observe_linux_image(&self, standing: ImageStanding) {
        self.inner.lock().unwrap().vm.images.linux = standing;
    }

    /// Make Docker admission wait on the wall too: set once Docker runs in the
    /// Linux VM faber owns (ADR-0026). Unset, Docker admission is as before.
    pub fn set_wall_required(&self, required: bool) {
        self.inner.lock().unwrap().vm.wall_required = required;
        self.wake.notify_waiters();
    }

    /// The Linux VM's memory (MiB), reserved inside the machine share, from the
    /// engine driver: what its VM holds while one runs, zero when none does. Zero
    /// too on a host without one, where Docker is outside the share.
    pub fn set_linux_vm_mib(&self, mib: u64) {
        self.inner.lock().unwrap().vm.linux_vm_mib = mib;
        self.wake.notify_waiters();
    }

    /// What the share charges for the Linux VM: the larger of the size the engine
    /// reports (the configured one) and the `MemTotal` the running VM reads, since
    /// a VM takes a new `[linux_vm] memory_mib` only when it next starts (#81).
    /// Zero while no VM is held; the configured size while `MemTotal` is unread.
    fn linux_charge_mib(&self, configured_mib: u64) -> u64 {
        admit::linux_vm_charge_mib(configured_mib, self.mem_total_mib.load(Ordering::SeqCst))
    }

    /// Record whether a `macos-vm` profile is configured, read from the config at
    /// boot. Unset, the share counts no macOS VMs beside the Linux VM.
    pub fn set_runs_macos_vms(&self, runs: bool) {
        self.inner.lock().unwrap().vm.runs_macos_vms = runs;
    }

    /// Record the largest `macos-vm` profile's memory (MiB), read from the config
    /// at boot, so the share's allowance for macOS VMs charges the VM it may be
    /// asked to start, not only the layout's figure (#21).
    pub fn set_largest_macos_profile_mib(&self, mib: u64) {
        self.inner.lock().unwrap().vm.largest_macos_profile_mib = mib;
    }

    /// What a switched-off Linux VM still waits for, as the notice to show, or
    /// `None` once it waits for nothing (ADR-0051).
    pub fn set_linux_vm_waiting(&self, notice: Option<String>) {
        self.inner.lock().unwrap().vm.linux_vm_waiting = notice;
    }

    /// The notice [`Self::set_linux_vm_waiting`] last set.
    pub fn linux_vm_waiting(&self) -> Option<String> {
        self.inner.lock().unwrap().vm.linux_vm_waiting.clone()
    }

    /// Record the per-host VM layout (ADR-0051), read from the config at boot:
    /// the macOS class's cap and what each VM takes of the share, for admission
    /// and for the share's allowance alike. Unset, Apple's two at 8 GiB.
    pub fn set_vm_layout(&self, layout: crate::config::VmLayout) {
        self.inner.lock().unwrap().vm.layout = layout;
        self.wake.notify_waiters();
    }

    /// Start a macOS VM job (ADR-0026): the operator's hold, a pause and the
    /// machine's own pressure first, as for a Docker job, then the wall, the disk
    /// floor, the class cap (two, or the layout's, ADR-0051) and the machine share
    /// ([`admit::decide_macos`]). Decided under the same lock as Docker's
    /// admission. The job counts until the guard drops.
    ///
    /// `image` is the job's golden image, gated on its verification once
    /// [`Self::require_verified_images`] (ADR-0049 §7). `None` is a verification
    /// run, which takes a macOS place like a job but is how an image becomes
    /// verified.
    pub fn vm_begin(self: &Arc<Self>, image: Option<&str>) -> Result<VmRun, Wait> {
        self.vm_begin_sized(image, None)
    }

    /// [`Self::vm_begin`] for a VM of `profile_mib` MiB (the profile's
    /// `memory_mib`), charged the larger of that and the layout's figure
    /// ([`admit::vm_charge_mib`]); `None` is charged the layout's figure.
    pub fn vm_begin_sized(
        self: &Arc<Self>,
        image: Option<&str>,
        profile_mib: Option<u64>,
    ) -> Result<VmRun, Wait> {
        self.vm_begin_charging(
            || crate::vm::job::global().quarantined().len(),
            image,
            profile_mib,
        )
    }

    /// [`Self::vm_begin`] given how to count the VMs faber holds without running
    /// a job in them ([`MacosInput::macos_held`]). `held` is called with `inner`
    /// taken, so it and `macos_running` are one snapshot (#20): a VM is
    /// quarantined before its [`VmRun`] drops, so one read after the lock sees it
    /// in the quarantine or still running, never in neither.
    ///
    /// Lock order is `inner` then the quarantine's own mutex. No `VmJobs` method
    /// takes the limiter's lock, and no `VmRun` drops inside one, so the reverse
    /// order never happens.
    #[cfg(test)]
    fn vm_begin_reading(
        self: &Arc<Self>,
        held: impl FnOnce() -> usize,
        image: Option<&str>,
    ) -> Result<VmRun, Wait> {
        self.vm_begin_charging(held, image, None)
    }

    /// [`Self::vm_begin_reading`] for a VM of `profile_mib` (#21).
    fn vm_begin_charging(
        self: &Arc<Self>,
        held: impl FnOnce() -> usize,
        image: Option<&str>,
        profile_mib: Option<u64>,
    ) -> Result<VmRun, Wait> {
        if let Some(reason) = self.current_hold() {
            return Err(Wait::Held {
                reason: reason.reason,
            });
        }
        if let Some(by) = self.current_pause() {
            return Err(Wait::Paused { by });
        }
        // ADR-0049 §7: the image a pass verified must be the image on disk now.
        if let Some(name) = image {
            self.recheck_golden(name);
        }
        let share_left = {
            let machine = self.machine.lock().unwrap();
            machine
                .size()
                .and_then(|size| machine.share().memory_left_mib(size))
        };
        let machine_hold = self.current_machine_hold();
        let mut inner = self.inner.lock().unwrap();
        if let Some(hold) = machine_hold {
            let floor = inner.docker_inflight + inner.vm.macos_running == 0;
            if !floor {
                return Err(self.machine_wait(hold));
            }
        }
        let now = now_ms();
        let (_, ramp_held) = inner.disk.held_against(now, inner.disk.reading);
        let disk = host::short_of_room(
            inner.disk.admission,
            inner.disk.reading,
            ramp_held.saturating_add(MACOS_VM_DISK_CHARGE_MIB),
            now,
        );
        let macos_held = held();
        let charge_mib = admit::vm_charge_mib(inner.vm.layout.macos_vm_mib, profile_mib);
        let unknown = Standing::Unknown;
        let gated = image
            .filter(|_| inner.vm.golden_required)
            .map(|name| (name, inner.vm.golden.get(name).unwrap_or(&unknown)));
        admit::decide_macos(&MacosInput {
            wall: &inner.vm.wall.at(inner.vm.wall_at_ms, now),
            disk,
            session: inner.vm.session.clone(),
            image: gated,
            macos_running: inner.vm.macos_running,
            macos_held,
            macos_cap: inner.vm.layout.macos_vms,
            share_left_mib: share_left,
            linux_vm_mib: self.linux_charge_mib(inner.vm.linux_vm_mib),
            linux_vm_configured_mib: inner.vm.linux_vm_mib,
            macos_charged_mib: inner.vm.macos_charged_mib,
            vm_mib: charge_mib,
        })
        .map_err(Wait::Vm)?;
        inner.vm.macos_running += 1;
        inner.vm.macos_charged_mib = inner.vm.macos_charged_mib.saturating_add(charge_mib);
        let baseline = inner.disk.reading;
        let ramp = inner.disk.admitted(now, MACOS_VM_DISK_CHARGE_MIB, baseline);
        Ok(VmRun {
            limiter: self.clone(),
            ramp: Some(ramp),
            charge_mib,
            repo: None,
        })
    }

    /// [`Self::vm_begin`], waiting until every gate admits (#263): the claim
    /// parks, as a Docker claim does behind [`Self::admit`], and `on_wait` hears
    /// each refusal so the claim names the gate it waits on. Re-checked whenever
    /// anything that gates it changes (a VM job ending, the wall, the share, a
    /// pause), and every [`ADMIT_RETRY`] besides. Dropping the future is clean:
    /// nothing is counted until it returns.
    pub async fn vm_admit(
        self: &Arc<Self>,
        image: Option<&str>,
        profile_mib: Option<u64>,
        mut on_wait: impl FnMut(&Wait),
    ) -> VmRun {
        loop {
            // Taken before the check, so a release between the check and the
            // wait still wakes this claim.
            let woken = self.wake.notified();
            match self.vm_begin_sized(image, profile_mib) {
                Ok(run) => return run,
                Err(wait) => on_wait(&wait),
            }
            let _ = tokio::time::timeout(ADMIT_RETRY, woken).await;
        }
    }

    /// Count a macOS VM boot adoption found running a job (ADR-0011 for VMs):
    /// unconditionally, past every gate, because the VM holds its memory whatever
    /// the ledger says and refusing here would free nothing. No disk charge: an
    /// adoption is not an admission. Released when the guard drops.
    pub fn vm_adopt(self: &Arc<Self>) -> VmRun {
        self.vm_adopt_sized(None)
    }

    /// [`Self::vm_adopt`] charging the adopted VM its profile's figure,
    /// `profile_mib`, when the profile is known, and the layout's when it is not
    /// (#21).
    pub fn vm_adopt_sized(self: &Arc<Self>, profile_mib: Option<u64>) -> VmRun {
        let mut inner = self.inner.lock().unwrap();
        let charge_mib = admit::vm_charge_mib(inner.vm.layout.macos_vm_mib, profile_mib);
        inner.vm.macos_running += 1;
        inner.vm.macos_charged_mib = inner.vm.macos_charged_mib.saturating_add(charge_mib);
        VmRun {
            limiter: self.clone(),
            ramp: None,
            charge_mib,
            repo: None,
        }
    }

    /// The VM half of `/api/state`: the wall as its own state, apart from the
    /// holds a Docker claim parks behind, and the macOS class.
    fn vm_view(&self) -> VmView {
        self.vm_view_reading(|| crate::vm::job::global().quarantined().len())
    }

    /// [`Self::vm_view`] counting the held VMs with `held`, read under `inner`
    /// as admission reads it (#20), so the refusal shown is the one given.
    fn vm_view_reading(&self, held: impl FnOnce() -> usize) -> VmView {
        let share_left = {
            let machine = self.machine.lock().unwrap();
            machine
                .size()
                .and_then(|size| machine.share().memory_left_mib(size))
        };
        let inner = self.inner.lock().unwrap();
        let macos_held = held();
        let now = now_ms();
        let (_, ramp_held) = inner.disk.held_against(now, inner.disk.reading);
        let disk = host::short_of_room(
            inner.disk.admission,
            inner.disk.reading,
            ramp_held.saturating_add(MACOS_VM_DISK_CHARGE_MIB),
            now,
        );
        let wall = inner.vm.wall.at(inner.vm.wall_at_ms, now);
        let refusal = admit::decide_macos(&MacosInput {
            wall: &wall,
            disk,
            session: inner.vm.session.clone(),
            image: None,
            macos_running: inner.vm.macos_running,
            macos_held,
            macos_cap: inner.vm.layout.macos_vms,
            share_left_mib: share_left,
            linux_vm_mib: self.linux_charge_mib(inner.vm.linux_vm_mib),
            linux_vm_configured_mib: inner.vm.linux_vm_mib,
            macos_charged_mib: inner.vm.macos_charged_mib,
            vm_mib: inner.vm.layout.macos_vm_mib,
        })
        .err();
        VmView {
            wall: wall.as_str(),
            wall_detail: wall.detail(),
            wall_required: inner.vm.wall_required,
            session: inner.vm.session.as_str(),
            session_detail: inner.vm.session.detail(),
            macos_running: inner.vm.macos_running,
            macos_cap: inner.vm.layout.macos_vms,
            macos_vm_mib: inner.vm.layout.macos_vm_mib,
            macos_charged_mib: inner.vm.macos_charged_mib,
            linux_vm_mib: self.linux_charge_mib(inner.vm.linux_vm_mib),
            refusal: refusal.map(|r| {
                let (gate, detail) = r.describe();
                WaitView::new(gate, detail)
            }),
            vms: {
                // The Linux VM's row shows the figure the share charges (#81).
                let mut rows = inner.vm.vms.clone();
                let charged = self.linux_charge_mib(inner.vm.linux_vm_mib);
                for row in rows.iter_mut().filter(|r| r.kind == VmKind::Linux) {
                    if let Some(m) = row.memory_mib.as_mut() {
                        *m = (*m).max(u32::try_from(charged).unwrap_or(u32::MAX));
                    }
                }
                rows
            },
            // The OLDEST kind that has listed: any stale supervisor dims the section.
            listed_age_s: inner
                .vm
                .listed_at_ms
                .values()
                .min()
                .map(|at| now.saturating_sub(*at) / 1000),
            images: inner.vm.images,
            golden_required: inner.vm.golden_required,
            golden: inner
                .vm
                .golden
                .iter()
                .map(|(image, standing)| GoldenView {
                    image: image.clone(),
                    standing: standing.summary(),
                    detail: standing.detail(image),
                })
                .collect(),
            runner_image: inner.vm.runner_image.clone(),
        }
    }

    /// Count a running job under `repo` (lowercased, as it is keyed) and hand
    /// back the key to uncount on drop.
    fn count_repo(&self, repo: &str) -> String {
        let key = repo.trim().to_ascii_lowercase();
        *self
            .inner
            .lock()
            .unwrap()
            .repo_running
            .entry(key.clone())
            .or_default() += 1;
        key
    }

    /// `wait`, said as a claim of `repo` capped at `cap_mib` that has been parked
    /// for `parked_ms` should say it (#80). A machine hold that has lasted
    /// [`PARKED_LONG_MS`], with every job holding the floor known to be of `repo`
    /// itself, becomes [`Wait::Stalled`]: a running job of that repository may be
    /// waiting on this claim, and the fix is named. Anything else comes back
    /// unchanged. Admission is neither consulted nor changed.
    pub fn stall(&self, wait: &Wait, repo: &str, cap_mib: u64, parked_ms: u64) -> Wait {
        let machine = matches!(wait, Wait::Machine(_) | Wait::MachineVm { .. });
        if !machine || parked_ms < PARKED_LONG_MS {
            return wait.clone();
        }
        let all_own = {
            let inner = self.inner.lock().unwrap();
            let running = inner.docker_inflight + inner.vm.macos_running;
            let own = inner
                .repo_running
                .get(&repo.trim().to_ascii_lowercase())
                .copied()
                .unwrap_or(0);
            running > 0 && own == running
        };
        if !all_own {
            return wait.clone();
        }
        let key_would_help =
            cap_mib <= LIGHT_EXTRA_MAX_MIB && !self.light_extras_on.load(Ordering::SeqCst);
        Wait::Stalled {
            inner: Box::new(wait.clone()),
            parked_min: parked_ms / 60_000,
            key_would_help,
        }
    }

    /// The refusal for a machine hold on Docker admission: [`Wait::MachineVm`]
    /// when a memory-pressure hold meets a VM larger than the share leaves CI
    /// (#160), which says the VM is the fix, and [`Wait::Machine`] otherwise.
    fn machine_wait(&self, hold: MachineHold) -> Wait {
        if let MachineHold::Pressure(level) = hold {
            let vm_mib = self.mem_total_mib.load(Ordering::SeqCst);
            let machine = self.machine.lock().unwrap();
            let left = machine
                .size()
                .and_then(|size| machine.share().memory_left_mib(size));
            if let Some(left_mib) = left.filter(|&left| vm_mib > left) {
                return Wait::MachineVm {
                    level,
                    vm_mib,
                    left_mib,
                    light_extras: self.light_extras_on.load(Ordering::SeqCst),
                };
            }
        }
        Wait::Machine(hold)
    }

    /// Why the machine is holding admission right now, if it is.
    pub fn current_machine_hold(&self) -> Option<MachineHold> {
        *self.machine_hold.borrow()
    }

    /// Every change in the machine's hold as it happens (ADR-0021 §2c), for a
    /// wait to hear the hold lift without polling for it.
    pub fn machine_signal(&self) -> watch::Receiver<Option<MachineHold>> {
        self.machine_hold.subscribe()
    }

    /// The boot warnings about the machine's share (ADR-0021 §2): an unstated
    /// key, with the measured split; a share the machine cannot hold, which
    /// planning then ignores (the pressure and swap gates still apply); and a VM larger than the share leaves, worded as its fix.
    /// Read after [`Limiter::prime_machine`] and, on a Docker host,
    /// [`Limiter::prime_budget`], so the split is measured rather than missing.
    pub fn machine_warnings(&self) -> Vec<String> {
        let vm_mib = self.mem_total_mib.load(Ordering::SeqCst);
        let vm_ncpu = self.ncpu.load(Ordering::SeqCst);
        let macos_mib = self.macos_allowance_mib();
        let machine = self.machine.lock().unwrap();
        let share = machine.share();
        let size = machine.size();
        let mut out = crate::machine::unstated_warnings(share, size, vm_mib, vm_ncpu);
        if let Some(size) = size {
            out.extend(share.errors(size).into_iter().map(|e| {
                format!(
                    "{e}; too large to plan within, so planning ignores it until it fits \
                     (the pressure and swap gates still apply). Run `faber check-config` to fix \
                     the file."
                )
            }));
        }
        out.extend(machine.encroachment(vm_mib, vm_ncpu, macos_mib));
        out
    }

    /// What the macOS VMs may take of the machine share beside the Linux VM, in
    /// MiB, for [`MachineState::encroachment`]: the class at the layout's cap
    /// (ADR-0051), each VM at the layout's size, where faber
    /// runs its own Linux VM (ADR-0026, "Size and recovery") and a `macos-vm`
    /// profile can start them, zero elsewhere. A host with no such profile never
    /// starts one, and charging it for two would call a VM inside the share too
    /// large. The Linux VM itself is the daemon's `MemTotal`, which inside the VM
    /// is the VM's own size. Taken before `machine` is locked: it takes `inner`.
    fn macos_allowance_mib(&self) -> u64 {
        let vm = &self.inner.lock().unwrap().vm;
        if vm.linux_vm_mib > 0 && vm.runs_macos_vms {
            let per_vm = admit::vm_charge_mib(
                vm.layout.macos_vm_mib,
                Some(vm.largest_macos_profile_mib).filter(|m| *m > 0),
            );
            vm.layout.macos_vms as u64 * per_vm
        } else {
            0
        }
    }

    /// Store one reading of the machine, taken at `at_ms` (`None` = one that
    /// failed), re-plan within the share, and step the machine's hold. Only a
    /// change of gate is logged, so a swap figure that moves every tick does not
    /// repeat itself.
    fn observe_machine(&self, reading: Option<MachineReading>, at_ms: u64) {
        let (hold, events) = {
            let mut machine = self.machine.lock().unwrap();
            machine.observe(reading, at_ms);
            let hold = machine.hold(at_ms);
            (hold, machine.take_events(at_ms, hold))
        };
        if !events.is_empty() {
            self.machine_events.lock().unwrap().extend(events);
        }
        let was = self.current_machine_hold();
        self.machine_hold.send_if_modified(|h| {
            let changed = *h != hold;
            *h = hold;
            changed
        });
        let gate = |h: Option<MachineHold>| h.map(|h| h.view().0);
        if gate(was) != gate(hold) {
            match hold {
                Some(h) => warn!(
                    "machine: {} (ADR-0021; one job still runs while nothing else does)",
                    h.view().1
                ),
                None => info!("machine: memory pressure normal and swap flat — resuming admission"),
            }
        }
        // The machine's size arrives with its first reading, and the plan with it.
        self.recompute_budget();
        self.wake.notify_waiters();
    }

    /// Read the machine once, before the boot warnings and the first admission.
    pub async fn prime_machine(&self) {
        let reading = crate::platform::host::read_machine().await;
        if reading.is_none() {
            warn!("machine: could not read this machine's memory and cores (ADR-0021)");
        }
        self.observe_machine(reading, now_ms());
    }

    /// The machine tick (ADR-0021 §1): read the machine every [`MACHINE_TICK`] for
    /// the share's plan, its pressure gate and the dashboard. Runs for the process
    /// life, on every host: the pressure gate covers macOS VM jobs, and the reading
    /// is shown whether or not a share is declared.
    pub async fn machine_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(MACHINE_TICK).await;
            let reading = crate::platform::host::read_machine().await;
            self.observe_machine(reading, now_ms());
        }
    }

    /// The per-gate tally a claim's parking cell counts into (issue #85).
    pub fn gate_tally(&self) -> Arc<GateTally> {
        self.gates.clone()
    }

    /// Read the co-tenant window kept at `path` (ADR-0021 §3) and keep it there
    /// from now on. Called once at startup, after the share is set, so a declared
    /// share starts from the day's peak instead of relearning it — and says so,
    /// since that peak is then holding back more than `reserve_mib`.
    pub fn restore_cotenant(&self, path: PathBuf) {
        let now = now_ms();
        let peak = CoTenantPeak::load(&path, now);
        *self.cotenant_path.lock().unwrap() = Some(path);
        let floor = self.cfg.read().unwrap().reserve_mib;
        let reserve = {
            let mut machine = self.machine.lock().unwrap();
            machine.restore_cotenant(peak);
            machine.reserve_mib(floor, now)
        };
        self.reserve_logged.store(reserve, Ordering::SeqCst);
        if reserve > floor {
            if reserve_is_worth_a_warning(reserve, floor) {
                warn!("autolimiter: {}", reserve_line(reserve, floor));
            } else {
                info!("autolimiter: {}", reserve_line(reserve, floor));
            }
        }
        self.recompute_budget();
    }

    /// Take one co-tenant sample (ADR-0021 §3): what the VM uses beyond faber's
    /// own containers, into the 24-hour window, which is written back to disk
    /// when it changed. A sample that fails, or that the bracketing refuses, is
    /// skipped: the next one is a minute away, and the window keeps its peak.
    async fn sample_cotenant(&self, probe_image: &str) {
        let total = self.mem_total_mib.load(Ordering::SeqCst);
        if total == 0 {
            return;
        }
        let used = match docker::sample_faber_use(probe_image).await {
            Ok(used) => used,
            Err(e) => {
                debug!("co-tenant reserve: sample skipped: {e}");
                return;
            }
        };
        let Some(mib) = cotenant::cotenant_mib(total, used.available_mib, used.faber_mib) else {
            return;
        };
        self.observe_cotenant(mib, now_ms());
    }

    /// The co-tenant tick (ADR-0021 §3): sample what the VM uses beyond faber's
    /// containers every [`COTENANT_TICK`]. Sampled in every mode, so the
    /// dashboard shows the figure before a share makes it bind; re-planning on
    /// every sample also ages an expired peak out of the budget. Runs for the
    /// process life, on a host with a Docker profile.
    pub async fn cotenant_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(COTENANT_TICK).await;
            let probe_image = self.cfg.read().unwrap().probe_image.clone();
            self.sample_cotenant(&probe_image).await;
        }
    }

    /// Store one co-tenant sample taken at `at_ms`, persist the window if it
    /// changed, re-plan Gate 1, and log the reserve when it has moved.
    fn observe_cotenant(&self, mib: u64, at_ms: u64) {
        let floor = self.cfg.read().unwrap().reserve_mib;
        let (changed, snapshot, reserve) = {
            let mut machine = self.machine.lock().unwrap();
            let changed = machine.observe_cotenant(mib, at_ms);
            (
                changed,
                changed.then(|| machine.cotenant_peak().clone()),
                machine.reserve_mib(floor, at_ms),
            )
        };
        if let (true, Some(peak)) = (changed, snapshot) {
            if let Some(path) = self.cotenant_path.lock().unwrap().clone() {
                peak.save(&path);
            }
        }
        let logged = self.reserve_logged.load(Ordering::SeqCst);
        if reserve.abs_diff(logged) >= RESERVE_LOG_STEP_MIB {
            self.reserve_logged.store(reserve, Ordering::SeqCst);
            info!("autolimiter: {}", reserve_line(reserve, floor));
        }
        self.recompute_budget();
        self.wake.notify_waiters();
    }

    /// Set the disk admission floor (ADR-0024 §1) from `[host]
    /// disk_admission_floor_gib`. Called once at startup: like the rest of
    /// `[host]`, it applies on restart.
    pub fn set_disk_admission(&self, admission: DiskAdmission) {
        self.inner.lock().unwrap().disk.admission = admission;
        self.wake.notify_waiters();
    }

    /// The disk admission floor in force (ADR-0024 §1), as set at startup — and
    /// so whether the critical floor applies at all (ADR-0032 §2).
    pub fn disk_admission(&self) -> DiskAdmission {
        self.inner.lock().unwrap().disk.admission
    }

    /// The reading a Docker job is gated on, while it is still evidence at
    /// `now_ms` — what the critical floor decides on (ADR-0032 §2): the tighter of
    /// the host volume and the Linux VM's disk (#410). `None` before the first
    /// reading, and once the last good ones are too old to count
    /// ([`host::DISK_READING_MAX_AGE_MS`]).
    pub fn fresh_disk_reading(&self, now_ms: u64) -> Option<DiskReading> {
        let inner = self.inner.lock().unwrap();
        inner
            .disk
            .docker_reading(now_ms)
            .filter(|r| r.fresh_free_mib(now_ms).is_some())
    }

    /// The host volume's own reading, while it is still evidence at `now_ms`: what
    /// says whether macOS VM jobs bear on the critical floor (ADR-0024, amendment
    /// 2026-12-25). Their clones are files on that volume, and never in the Linux
    /// VM's disk, which [`Self::fresh_disk_reading`] may be reading.
    pub fn fresh_host_reading(&self, now_ms: u64) -> Option<DiskReading> {
        let inner = self.inner.lock().unwrap();
        inner
            .disk
            .reading
            .filter(|r| r.fresh_free_mib(now_ms).is_some())
    }

    /// Whether the latest fresh reading has the Docker volume under the admission
    /// floor, counting nothing for ramping jobs — revival's question (ADR-0024 §2).
    /// A restart kills whatever was ramping, so nothing is held for it, and it
    /// cannot make room, so it waits for some.
    ///
    /// The host volume only, never the Linux VM's disk (#410). What a restart
    /// must not boot onto is a full host volume, which the VM's disk file lives
    /// on. A full VM disk is room only Docker can make, by the janitor's prunes,
    /// so holding a restart for it would hold Docker down until a reading that
    /// needs Docker says otherwise. And a VM reading is taken only while Docker
    /// answers, so it is stale by the time revival asks.
    pub fn disk_short_of_floor(&self, now_ms: u64) -> Option<ShortOfRoom> {
        let inner = self.inner.lock().unwrap();
        host::short_of_room(inner.disk.admission, inner.disk.reading, 0, now_ms)
    }

    /// Store one free-space reading of the Docker volume, taken at `at_ms`, for
    /// the disk gate (ADR-0024 §1).
    ///
    /// A failed measurement stores nothing: the last good reading stands until it
    /// is too old to be evidence ([`host::DISK_READING_MAX_AGE_MS`]), and then the
    /// gate opens. One `df` that timed out must not let a parked queue through a
    /// gate that a reading ten seconds earlier had shut, and a measurement that has
    /// stopped altogether must not hold it shut forever.
    ///
    /// The crossing logged is the gate closing to *every* job: one whose charge is
    /// a light job's [`DISK_CHARGE_MIB`] (ADR-0032 §1). A dind job parks well
    /// before that, and says so on its own claim.
    fn observe_disk_free(&self, free_mib: Option<u64>, at_ms: u64) {
        let Some(free_mib) = free_mib else {
            return;
        };
        self.inner.lock().unwrap().disk.reading = Some(DiskReading {
            free_mib,
            at_ms,
            volume: crate::platform::host::docker_disk_volume(),
        });
        self.disk_gate_moved(at_ms);
    }

    /// Store what reading the Linux VM's disk came to (#410). A reading joins the
    /// host volume's, and the gate acts on the tighter. A failure stores nothing,
    /// as a failed `df` does, so the last good reading ages out and the gate falls
    /// back to the host volume alone; it is logged once, when it starts, and kept
    /// for the dashboard until a reading succeeds again.
    fn observe_vm_disk(&self, vm: host::VmDisk, at_ms: u64) {
        let (began, ended) = {
            let mut inner = self.inner.lock().unwrap();
            let disk = &mut inner.disk;
            match vm {
                host::VmDisk::Absent => return,
                host::VmDisk::Read(reading) => {
                    disk.vm = Some(reading);
                    (None, disk.vm_unreadable.take().is_some())
                }
                host::VmDisk::Unreadable(why) => {
                    let began = disk.vm_unreadable.is_none().then(|| why.clone());
                    disk.vm_unreadable = Some(why);
                    (began, false)
                }
            }
        };
        if let Some(why) = began {
            warn!(
                "autolimiter: cannot read free space on the Linux VM's disk ({}) — gating Docker \
                 jobs on the host volume alone until it can be read",
                crate::untrusted::for_log(&why, 200)
            );
        }
        if ended {
            info!("autolimiter: the Linux VM's disk can be read again");
        }
        self.disk_gate_moved(at_ms);
    }

    /// Log the disk gate closing to every job, or opening again, once per
    /// crossing, after either reading has moved.
    fn disk_gate_moved(&self, at_ms: u64) {
        let (refusal, floor_gib, crossed, reading) = {
            let mut inner = self.inner.lock().unwrap();
            let disk = &mut inner.disk;
            let refusal = disk.refusal(at_ms, DISK_CHARGE_MIB);
            let crossed = disk.closed != refusal.is_some();
            disk.closed = refusal.is_some();
            (
                refusal,
                disk.admission.floor_gib(),
                crossed,
                disk.docker_reading(at_ms),
            )
        };
        if crossed {
            match (&refusal, floor_gib, reading) {
                (Some(wait), _, _) => warn!(
                    "autolimiter: {} — starting no Docker job until there is room (ADR-0024)",
                    wait.view().detail
                ),
                (None, Some(floor), Some(reading)) => info!(
                    "autolimiter: {} GiB free on {}, room for a {} GiB charge above the {floor} \
                     GiB admission floor — resuming Docker admission",
                    host::fmt_gib(reading.free_mib),
                    reading.volume.describe(),
                    host::fmt_gib(DISK_CHARGE_MIB)
                ),
                (None, _, _) => {}
            }
        }
        // Parked claims re-check at once, so room that has come back is taken now
        // rather than at their next retry.
        self.wake.notify_waiters();
    }

    /// [`Self::try_admit_charged`] for a test that has no guard to hand the
    /// ledger entry to.
    #[cfg(test)]
    fn try_admit(&self, ticket: u64, reservation: impl Into<Reservation>) -> Result<(), Wait> {
        self.try_admit_charged(ticket, reservation).map(|_| ())
    }

    /// [`Self::try_admit_charged`] with the guard [`Self::admit`] would hand
    /// out, for a test that must end the job it admitted.
    #[cfg(test)]
    fn try_admit_guard(
        self: &Arc<Self>,
        reservation: impl Into<Reservation>,
    ) -> Result<AdmissionGuard, Wait> {
        self.try_admit_charged(NO_TICKET, reservation)
            .map(|admitted| AdmissionGuard {
                limiter: self.clone(),
                reservation: admitted.reservation,
                ramp: Some(admitted.ramp),
                ticket: None,
                extra: admitted.extra,
                repo: None,
            })
    }

    /// What admission reads before it takes `inner`: the operator's word and the
    /// settings. Each lock is taken alone and let go. `cfg` has to be, because
    /// [`Self::snapshot`] holds it while it takes `inner`; so a caller calls this
    /// before it takes either.
    fn preset(&self) -> Preset {
        let p75 = self.reserving_p75(now_ms());
        let held = self.hold.lock().unwrap().as_ref().map(|h| h.reason.clone());
        let paused = self.current_pause();
        let grow_hold = self.grow_hold.load(Ordering::SeqCst);
        let cfg = self.cfg.read().unwrap();
        Preset {
            p75,
            held,
            paused,
            grow_hold,
            headroom_mib: cfg.headroom_mib,
            band_mib: cfg.band_mib,
            ceiling: cfg.hard_ceiling.limit(),
            cpu: cfg.cpu,
        }
    }

    /// Everything [`decide`] judges a Docker job on, with nothing set aside for an
    /// older claim. Read under `inner`, which the caller holds, so the machine
    /// gate's floor and the ledgers are the counts an admission then adds to: two
    /// callers cannot both see an empty host. The clock is read here too, never
    /// before: a wall judged or a disk read later than `now_ms` would look dated in
    /// the future.
    fn facts<'a>(&self, preset: Preset, inner: &'a Inner) -> Facts<'a> {
        let now = now_ms();
        let available = self.available_mib.load(Ordering::SeqCst);
        Facts {
            now_ms: now,
            held: preset.held,
            paused: preset.paused,
            grow_hold: preset.grow_hold,
            machine: self.current_machine_hold().map(|h| self.machine_wait(h)),
            light_extras_on: self.light_extras_on.load(Ordering::SeqCst),
            docker_inflight: inner.docker_inflight,
            light_extras: inner.light_extras,
            macos_running: inner.vm.macos_running,
            docker_reachable: self.docker_reachable(),
            probe_fault: self.probe_fault(),
            disk: Cow::Borrowed(&inner.disk),
            wall: docker_wall_refusal(
                inner.vm.wall_required,
                &inner.vm.wall.at(inner.vm.wall_at_ms, now),
            ),
            ceiling: preset.ceiling,
            adoption_pending: self.adoption_pending.load(Ordering::SeqCst),
            p75: preset.p75,
            budget_mib: self.budget_mib.load(Ordering::SeqCst),
            reserved_mib: inner.reserved_mib,
            cpu: preset.cpu,
            cpu_budget_mcpu: (self.ncpu.load(Ordering::SeqCst) > 0)
                .then(|| self.cpu_budget_mcpu.load(Ordering::SeqCst)),
            reserved_mcpu: inner.reserved_mcpu,
            set_aside: SetAside::default(),
            available_mib: (available != AVAILABLE_UNKNOWN).then_some(available),
            headroom_mib: preset.headroom_mib,
            band_mib: preset.band_mib,
            frozen: inner.frozen,
            pressure: self.cpu_pressure(),
            cpu_frozen: inner.cpu_frozen,
        }
    }

    /// The serialized admission critical section: read the facts, ask [`decide`]
    /// and, on pass, debit the ledger. Sync (no await while the lock is held) so it
    /// can't race. The gates and their order are `decide`'s; what it moved is
    /// recorded here, on a refusal too.
    ///
    /// On a pass, returns what [`Admitted`] holds: the disk-ledger entry, the
    /// reservation as debited, and whether it came in as a light extra.
    fn try_admit_charged(
        &self,
        ticket: u64,
        reservation: impl Into<Reservation>,
    ) -> Result<Admitted, Wait> {
        let res = reservation.into();
        let preset = self.preset();
        let mut inner = self.inner.lock().unwrap();
        let mut facts = self.facts(preset, &inner);
        facts.set_aside = inner.set_aside(
            ticket,
            facts.p75,
            facts.budget_mib,
            facts.cpu_budget_mcpu.unwrap_or(0),
        );
        let now = facts.now_ms;
        let Decision { verdict, after } = decide(&facts, &res);
        // ADR-0061 §2: thirty minutes of refusals is one of the two triggers for
        // growing the Linux VM's disk; one admission restarts the clock.
        match after.disk_gate {
            Some(DiskGate::Refused) => crate::vm::grow::global().gate_refused(now),
            Some(DiskGate::Passed) => crate::vm::grow::global().gate_passed(),
            None => {}
        }
        inner.frozen = after.frozen;
        inner.cpu_frozen = after.cpu_frozen;
        let pass = verdict?;
        inner.reserved_mib += pass.debit_mib;
        inner.shadow_reserved_mib += res.shadow_mib;
        inner.shadow_reserved_p90_mib += res.shadow_p90_mib;
        inner.reserved_mcpu += res.mcpu;
        inner.docker_inflight += 1;
        if pass.extra {
            inner.light_extras += 1;
        }
        let baseline = inner.disk.docker_reading(now);
        Ok(Admitted {
            ramp: inner.disk.admitted(now, res.disk_mib, baseline),
            reservation: Reservation {
                mib: pass.debit_mib,
                ..res
            },
            extra: pass.extra,
        })
    }

    /// The last VM CPU-pressure reading, if there is one.
    fn cpu_pressure(&self) -> Option<f64> {
        match self.cpu_pressure.load(Ordering::SeqCst) {
            PRESSURE_UNKNOWN => None,
            hundredths => Some(hundredths as f64 / 100.0),
        }
    }

    /// Record one VM CPU-pressure reading and step the CPU Gate 2 hysteresis.
    ///
    /// Stepped here, on every reading, and not only when an admission happens to
    /// look: a spike that nobody was waiting through must still freeze the gate, or
    /// the next arrival would be admitted at a pressure between the two thresholds
    /// on the strength of a history it never saw. Tracked in every mode, so the
    /// dashboard can show what `auto` would do before it is on.
    fn observe_cpu_pressure(&self, some_avg60: Option<f64>) {
        let stored = match some_avg60 {
            Some(p) if p.is_finite() && p >= 0.0 => (p * 100.0).round() as u64,
            _ => PRESSURE_UNKNOWN,
        };
        self.cpu_pressure.store(stored, Ordering::SeqCst);
        let Some(pct) = self.cpu_pressure() else {
            return;
        };
        let cpu = self.cfg.read().unwrap().cpu;
        let mut inner = self.inner.lock().unwrap();
        let was = inner.cpu_frozen;
        inner.cpu_frozen = cpu_hysteresis(was, pct, &cpu);
        if cpu.mode.enabled() && inner.cpu_frozen != was {
            if inner.cpu_frozen {
                warn!(
                    "autolimiter: VM CPU pressure {pct:.1}% ≥ {}% — pausing admission until it \
                     falls to {}%",
                    cpu.pause_pressure, cpu.resume_pressure
                );
            } else {
                info!(
                    "autolimiter: VM CPU pressure {pct:.1}% ≤ {}% — resuming admission",
                    cpu.resume_pressure
                );
            }
        }
    }

    /// Learn from a run that has just ended (see [`Learner::learn`]), and surface a
    /// warning when its class escalated. Returns whether the run taught anything,
    /// which is what its `outcome` line's `class` records.
    pub fn learn(&self, class: &str, label: &str, run: &FinishedRun) -> bool {
        let mut warnings = self.warnings.lock().unwrap();
        let Some(outcome) = self.fold(class, label, run) else {
            return false;
        };
        let oom_bumped = outcome.oom_bumped;
        self.apply(&mut warnings, class, outcome);
        if let Some((runner, dind)) = oom_bumped {
            info!("{label}: OOM force-bumped cap to runner={runner} dind={dind} MiB");
        }
        true
    }

    /// Learn from a run in the audit log (startup only), so caps survive a restart
    /// without a re-profiling storm. It restores the state the live run left and says
    /// nothing: warnings are for live runs.
    pub fn replay(&self, class: &str, label: &str, run: &FinishedRun) {
        self.fold(class, label, run);
    }

    /// [`Learner::learn`] under the config and the budget in force.
    fn fold(&self, class: &str, label: &str, run: &FinishedRun) -> Option<Outcome> {
        let budget = self.budget_mib.load(Ordering::SeqCst);
        self.learner.learn(
            class,
            label,
            run,
            self.reserve_mode(),
            &self.rules(),
            budget,
        )
    }

    /// [`Self::learn`] from a report, for tests that need a class learned.
    #[cfg(test)]
    pub(crate) fn record_run(&self, class: &str, label: &str, report: &docker::RunReport) {
        self.learn(class, label, &report.into());
    }

    /// Act on what the learner says changed: the class's panel warnings, and the
    /// parked claims its caps may have made room for.
    fn apply(&self, warnings: &mut Warnings, class: &str, outcome: Outcome) {
        // A shrunk cap frees ledger room — nudge waiters. A run of a class whose
        // memory is pinned moved no cap.
        let caps_moved = outcome.memory.is_some();
        for (kind, change) in [
            (WarnKind::Cpu, outcome.cpu),
            (WarnKind::Memory, outcome.memory),
        ] {
            match change {
                Some(Warning::Raise(msg)) => push_warning(warnings, class, kind, msg),
                Some(Warning::Clear) => clear_warning(warnings, class, kind),
                None => {}
            }
        }
        if caps_moved {
            self.wake.notify_waiters();
        }
    }

    /// Pin a class to an operator-set cap the learner won't touch: see
    /// [`Learner::pin`].
    pub fn pin(&self, class: &str, limits: Limits) {
        let rules = self.rules();
        let mut warnings = self.warnings.lock().unwrap();
        let outcome = self.learner.pin(class, limits, &rules);
        self.apply(&mut warnings, class, outcome);
    }

    /// Un-pin a class, returning its caps — and its CPU shares, if pinned — to
    /// learned control.
    pub fn unpin(&self, class: &str) {
        self.learner.unpin(class, &self.rules());
    }

    /// The pinned caps, for persistence to the overrides file: see
    /// [`Learner::pinned_caps`].
    pub fn pinned_caps(&self) -> HashMap<String, Limits> {
        self.learner.pinned_caps()
    }

    // --- live tuning + probes ---------------------------------------------

    /// Apply a live tuning change to the autolimiter knobs and recompute the
    /// budget. Any `None` leaves that knob unchanged.
    pub fn set_tuning(
        &self,
        reserve_mib: Option<u64>,
        headroom_mib: Option<u64>,
        margin: Option<f64>,
        native_concurrency: Option<usize>,
        hard_ceiling: Option<HardCeiling>,
    ) {
        // The margin moves the would-be p75 reservations with it.
        let mut refresh: Option<Rules> = None;
        {
            let mut cfg = self.cfg.write().unwrap();
            if let Some(r) = reserve_mib {
                cfg.reserve_mib = r;
            }
            if let Some(h) = headroom_mib {
                cfg.headroom_mib = h;
            }
            if let Some(m) = margin {
                cfg.margin = m;
                refresh = Some(Rules::of(&cfg));
            }
            if let Some(n) = native_concurrency {
                cfg.native_concurrency = n;
            }
            if let Some(c) = hard_ceiling {
                cfg.hard_ceiling = c;
            }
        }
        if let Some(rules) = refresh {
            self.learner.refresh_shadows(&rules);
        }
        self.recompute_budget();
        self.wake.notify_waiters();
    }

    fn recompute_budget(&self) {
        let (floor, cpu) = {
            let cfg = self.cfg.read().unwrap();
            (cfg.reserve_mib, cfg.cpu)
        };
        // Planned within the machine's share, where one is declared (ADR-0021
        // §2b): the smaller of the VM and what the share leaves CI. The reserve is
        // measured on the same terms (§3): `reserve_mib`, or the co-tenants'
        // 24-hour peak if that is larger.
        let (total, ncpu, reserve) = {
            let machine = self.machine.lock().unwrap();
            (
                machine.plan_mem_mib(self.mem_total_mib.load(Ordering::SeqCst)),
                machine.plan_ncpu(self.ncpu.load(Ordering::SeqCst)),
                machine.reserve_mib(floor, now_ms()),
            )
        };
        // A budget of zero means "not measured yet" to Gate 1. A measured VM whose
        // reserve takes all of it gets one MiB instead, so a parked claim says the
        // budget is too small rather than that nobody has measured it.
        let budget = match total {
            0 => 0,
            total => total.saturating_sub(reserve).max(1),
        };
        let was = self.budget_mib.swap(budget, Ordering::SeqCst);
        self.cpu_budget_mcpu
            .store(cpu_budget_mcpu(ncpu, &cpu), Ordering::SeqCst);
        if was == 0 && budget > 0 {
            let budget = self.budget_mib.load(Ordering::SeqCst);
            self.learner.relearn_all(&self.rules(), budget);
            self.wake.notify_waiters();
        }
    }

    /// Probe the VM total and core count and set the initial budgets. Call once at
    /// startup before admitting, so Gate 1 has a real ceiling.
    pub async fn prime_budget(&self) {
        match docker::probe_mem_total_mib().await {
            Ok(total) => {
                self.mem_total_mib.store(total, Ordering::SeqCst);
                self.recompute_budget();
                let planned = self.machine.lock().unwrap().plan_mem_mib(total);
                let floor = self.cfg.read().unwrap().reserve_mib;
                let reserve = self.machine.lock().unwrap().reserve_mib(floor, now_ms());
                info!(
                    "autolimiter: budget {} MiB (VM {}{} − reserve {}{})",
                    self.budget_mib.load(Ordering::SeqCst),
                    total,
                    if planned < total {
                        format!(", planned within the machine's share at {planned}")
                    } else {
                        String::new()
                    },
                    reserve,
                    if reserve > floor {
                        format!(", the co-tenants' 24 h peak over reserve_mib {floor}")
                    } else {
                        String::new()
                    }
                );
            }
            Err(e) => warn!("autolimiter: initial VM-memory probe failed: {e}"),
        }
        match docker::probe_ncpu().await {
            Ok(ncpu) => {
                self.ncpu.store(ncpu, Ordering::SeqCst);
                self.recompute_budget();
                let cpu = self.cfg.read().unwrap().cpu;
                let planned = self.machine.lock().unwrap().plan_ncpu(ncpu);
                let cores = if planned < ncpu {
                    format!("{planned} of the VM's {ncpu}, within the machine's share,")
                } else {
                    format!("VM {ncpu}")
                };
                info!(
                    "autolimiter: CPU budget {} cores ({cores} × {} − reserve {}), CPU admission {}",
                    fmt_cores(self.cpu_budget_mcpu.load(Ordering::SeqCst)),
                    cpu.overcommit,
                    cpu.reserve_cpus,
                    cpu.mode.as_str()
                );
            }
            Err(e) => warn!("autolimiter: initial VM CPU-count probe failed: {e}"),
        }
    }

    /// Fold one pressure probe into Gate 0, both Gate 2s and the fallback.
    pub(crate) fn observe_probe(
        &self,
        probe_image: &str,
        probe: Result<docker::VmPressure, ProbeFailure>,
        now_ms: u64,
    ) {
        let failure = match probe {
            Ok(pressure) => {
                self.available_mib
                    .store(pressure.mem_available_mib, Ordering::SeqCst);
                self.observe_memory(Some(pressure.mem_available_mib), now_ms);
                // A kernel without PSI answers the memory half and not this
                // one: CPU Gate 2 then fails open, and liveness is unaffected.
                self.observe_cpu_pressure(pressure.cpu_some_avg60);
                // One good probe is proof of life: reopen Gate 0 immediately
                // rather than making a recovered daemon serve out a penalty.
                let run = std::mem::take(&mut *self.probe_failures.lock().unwrap()).run;
                if self.probe_misses.swap(0, Ordering::SeqCst) >= UNHEALTHY_AFTER {
                    info!("autolimiter: Docker reachable again — resuming admission");
                } else if run >= UNHEALTHY_AFTER {
                    info!("autolimiter: the memory probe works again — resuming admission");
                }
                crate::logline::repeats().cleared(PRESSURE_PROBE_KEY);
                return;
            }
            Err(failure) => failure,
        };
        let e = &failure.error;
        // Every tick while it fails: once per error, and hourly.
        if crate::logline::repeats().fresh(PRESSURE_PROBE_KEY, e, std::time::Instant::now()) {
            warn!("autolimiter: VM pressure probe failed: {e}");
        }
        self.available_mib
            .store(AVAILABLE_UNKNOWN, Ordering::SeqCst);
        self.observe_cpu_pressure(None);
        // ADR-0033 §3: under real pressure the probe is what fails, so a failure
        // right after a low reading trips the fallback, whether Docker answers or not.
        self.observe_memory(None, now_ms);
        let run = {
            let mut failures = self.probe_failures.lock().unwrap();
            failures.run = failures.run.saturating_add(1);
            if failure.docker_answers {
                failures.answered = Some(format!(
                    "the memory probe (image {probe_image}) fails although Docker answers: {}",
                    crate::untrusted::for_log(e, 200)
                ));
            }
            failures.run
        };
        // Only the crossings log, so a long outage doesn't spam.
        if failure.docker_answers {
            let was_down = self.probe_misses.swap(0, Ordering::SeqCst) >= UNHEALTHY_AFTER;
            if was_down || run == UNHEALTHY_AFTER {
                warn!(
                    "autolimiter: Docker answers but the memory probe (image {probe_image}) \
                     has failed {run} times in a row — refusing admission until it works, \
                     not restarting Docker"
                );
            }
        } else {
            let misses = self.probe_misses.fetch_add(1, Ordering::SeqCst) + 1;
            if misses == UNHEALTHY_AFTER {
                warn!(
                    "autolimiter: Docker unreachable after {misses} probes — \
                     refusing admission until it answers"
                );
            }
        }
    }

    /// The background memory-tick: re-probe the VM's pressure (and, less often, its
    /// total and core count), then wake waiters so both Gate 2s re-check. Runs for
    /// the process life.
    pub async fn probe_loop(self: Arc<Self>) {
        let mut tick: u32 = 0;
        loop {
            tokio::time::sleep(MEM_TICK).await;
            let probe_image = self.cfg.read().unwrap().probe_image.clone();
            let probe = match docker::probe_vm_pressure(&probe_image).await {
                Ok(pressure) => Ok(pressure),
                // The probe is a container, so its failure may be its own. Ask the
                // daemon before anything reads this as Docker being down.
                Err(e) => Err(ProbeFailure {
                    error: e.to_string(),
                    docker_answers: docker::daemon_answers().await,
                }),
            };
            self.observe_probe(&probe_image, probe, now_ms());
            tick = tick.wrapping_add(1);
            let periodic = tick.is_multiple_of(TOTAL_EVERY);
            // Re-probe the VM total periodically — or every tick until the budget
            // is first established, so a failed startup probe recovers in seconds
            // (not a full TOTAL_EVERY cycle) once Docker is up.
            if periodic || self.budget_mib.load(Ordering::SeqCst) == 0 {
                if let Ok(total) = docker::probe_mem_total_mib().await {
                    self.mem_total_mib.store(total, Ordering::SeqCst);
                    self.recompute_budget();
                }
            }
            // The core count on the same terms, so a VM CPU resize is
            // tracked without a restart.
            if periodic || self.ncpu.load(Ordering::SeqCst) == 0 {
                if let Ok(ncpu) = docker::probe_ncpu().await {
                    self.ncpu.store(ncpu, Ordering::SeqCst);
                    self.recompute_budget();
                }
            }
            // ADR-0021 §2a: a VM larger than the machine's share is checked on every
            // re-probe, not only at boot, since a VM resize is tracked without a
            // restart — but warned about only when it changes, and hourly while it
            // stands (`logline::Repeats`), and said once when it clears.
            if periodic {
                let macos_mib = self.macos_allowance_mib();
                let found = self.machine.lock().unwrap().encroachment(
                    self.mem_total_mib.load(Ordering::SeqCst),
                    self.ncpu.load(Ordering::SeqCst),
                    macos_mib,
                );
                let repeats = crate::logline::repeats();
                if found.is_empty() {
                    if repeats.cleared(ENCROACHMENT_KEY) {
                        info!("machine: faber's VMs fit the machine share again");
                    }
                } else if repeats.fresh(
                    ENCROACHMENT_KEY,
                    &found.join("\n"),
                    std::time::Instant::now(),
                ) {
                    for msg in found {
                        warn!("machine: {msg}");
                    }
                }
            }
            self.wake.notify_waiters();
        }
    }

    /// The disk tick (ADR-0024 §1): read free space on the volume backing Docker
    /// every [`DISK_TICK`] and store it for the disk gate, which may do no I/O of
    /// its own. Runs for the process life.
    ///
    /// Deliberately apart from every Docker call, the probe loop's included. The
    /// reading matters most once Docker has stopped answering, because it is also
    /// what holds a restart back from a full disk (ADR-0024 §2). So the volume's
    /// path is resolved once and kept — resolving it asks `docker info` on Linux —
    /// and resolved again only after a measurement fails, in case Docker's
    /// data-root moved. A resolution that fails keeps the path already known.
    ///
    /// On a host whose Docker runs in faber's Linux VM, the VM's own disk is read
    /// too, after the host volume and only while Docker answers (#410): it is the
    /// one Docker jobs fill, and the Mac's `df` cannot see into it.
    pub async fn disk_loop(self: Arc<Self>) {
        let mut path: Option<String> = None;
        let mut resolve = true;
        loop {
            if resolve {
                if let Some(found) = host::docker_data_path().await {
                    path = Some(found);
                }
            }
            let free = match &path {
                Some(p) => host::disk_free_mib(p).await,
                None => None,
            };
            resolve = free.is_none();
            self.observe_disk_free(free, now_ms());
            // The Linux VM's disk, where there is one (#410), after the host
            // volume so a slow container start never delays that reading. Only
            // while Docker answers: a probe of a daemon known to be down would
            // only time out, and the last reading ages out meanwhile.
            if crate::platform::host::has_linux_vm() && self.docker_reachable() {
                let probe_image = self.cfg.read().unwrap().probe_image.clone();
                let vm = host::read_linux_vm_disk(&probe_image).await;
                self.observe_vm_disk(vm, now_ms());
            }
            tokio::time::sleep(DISK_TICK).await;
        }
    }

    /// A snapshot for the dashboard.
    pub fn snapshot(&self) -> LimiterView {
        // Read on their own, before the other locks: admission takes each of these
        // alone and lets it go before it takes `inner`.
        let hold = self.current_hold();
        let preset = self.preset();
        let warnings: Vec<WarningItem> = self
            .warnings
            .lock()
            .unwrap()
            .iter()
            .rev()
            .map(|((class, kind), text)| WarningItem {
                key: format!(
                    "{}:{class}",
                    match kind {
                        WarnKind::Memory => "memory",
                        WarnKind::Cpu => "cpu",
                    }
                ),
                text: text.clone(),
            })
            .collect();
        let docker_reachable = self.docker_reachable();
        // Before `inner` is taken: it locks `machine` and then `inner` itself.
        let vm = self.vm_view();
        let floor = self.cfg.read().unwrap().reserve_mib;
        let macos_mib = self.macos_allowance_mib();
        let (machine, cotenant) = {
            let m = self.machine.lock().unwrap();
            let now = now_ms();
            (
                m.view(
                    now,
                    self.mem_total_mib.load(Ordering::SeqCst),
                    self.ncpu.load(Ordering::SeqCst),
                    macos_mib,
                ),
                m.cotenant_view(floor, now),
            )
        };
        let gates = self.gates.snapshot();
        let reserve = {
            let (mode, unknown) = {
                let cfg = self.cfg.read().unwrap();
                (
                    cfg.reserve.mode(),
                    cfg.reserve.unknown().map(str::to_string),
                )
            };
            self.fallback.lock().unwrap().view(mode, unknown, now_ms())
        };
        let cfg = self.cfg.read().unwrap();
        let inner = self.inner.lock().unwrap();
        let available = self.available_mib.load(Ordering::SeqCst);
        let ncpu = self.ncpu.load(Ordering::SeqCst);
        let pressure = self.cpu_pressure();
        let ClassViews { classes, oom_held } = self.learner.views();
        let budget_mib = self.budget_mib.load(Ordering::SeqCst);
        let available_mib = (available != AVAILABLE_UNKNOWN).then_some(available);
        let budget_mcpu = self.cpu_budget_mcpu.load(Ordering::SeqCst);
        let disk = inner
            .disk
            .view(now_ms(), inner.waiters.values().map(|r| r.disk_mib));
        // What admission itself would say, asked over the facts it would read, with
        // no claim waiting. `reservation_for` would take `cfg` again while it is held
        // here.
        let reserves: Vec<Reservation> = classes.iter().map(ClassCapView::reserves).collect();
        let headroom = admission::forecast(
            self.facts(preset, &inner),
            &reserves,
            Rules::of(&cfg).unknown_reservation(true),
        );
        LimiterView {
            budget_mib,
            available_mib,
            docker_reachable,
            reserved_mib: inner.reserved_mib,
            reserved_p75_mib: inner.shadow_reserved_mib,
            reserved_p90_mib: inner.shadow_reserved_p90_mib,
            window: cfg.window,
            reserve,
            docker_inflight: inner.docker_inflight,
            // The flag is only stepped when a claim asks, so memory that recovered
            // with nobody waiting must not read as frozen; nor, as for CPU below,
            // must a stale flag without a reading.
            frozen: inner.frozen
                && available_mib.is_some_and(|mib| {
                    admission::memory_hysteresis(true, mib, cfg.headroom_mib, cfg.band_mib)
                }),
            reserve_mib: cfg.reserve_mib,
            headroom_mib: cfg.headroom_mib,
            margin: cfg.margin,
            native_concurrency: cfg.native_concurrency,
            hard_ceiling: cfg.hard_ceiling.limit(),
            hard_ceiling_setting: cfg.hard_ceiling,
            hold,
            cpu: CpuView {
                mode: cfg.cpu.mode.as_str(),
                ncpu: (ncpu > 0).then_some(ncpu),
                budget_mcpu,
                reserved_mcpu: inner.reserved_mcpu,
                pressure,
                // Without a reading the gate fails open, so a stale flag must not
                // read as a pause.
                frozen: inner.cpu_frozen && pressure.is_some(),
                overcommit: cfg.cpu.overcommit,
                reserve_cpus: cfg.cpu.reserve_cpus,
                profiling_cpus: cfg.cpu.profiling_cpus,
            },
            disk,
            vm,
            machine,
            cotenant,
            gates,
            headroom,
            classes,
            warnings: warnings.iter().map(|w| w.text.clone()).collect(),
            warning_items: warnings,
            oom_held,
        }
    }
}

/// Whether a restored co-tenant peak above `reserve_mib` is a warning at boot:
/// only when it is [`RESERVE_LOG_STEP_MIB`] or more over, the step the running
/// loop already treats as worth a line. A smaller excess is information.
fn reserve_is_worth_a_warning(reserve: u64, floor: u64) -> bool {
    reserve.saturating_sub(floor) >= RESERVE_LOG_STEP_MIB
}

/// The co-tenant reserve in force, as the log says it (ADR-0021 §3).
fn reserve_line(reserve: u64, floor: u64) -> String {
    if reserve > floor {
        let (reserve, floor) = host::fmt_gib_pair(reserve, floor);
        format!(
            "Gate 1 holds back {reserve}, the peak the Docker VM's other tenants used in the \
             last 24 h, rather than reserve_mib's {floor} (ADR-0021 §3)"
        )
    } else {
        format!(
            "Gate 1 holds back reserve_mib's {} GiB: the Docker VM's other tenants used no \
             more in the last 24 h (ADR-0021 §3)",
            host::fmt_gib(floor)
        )
    }
}

/// `ncpu × 1000 × overcommit − reserve_cpus × 1000` millicores, saturating at zero.
fn cpu_budget_mcpu(ncpu: u64, cpu: &CpuConfig) -> u64 {
    let budget = (ncpu as f64 * 1000.0 * cpu.overcommit - cpu.reserve_cpus * 1000.0).round();
    if budget.is_finite() && budget > 0.0 {
        budget as u64
    } else {
        0
    }
}

/// Step the CPU Gate 2 hysteresis with one reading: freeze at or above the pause
/// threshold, thaw at or below the resume threshold, hold in between.
fn cpu_hysteresis(frozen: bool, pct: f64, cpu: &CpuConfig) -> bool {
    if pct >= cpu.pause_pressure {
        true
    } else if pct <= cpu.resume_pressure {
        false
    } else {
        frozen
    }
}

// --- dashboard views -------------------------------------------------------

/// The CPU half of the limiter's state (ADR-0019).
#[derive(Debug, Clone, Serialize)]
pub struct CpuView {
    /// `"auto"`, `"off"` or `"unstated"`.
    pub mode: &'static str,
    /// The VM's core count, once probed.
    pub ncpu: Option<u64>,
    /// `0` until the core count is known.
    pub budget_mcpu: u64,
    /// CPU reserved by running jobs — tracked in every mode.
    pub reserved_mcpu: u64,
    /// VM CPU PSI `some avg60` (percent), when the kernel reports one.
    pub pressure: Option<f64>,
    /// The pressure hysteresis is in its paused state. It is tracked in every mode
    /// but holds admission only in `auto`; `false` while there is no reading.
    pub frozen: bool,
    pub overcommit: f64,
    pub reserve_cpus: f64,
    pub profiling_cpus: f64,
}

/// The disk gate's state (ADR-0024 §1).
#[derive(Debug, Clone, Serialize)]
pub struct DiskView {
    /// `"on"`, `"off"` or `"unstated"`.
    pub mode: &'static str,
    /// The admission floor in GiB — `null` unless `on`.
    pub floor_gib: Option<u64>,
    /// The latest reading of free space on the Docker volume (MiB), fresh or not;
    /// `null` before the first. Measured in every mode, so the dashboard shows what
    /// a floor would see before anyone sets one. Where two volumes are read, the
    /// tighter of those still fresh: the one the gate acts on (#410).
    pub free_mib: Option<u64>,
    /// Which volume `free_mib` is of: `docker`, `mac_vms` or `linux_vm` (#410).
    /// `null` with it.
    pub volume: Option<host::DiskVolume>,
    /// How old that reading is, in seconds.
    pub reading_age_s: Option<u64>,
    /// Whether it is recent enough to be evidence. A stale one holds nothing shut.
    pub fresh: bool,
    /// The host volume's own latest reading (MiB), fresh or not (#410). On a
    /// macOS SYSTEM host, the Mac's volume holding the VM disks; elsewhere the
    /// same as `free_mib`.
    pub host_free_mib: Option<u64>,
    /// The Linux VM's disk's latest reading (MiB), fresh or not; `null` where
    /// there is no Linux VM or it has never been read (#410).
    pub vm_free_mib: Option<u64>,
    /// How old that reading is, in seconds.
    pub vm_reading_age_s: Option<u64>,
    /// Why the Linux VM's disk could not be read at the last attempt; `null`
    /// while it can. The gate then acts on the host volume alone (#410).
    pub vm_unreadable: Option<String>,
    /// Docker admissions of the last ten minutes, still counted as writing their
    /// first gigabytes…
    pub ramping: usize,
    /// …and what they were charged between them, in MiB: each its own — 10 GiB
    /// for a dind job, 3 GiB for any other (ADR-0032 §1).
    pub held_mib: u64,
    /// The charge the gate is holding a parked claim back for, in MiB: that of the
    /// longest-waiting claim whose own charge free space cannot cover above the
    /// floor. `null` when it holds none back. Beside the free space and the floor,
    /// it is what says a dind job parks while light jobs still run.
    pub charge_mib: Option<u64>,
    /// The gate refuses every Docker job right now, even one charged a light job's
    /// 3 GiB. Only ever while `on`.
    pub closed: bool,
    /// The Linux VM's disk: its real size, its ceiling, and a pending grow and
    /// what it waits for (ADR-0061 §2, §6). `null` where no grow loop runs.
    pub vm_grow: Option<crate::vm::grow::GrowView>,
}

/// The VMs' admission (ADR-0026): the wall as a state of its own, and the macOS
/// class. Additive: an older reader ignores it.
#[derive(Debug, Clone, Serialize)]
pub struct VmView {
    /// `"open"`, `"red"`, `"out_of_date"` or `"unread"`: the wall's verdict.
    /// Anything but `open` stops every new VM job, and Docker's too once
    /// `wall_required`. Jobs already running finish.
    pub wall: &'static str,
    /// Why the wall is not open, in a sentence; `null` when it is.
    pub wall_detail: Option<String>,
    /// Docker admission waits on the wall too (Docker runs in the Linux VM).
    pub wall_required: bool,
    /// The macOS VM session (ADR-0051): `"not_required"` (no session account
    /// recorded), `"unprobed"`, `"up"`, `"down"` or `"no_account"` (the record
    /// names an account this host lacks). Anything but `up` and `not_required`
    /// refuses new macOS VM jobs.
    pub session: &'static str,
    /// What to do about a session that is not up, and why; `null` otherwise.
    pub session_detail: Option<String>,
    pub macos_running: usize,
    pub macos_cap: usize,
    /// What one macOS VM is planned at (MiB): the layout's figure, the least a
    /// VM is charged. A VM whose profile is larger is charged that instead.
    pub macos_vm_mib: u64,
    /// The total charged to the macOS VMs running now against the share (MiB):
    /// each one's own charge (#21).
    pub macos_charged_mib: u64,
    /// The Linux VM's memory reserved inside the share (MiB).
    pub linux_vm_mib: u64,
    /// The gate refusing a macOS VM job right now, if one does.
    pub refusal: Option<WaitView>,
    /// Every VM the supervisor reports, with its state from the supervisor's
    /// fixed set. Empty until a supervisor has listed.
    pub vms: Vec<VmRow>,
    /// Seconds since the least recently answered supervisor list (per VM kind)
    /// last answered; `null` before any has.
    /// The popover shows an "as of" once it is over twice the poll interval.
    pub listed_age_s: Option<u64>,
    /// Whether the Linux image is the pinned one, and how the golden images
    /// stand as one (`verified`, `unverified`, `verifying`, `failed:<check>` or
    /// `unknown`, ADR-0049 §7).
    pub images: ImagesView,
    /// macOS jobs wait for a verified golden image (ADR-0049 §7).
    pub golden_required: bool,
    /// Each golden image a `macos-vm` profile names, and how it stands.
    pub golden: Vec<GoldenView>,
    /// The kept runner image is missing from the Linux VM's Docker, or could not
    /// be loaded into it; `null` when it is there or none is configured.
    pub runner_image: Option<String>,
}

/// One VM as the supervisor reports it, with what the daemon knows of its size
/// and job (popover/vms/anatomy.md § 5). Display only: nothing gates on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VmRow {
    pub slot: u8,
    pub kind: VmKind,
    pub state: VmState,
    pub stop_reason: Option<StopReason>,
    /// When the supervisor started it (epoch seconds), for the row's age.
    pub started_unix: u64,
    /// `null` = not known: a macOS VM whose claim matches no in-flight job.
    pub cpus: Option<u8>,
    pub memory_mib: Option<u32>,
    /// The job a macOS VM serves; `null` for the Linux VM (its jobs are
    /// `docker_inflight`) and for a VM no in-flight job claims.
    pub job: Option<VmJob>,
    /// The VM's claim: the join key to its in-flight job, never serialized (it
    /// names a job).
    #[serde(skip)]
    pub claim: String,
}

/// The job a macOS VM serves. `job_name` is GitHub's text and a fork or
/// untrusted-actor job controls it, so it is `null` for those: the row names
/// the repo only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VmJob {
    pub repo: String,
    pub job_name: Option<String>,
}

/// What an in-flight macOS VM job tells its VM's row: the orchestrator holds the
/// claims, the limiter holds the rows, and [`join_vm_jobs`] joins them on `claim`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmJobFacts {
    /// `claim_id(runner_name)`: the claim the VM was started under.
    pub claim: String,
    /// The serving profile's VM size.
    pub cpus: u8,
    pub memory_mib: u32,
    pub repo: String,
    /// `None` for a fork or untrusted-actor job, or one with no name known.
    pub job_name: Option<String>,
}

/// Fill the size and job of each macOS row whose claim an in-flight job holds.
/// A row no job claims (a VM adopted after a restart, say) keeps `null`s.
pub fn join_vm_jobs(vms: &mut [VmRow], jobs: &[VmJobFacts]) {
    for row in vms.iter_mut().filter(|r| r.kind == VmKind::Macos) {
        if let Some(j) = jobs.iter().find(|j| j.claim == row.claim) {
            row.cpus = Some(j.cpus);
            row.memory_mib = Some(j.memory_mib);
            row.job = Some(VmJob {
                repo: j.repo.clone(),
                job_name: j.job_name.clone(),
            });
        }
    }
}

/// How one image stands against the digest this release pins (ADR-0026: a release
/// that bumps it shows the image out of date until `sudo faber setup` runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ImageStanding {
    /// Not judged yet, or no such image on this host.
    #[default]
    Unknown,
    Current,
    OutOfDate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub struct ImagesView {
    pub linux: ImageStanding,
    /// The golden images' verification, the worst of them (#268): judged on this
    /// host, not against a pinned digest, since every host builds its own.
    pub macos: Summary,
}

/// One golden image in `/api/state` (ADR-0049 §7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GoldenView {
    pub image: String,
    /// `verified`, `unverified`, `verifying`, `failed:<check>` or `unknown`.
    pub standing: Summary,
    /// What is wrong and what to do; `null` when verified.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LimiterView {
    pub budget_mib: u64,
    pub available_mib: Option<u64>,
    /// `false` once Gate 0 has closed on a daemon that does not answer — the
    /// admission stall is a dead daemon, not a full budget. Without this the two
    /// look identical from the outside. `true` when only the probe is broken.
    pub docker_reachable: bool,
    pub reserved_mib: u64,
    /// What the running jobs would hold under ADR-0033's p75 reservation (MiB),
    /// summed as `reserved_mib` is. Measured only; no gate reads it.
    pub reserved_p75_mib: u64,
    /// What the running jobs would hold under ADR-0066's p90 reservation (MiB).
    /// Measured only; no gate reads it.
    pub reserved_p90_mib: u64,
    /// `[autolimit] window`: how many runs a class's window holds when full. The
    /// p75 and p90 figures equal the cap until it is, and the dashboard says how
    /// far along it is. Additive.
    pub window: usize,
    /// ADR-0033 §2, §4: the configured reserve mode, the one in force, and the
    /// fallback's trips and next re-arm. Additive.
    pub reserve: ReserveView,
    pub docker_inflight: usize,
    pub frozen: bool,
    pub reserve_mib: u64,
    pub headroom_mib: u64,
    pub margin: f64,
    pub native_concurrency: usize,
    /// The ceiling in force (`auto` resolved to its number, `off` = `None`). Kept
    /// numeric so an older menu-bar app still reads this view.
    pub hard_ceiling: Option<usize>,
    /// The ceiling *setting*: `"auto"`, `"off"` or a number.
    pub hard_ceiling_setting: HardCeiling,
    /// The operator's hold on new Docker admissions (issue #66): its reason and
    /// since when. Always present in the JSON — `null` when admission is not held.
    pub hold: Option<Hold>,
    /// CPU-aware admission (ADR-0019).
    pub cpu: CpuView,
    /// The disk gate (ADR-0024).
    pub disk: DiskView,
    /// VM admission and the wall (ADR-0026).
    pub vm: VmView,
    /// The machine, its share, and what the VM leaves it (ADR-0021).
    pub machine: MachineView,
    /// Gate 1's reserve and the co-tenant peak behind it (ADR-0021 §3).
    /// `reserve_mib` above is the floor; `cotenant.reserve_mib` is in force.
    pub cotenant: CoTenantView,
    /// Per gate, since this process started: claims parked there now, arrivals,
    /// time spent, and admissions it bound (issue #85). Keyed by
    /// [`WaitView::gate`]; a gate nothing has parked at is absent.
    pub gates: BTreeMap<String, GateCount>,
    /// How many more Docker jobs of a typical size admission would take right now,
    /// and the gate that runs out first (for the tray's hero). `null` while the
    /// memory budget is not measured yet.
    pub headroom: Option<HeadroomView>,
    pub classes: Vec<ClassCapView>,
    pub warnings: Vec<String>,
    /// The same warnings with a stable `key` each, in the same order, so the
    /// operator can dismiss one (ADR a-warning-that-does-not-stop-jobs-can-be-dismissed).
    /// `warnings` stays for older clients.
    pub warning_items: Vec<WarningItem>,
    /// ADR-0053: classes OOM-killed recently and held at the escalation threshold,
    /// most OOMs first. The popover and the dashboard raise each as an attention
    /// row; a pin clears it.
    pub oom_held: Vec<OomHeldView>,
}

/// How much more Docker work admission would take, and what stops it.
///
/// The gates each answer yes or no for one job; the tray wants "room for N more"
/// and the gate that will say no first, which `/api/state` alone cannot give it
/// honestly (the ledgers, the ceiling and the disk floor are in different units).
///
/// It is admission's own answer: [`admission::forecast`] asks [`decide`] for one
/// typical job after another, as if no claim were waiting, until one is refused.
/// So a job that goes in only because nothing is running counts: one under a
/// machine hold, and one that wants more CPU than the whole budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeadroomView {
    /// More Docker jobs of `job_mib`/`job_mcpu` that would be admitted now, counted
    /// up to a thousand.
    pub jobs: u64,
    /// The gate that refuses the job after those, keyed like [`WaitView::gate`]:
    /// whichever one a real claim would then park at.
    pub binds: String,
    /// The typical job size the count is in: what the ledgers debit for it.
    pub job_mib: u64,
    pub job_mcpu: u64,
}

/// Who a set-aside is held for, in a refusal's text (ADR-0036).
fn setaside_for(priority: bool) -> &'static str {
    if priority {
        "a priority claim"
    } else {
        "an older claim"
    }
}

/// A pressure probe that gave no reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProbeFailure {
    pub error: String,
    /// Whether the daemon answered when asked right after
    /// ([`docker::daemon_answers`]): the evidence that tells a broken probe from a
    /// dead Docker.
    pub docker_answers: bool,
}

/// The failed probes since the last good one.
#[derive(Debug, Default)]
struct ProbeFailures {
    run: u32,
    /// What the latest of them that Docker answered through said.
    answered: Option<String>,
}

/// Why [`Limiter::try_admit_charged`] refused: the first gate that said no, with the
/// numbers it said no on, in the order [`decide`] checks them.
///
/// Every parked Docker claim carries its latest one (see [`Wait::view`]), so a
/// host admitting nothing always says why. Before this, a claim parked behind a
/// zero ceiling nobody remembered setting looked exactly like one parked behind a
/// full budget.
#[derive(Debug, Clone, PartialEq)]
pub enum Wait {
    /// The operator's hold, with the reason they gave.
    Held { reason: String },
    /// faber is paused (ADR-0023), by the operator or by the janitor for the
    /// length of a reclamation.
    Paused { by: Pause },
    /// The machine's own memory (ADR-0021 §2c, ADR-0032 §3): macOS reports
    /// pressure, or swap is growing. Holds macOS VM claims too.
    Machine(MachineHold),
    /// [`Wait::Machine`] while the Docker VM is itself larger than the share
    /// leaves CI (#160): the VM never returns memory, so the pressure will not
    /// clear until it is resized, and faber runs one job at a time meanwhile.
    MachineVm {
        level: PressureLevel,
        vm_mib: u64,
        left_mib: u64,
        /// `[host] machine_hold_light_extras` is on: light jobs run beside the one.
        light_extras: bool,
    },
    /// Gate 0: the availability probe has missed enough times in a row that
    /// Docker counts as down.
    DockerUnreachable,
    /// Gate 0 too: the probe has failed as many times in a row while Docker
    /// answers ([`Limiter::probe_fault`]), so nothing reads the VM's memory.
    MemoryProbe { why: String },
    /// The disk gate (ADR-0024 §1): free space on the Docker volume, less what
    /// `ramping` recent admissions were charged (`held_mib`) and less this job's
    /// own charge (`charge_mib`, ADR-0032 §1), is under the admission floor.
    Disk {
        free_mib: u64,
        /// Which volume was short (#410).
        volume: host::DiskVolume,
        ramping: usize,
        held_mib: u64,
        charge_mib: u64,
        floor_gib: u64,
    },
    /// Gate 0b (ADR-0011 §5): containers from before the restart are still being
    /// enumerated, so the ledger does not yet describe this host.
    Adoption,
    /// The hard ceiling on concurrent Docker jobs.
    Ceiling { inflight: usize, max: usize },
    /// Gate 1: the memory ledger. `budget_mib == 0` is a VM not measured yet.
    /// `setaside_mib` is what the longest-waiting claim has set aside, which only
    /// the head itself may spend.
    Memory {
        need_mib: u64,
        reserved_mib: u64,
        budget_mib: u64,
        setaside_mib: u64,
        /// The set-aside is held for a priority repo's claim that this one,
        /// being from another repo, queues behind (ADR-0036).
        setaside_priority: bool,
    },
    /// CPU Gate 1 (ADR-0019), on the same terms in millicores. `need_mcpu` is
    /// already clamped to the budget, as the gate checks it.
    Cpu {
        need_mcpu: u64,
        reserved_mcpu: u64,
        budget_mcpu: u64,
        setaside_mcpu: u64,
        setaside_priority: bool,
    },
    /// Gate 2: live VM memory, too low for this job or frozen below `headroom`
    /// until it recovers past `resume_mib`.
    VmMemory {
        need_mib: u64,
        available_mib: u64,
        headroom_mib: u64,
        resume_mib: u64,
        frozen: bool,
    },
    /// CPU Gate 2 (ADR-0019): VM CPU pressure, paused until it falls to `resume`.
    CpuPressure { pressure: f64, resume: f64 },
    /// A VM gate (ADR-0026): the wall, the macOS class cap, or a VM's share of
    /// memory and disk.
    Vm(VmRefusal),
    /// [`Wait::Machine`] or [`Wait::MachineVm`] for a claim parked past
    /// [`PARKED_LONG_MS`] while every job holding the floor is of its own
    /// repository (#80): it says what the hold says, then that one of those jobs
    /// may be waiting on this claim. Only the text differs; admission is the same.
    Stalled {
        inner: Box<Wait>,
        /// Whole minutes parked.
        parked_min: u64,
        /// The claim is light and `[host] machine_hold_light_extras` is off, so
        /// turning it on lets the claim run beside the floor's job.
        key_would_help: bool,
    },
}

impl Wait {
    /// The gate's key and a line saying why, short enough for a narrow row.
    pub fn view(&self) -> WaitView {
        let (gate, detail) = match self {
            Wait::Held { reason } => ("held", format!("Docker admission held: {reason}")),
            Wait::Paused { by } => (
                "paused",
                match by {
                    Pause::Operator => "faber is paused — nothing new starts until it resumes",
                    Pause::Reclaim => "paused while the janitor reclaims disk",
                }
                .to_string(),
            ),
            Wait::Machine(hold) => hold.view(),
            Wait::Stalled {
                inner,
                parked_min,
                key_would_help,
            } => {
                let detail = inner.view().detail;
                let gate = match inner.as_ref() {
                    Wait::Machine(hold) => hold.view().0,
                    _ => "machine-pressure",
                };
                let fix = if *key_would_help {
                    "turn on [host] machine_hold_light_extras so this light job can run beside it"
                } else {
                    "cancel the run of the job that waits on this one"
                };
                (
                    gate,
                    format!(
                        "{detail}. A running job of this repository may be waiting on this one \
                         (parked {parked_min} min): {fix}"
                    ),
                )
            }
            Wait::MachineVm {
                level,
                vm_mib,
                left_mib,
                light_extras,
            } => ("machine-pressure", {
                let (vm, left) = crate::host::fmt_gib_pair(*vm_mib, *left_mib);
                let pace = if *light_extras {
                    "one job at a time, plus up to 2 light ones"
                } else {
                    "one job at a time"
                };
                format!(
                    "macOS memory pressure is {} and the Docker VM ({vm}) is larger than the \
                         machine share leaves for CI ({left}): resize the VM — running {pace}",
                    level.as_str()
                )
            }),
            Wait::DockerUnreachable => ("docker", "Docker is not answering".to_string()),
            Wait::MemoryProbe { why } => ("memory-probe", why.clone()),
            Wait::Disk {
                free_mib,
                volume,
                ramping,
                held_mib,
                charge_mib,
                floor_gib,
            } => {
                // What is held is said only when something is: then free space may
                // read well above the floor and still be refused, and this is why.
                let held = match ramping {
                    0 => String::new(),
                    n => format!(
                        " ({} GiB held for {n} job{} still starting)",
                        host::fmt_gib(*held_mib),
                        if *n == 1 { "" } else { "s" }
                    ),
                };
                // The job's own charge is always said (ADR-0032 §1): it is what
                // tells a parked dind job from the light jobs still running.
                (
                    "disk",
                    format!(
                        "{} GiB free on {}{held}, needs {} GiB above the {floor_gib} GiB \
                         admission floor",
                        host::fmt_gib(*free_mib),
                        volume.describe(),
                        host::fmt_gib(*charge_mib)
                    ),
                )
            }
            Wait::Vm(refusal) => refusal.describe(),
            Wait::Adoption => (
                "adoption",
                "adopting containers from before the restart".to_string(),
            ),
            Wait::Ceiling { inflight, max } => (
                "ceiling",
                format!("hard ceiling: {inflight} of {max} Docker jobs running"),
            ),
            Wait::Memory {
                need_mib,
                reserved_mib,
                budget_mib,
                setaside_mib,
                setaside_priority,
            } => {
                let free = budget_mib.saturating_sub(*reserved_mib);
                let detail = if *budget_mib == 0 {
                    "memory budget not measured yet".to_string()
                } else if *need_mib > *budget_mib {
                    format!("needs {need_mib} MiB, more than the whole {budget_mib} MiB budget")
                } else if *need_mib <= free {
                    // It fits on its own: what it may not take is the head's room.
                    format!(
                        "needs {need_mib} MiB, {free} MiB free of {budget_mib} MiB, \
                         {setaside_mib} MiB set aside for {}",
                        setaside_for(*setaside_priority)
                    )
                } else {
                    format!("needs {need_mib} MiB, {free} MiB free of {budget_mib} MiB")
                };
                ("memory", detail)
            }
            Wait::Cpu {
                need_mcpu,
                reserved_mcpu,
                budget_mcpu,
                setaside_mcpu,
                setaside_priority,
            } => {
                let free = budget_mcpu.saturating_sub(*reserved_mcpu);
                let detail = if *budget_mcpu == 0 {
                    "no CPU budget left after the reserve: one job at a time".to_string()
                } else if *need_mcpu <= free {
                    format!(
                        "needs {} cores, {} free of {}, {} set aside for {}",
                        fmt_cores(*need_mcpu),
                        fmt_cores(free),
                        fmt_cores(*budget_mcpu),
                        fmt_cores(*setaside_mcpu),
                        setaside_for(*setaside_priority)
                    )
                } else {
                    format!(
                        "needs {} cores, {} free of {}",
                        fmt_cores(*need_mcpu),
                        fmt_cores(free),
                        fmt_cores(*budget_mcpu)
                    )
                };
                ("cpu", detail)
            }
            Wait::VmMemory {
                need_mib,
                available_mib,
                headroom_mib,
                resume_mib,
                frozen,
            } => {
                let detail = if *frozen {
                    format!(
                        "VM memory frozen under pressure: {available_mib} MiB available, \
                         resumes at {resume_mib} MiB"
                    )
                } else {
                    format!(
                        "VM memory: {available_mib} MiB available, needs {need_mib} + \
                         {headroom_mib} MiB headroom"
                    )
                };
                ("vm-memory", detail)
            }
            Wait::CpuPressure { pressure, resume } => (
                "cpu-pressure",
                format!("VM CPU pressure {pressure:.0}%, resumes at {resume:.0}%"),
            ),
        };
        WaitView::new(gate, detail)
    }
}

/// Why a parked claim is waiting, as the dashboard and the tray read it: the gate
/// that holds it, and a line saying why.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WaitView {
    /// `held`, `paused`, `machine-pressure`, `swap`, `docker`, `memory-probe`,
    /// `disk`, `adoption`, `ceiling`, `memory`, `cpu`, `vm-memory` or `cpu-pressure`
    /// from admission ([`Wait`]); `image`, `image-pull`, `pool`, `repo-held`, `refused-job`,
    /// `image-missing` or `github` from the waits a claim can park in before it
    /// gets there; `wasted` for a claim demoted as likely wasted (ADR-0063 §5),
    /// whatever gate refused it.
    pub gate: String,
    pub detail: String,
}

impl WaitView {
    pub fn new(gate: &str, detail: impl Into<String>) -> Self {
        Self {
            gate: gate.to_string(),
            detail: detail.into(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn the_reserve_line_never_shows_one_figure_on_both_sides() {
        let line = super::reserve_line(4128, 4096);
        assert!(
            line.contains("4128 MiB") && line.contains("4096 MiB"),
            "{line}"
        );
        let line = super::reserve_line(5 * 1024, 4 * 1024);
        assert!(line.contains("5 GiB") && line.contains("4 GiB"), "{line}");
    }

    #[test]
    fn the_boot_reserve_is_a_warning_only_from_one_log_step_over() {
        let floor = 4096;
        assert!(!super::reserve_is_worth_a_warning(floor + 32, floor));
        assert!(!super::reserve_is_worth_a_warning(
            floor + super::RESERVE_LOG_STEP_MIB - 1,
            floor
        ));
        assert!(super::reserve_is_worth_a_warning(
            floor + super::RESERVE_LOG_STEP_MIB,
            floor
        ));
    }

    use super::*;
    use crate::docker::{CpuUsage, ResourceLimits, RunReport};
    use crate::learner::container_limits;
    use crate::machine::PressureLevel;

    pub(crate) fn cfg() -> AutoLimitConfig {
        AutoLimitConfig {
            reserve_mib: 2048,
            headroom_mib: 1024,
            band_mib: 512,
            profiling_cap_mib: 4096,
            margin: 1.5,
            escalation_frac: 0.5,
            window: 3,
            native_concurrency: 2,
            probe_image: "busybox".to_string(),
            hard_ceiling: HardCeiling::Off,
            cpu: crate::config::CpuConfig::default(),
            reserve: crate::config::ReserveSetting::Unstated,
            priority_repos: vec!["Acme/Tooling".to_string()],
        }
    }

    pub(crate) fn report(runner: u64, dind: u64) -> RunReport {
        RunReport {
            job_ok: true,
            runner_peak_mib: Some(runner),
            dind_peak_mib: Some(dind),
            ..Default::default()
        }
    }

    /// An open host with room for ten 1 GiB jobs and nothing else binding; each
    /// test narrows one thing.
    fn open_facts() -> Facts<'static> {
        Facts {
            now_ms: 1_000_000,
            held: None,
            paused: None,
            grow_hold: false,
            machine: None,
            light_extras_on: false,
            docker_inflight: 0,
            light_extras: 0,
            macos_running: 0,
            docker_reachable: true,
            probe_fault: None,
            disk: Cow::Owned(DiskLedger::default()),
            wall: None,
            ceiling: None,
            adoption_pending: false,
            p75: false,
            budget_mib: 10 * 1024,
            reserved_mib: 0,
            cpu: CpuConfig {
                mode: CpuMode::Off,
                ..CpuConfig::default()
            },
            cpu_budget_mcpu: Some(8000),
            reserved_mcpu: 0,
            set_aside: SetAside::default(),
            available_mib: None,
            headroom_mib: 1024,
            band_mib: 512,
            frozen: false,
            pressure: None,
            cpu_frozen: false,
        }
    }

    /// The forecast over `facts` with these learned classes, `(mib, mcpu)` each.
    fn headroom_of(facts: &Facts<'_>, classes: &[(u64, u64)]) -> Option<HeadroomView> {
        let classes: Vec<_> = classes.iter().map(|&(mib, mcpu)| res(mib, mcpu)).collect();
        admission::forecast(facts.clone(), &classes, res(8192, 4000))
    }

    fn headroom(facts: &Facts<'_>) -> Option<HeadroomView> {
        headroom_of(facts, &[(1024, 1000)])
    }

    #[test]
    fn headroom_ceiling_binds() {
        let mut i = open_facts();
        i.ceiling = Some(4);
        i.docker_inflight = 1;
        let h = headroom(&i).unwrap();
        assert_eq!((h.jobs, h.binds.as_str()), (3, "ceiling"));
        assert_eq!((h.job_mib, h.job_mcpu), (1024, 1000));
    }

    #[test]
    fn headroom_sizes_the_typical_job_by_what_admission_debits() {
        let class = ClassCapView {
            key: "k".into(),
            label: "k".into(),
            runner_mib: 3072,
            dind_mib: 1024,
            status: CapStatus::Learned,
            pinned: false,
            samples: 3,
            runner_mcpu: 1000,
            dind_mcpu: 0,
            cpu_status: CapStatus::Learned,
            cpu_pinned: false,
            reserve_p75_runner_mib: 1536,
            reserve_p75_dind_mib: 512,
            reserve_p75_mib: 2048,
            p75_runs: 0,
            p75_trips: 0,
            reserve_p90_runner_mib: 1536,
            reserve_p90_dind_mib: 512,
            reserve_p90_mib: 2048,
            p90_runs: 0,
            p90_trips: 0,
            peaks_runner_mib: vec![],
            peaks_dind_mib: vec![],
            censored_runner: vec![],
            censored_dind: vec![],
        };
        let mut i = open_facts();
        i.reserved_mib = 2048;
        // "max": the cap sizes the job, as before.
        let h = admission::forecast(i.clone(), &[class.reserves()], res(8192, 4000)).unwrap();
        assert_eq!((h.job_mib, h.jobs), (4096, 2));
        // "p75": the ledger holds p75 debits, so the job is sized in p75 too.
        i.p75 = true;
        let h = admission::forecast(i, &[class.reserves()], res(8192, 4000)).unwrap();
        assert_eq!((h.job_mib, h.jobs), (2048, 4));
        // No p75 figure yet: debits the cap in either mode.
        let bare = ClassCapView {
            reserve_p75_mib: 0,
            ..class
        };
        assert_eq!(debit_mib(&bare.reserves(), true), 4096);
    }

    #[test]
    fn headroom_memory_binds_and_wins_a_tie_by_admission_order() {
        let mut i = open_facts();
        i.reserved_mib = 7 * 1024;
        let h = headroom(&i).unwrap();
        assert_eq!((h.jobs, h.binds.as_str()), (3, "memory"));
        // The ceiling ties at 3 and comes first.
        i.ceiling = Some(3);
        assert_eq!(headroom(&i).unwrap().binds, "ceiling");
    }

    #[test]
    fn headroom_vm_memory_binds_on_live_availability() {
        let mut i = open_facts();
        i.available_mib = Some(3 * 1024 + 1024);
        let h = headroom(&i).unwrap();
        assert_eq!((h.jobs, h.binds.as_str()), (3, "vm-memory"));
    }

    #[test]
    fn headroom_ignores_cpu_unless_auto() {
        let mut i = open_facts();
        i.reserved_mcpu = 7000;
        assert_eq!(headroom(&i).unwrap().binds, "memory");
        i.cpu.mode = CpuMode::Auto;
        let h = headroom(&i).unwrap();
        assert_eq!((h.jobs, h.binds.as_str()), (1, "cpu"));
    }

    #[test]
    fn headroom_disk_binds_when_on_and_fresh_and_is_ignored_when_stale() {
        // 20 GiB free over a 10 GiB floor: 10 GiB spare = 3 light jobs of 3 GiB.
        let with_disk = |admission, age_ms| {
            let mut i = open_facts();
            i.disk = Cow::Owned(DiskLedger {
                admission,
                reading: Some(DiskReading {
                    free_mib: 20 * 1024,
                    at_ms: i.now_ms - age_ms,
                    volume: host::DiskVolume::Docker,
                }),
                ..DiskLedger::default()
            });
            i
        };
        let h = headroom(&with_disk(DiskAdmission::Floor(10), 0)).unwrap();
        assert_eq!((h.jobs, h.binds.as_str()), (3, "disk"));
        let stale = with_disk(DiskAdmission::Floor(10), 900_000);
        assert_eq!(headroom(&stale).unwrap().binds, "memory");
        let off = with_disk(DiskAdmission::Off, 0);
        assert_eq!(headroom(&off).unwrap().binds, "memory");
    }

    #[test]
    fn headroom_is_zero_when_admission_is_shut() {
        let mut i = open_facts();
        i.held = Some("VM resize pending".to_string());
        let h = headroom(&i).unwrap();
        assert_eq!((h.jobs, h.binds.as_str()), (0, "held"));
    }

    #[test]
    fn headroom_job_size_is_the_median_class_else_the_unknown_reservation() {
        let i = open_facts();
        let h = headroom_of(&i, &[(500, 100), (4000, 900), (1000, 300)]).unwrap();
        assert_eq!((h.job_mib, h.job_mcpu), (1000, 300));
        let h = headroom_of(&i, &[]).unwrap();
        assert_eq!((h.job_mib, h.job_mcpu), (8192, 4000));
        // A zero-sized class must not be counted for ever.
        assert!(headroom_of(&i, &[(0, 0)]).is_some());
    }

    #[test]
    fn headroom_is_none_until_the_budget_is_measured() {
        let mut i = open_facts();
        i.budget_mib = 0;
        assert_eq!(headroom(&i), None);
    }

    #[test]
    fn headroom_takes_the_cap_and_the_debit_from_one_class() {
        let class = |cap, p75| Reservation {
            shadow_mib: p75,
            ..res(cap, 1000)
        };
        let classes = [class(9000, 1000), class(3000, 2000), class(2500, 2500)];
        let mut i = open_facts();
        i.p75 = true;
        // The median debit is 2000, and that class's cap 3000: room for one cap.
        i.available_mib = Some(i.headroom_mib + 3000);
        let h = admission::forecast(i.clone(), &classes, res(8192, 4000)).unwrap();
        assert_eq!(
            (h.job_mib, h.jobs, h.binds.as_str()),
            (2000, 1, "vm-memory")
        );
        i.available_mib = Some(i.headroom_mib + 2999);
        let h = admission::forecast(i, &classes, res(8192, 4000)).unwrap();
        assert_eq!((h.jobs, h.binds.as_str()), (0, "vm-memory"));
    }

    #[test]
    fn headroom_stops_counting_at_a_thousand_jobs() {
        let mut i = open_facts();
        i.budget_mib = 1 << 30;
        let h = headroom(&i).unwrap();
        assert_eq!((h.jobs, h.binds.as_str()), (1000, "memory"));
    }

    #[test]
    fn deciding_moves_only_what_the_gates_it_reached_move() {
        let job = res(1024, 1000);
        let after = |i: &Facts<'_>| {
            let after = decide(i, &job).after;
            (after.disk_gate, after.frozen, after.cpu_frozen)
        };
        // Both live gates have something to thaw, but only once they are reached.
        let mut i = open_facts();
        i.available_mib = Some(9000);
        i.pressure = Some(0.0);
        (i.frozen, i.cpu_frozen) = (true, true);
        i.held = Some("VM resize pending".to_string());
        assert_eq!(
            after(&i),
            (None, true, true),
            "refused before the disk gate"
        );
        i.held = None;
        i.disk = Cow::Owned(DiskLedger {
            admission: DiskAdmission::Floor(10),
            reading: Some(DiskReading {
                free_mib: 1024,
                at_ms: i.now_ms,
                volume: host::DiskVolume::Docker,
            }),
            ..DiskLedger::default()
        });
        assert_eq!(after(&i), (Some(DiskGate::Refused), true, true));
        i.disk = Cow::Owned(DiskLedger::default());
        i.reserved_mib = i.budget_mib;
        assert_eq!(after(&i), (Some(DiskGate::Passed), true, true));
        i.reserved_mib = 0;
        i.available_mib = Some(900);
        assert_eq!(after(&i), (Some(DiskGate::Passed), true, true));
        i.available_mib = Some(9000);
        assert_eq!(after(&i), (Some(DiskGate::Passed), false, false));
    }

    #[test]
    fn snapshot_serializes_headroom_with_its_four_keys() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        let v = serde_json::to_value(lim.snapshot()).unwrap();
        assert!(v["headroom"].is_null(), "no budget yet");
        lim.set_vm_total_for_test(1 << 20);
        let v = serde_json::to_value(lim.snapshot()).unwrap();
        let h = v["headroom"].as_object().expect("headroom object");
        for k in ["jobs", "binds", "job_mib", "job_mcpu"] {
            assert!(h.contains_key(k), "missing {k}");
        }
    }

    /// 20 GiB of budget and nothing learned, so the typical job is an unknown
    /// class's: 8192 MiB and 5 CPUs, two of which fit. The machine's share is
    /// declared, so its pressure holds admission, and is too small to narrow the
    /// budget.
    fn forecast_limiter(c: AutoLimitConfig) -> Arc<Limiter> {
        let lim = Limiter::new(c, &HashMap::new());
        lim.set_machine_share(MachineShare {
            keep_memory_gib: Some(4),
            keep_cpus: Some(2),
        });
        lim.set_vm_total_for_test(2048 + 20_480);
        lim
    }

    fn forecast(lim: &Limiter) -> (u64, String) {
        let h = lim.snapshot().headroom.expect("a measured budget");
        (h.jobs, h.binds)
    }

    /// The forecast, checked against admission itself: that many typical jobs go
    /// in, and the next is refused at the gate named. Leaves the jobs admitted.
    /// Only for a limiter with no VM memory reading, which admitting does not move.
    fn forecast_checked(lim: &Limiter, job: Reservation) -> (u64, String) {
        let said = forecast(lim);
        let mut jobs = 0;
        let refusal = loop {
            match lim.try_admit(NO_TICKET, job) {
                Ok(()) => jobs += 1,
                Err(wait) => break wait.view().gate,
            }
        };
        assert_eq!(said, (jobs, refusal), "the forecast against admission");
        said
    }

    const TYPICAL_MIB: u64 = 8192;
    const TYPICAL_MCPU: u64 = 5000;

    #[test]
    fn the_forecast_has_no_room_behind_a_disk_grow() {
        let lim = forecast_limiter(cfg());
        let job = res(TYPICAL_MIB, TYPICAL_MCPU);
        lim.set_grow_hold(true);
        assert_eq!(forecast_checked(&lim, job), (0, "held".to_string()));
        lim.set_grow_hold(false);
        assert_eq!(forecast_checked(&lim, job), (2, "memory".to_string()));
    }

    #[test]
    fn the_forecast_has_no_room_behind_a_required_wall_that_is_not_green() {
        let lim = forecast_limiter(cfg());
        let job = res(TYPICAL_MIB, TYPICAL_MCPU);
        lim.observe_wall(Judgement::Red("the checker found a hole".to_string()));
        assert_eq!(forecast(&lim), (2, "memory".to_string()), "not required");
        lim.set_wall_required(true);
        assert_eq!(forecast_checked(&lim, job), (0, "wall".to_string()));
        lim.observe_wall(Judgement::Green);
        assert_eq!(forecast_checked(&lim, job), (2, "memory".to_string()));
    }

    #[test]
    fn the_forecast_counts_the_one_job_a_machine_hold_lets_in() {
        let lim = forecast_limiter(cfg());
        let job = res(TYPICAL_MIB, TYPICAL_MCPU);
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Warn))), now_ms());
        assert_eq!(
            forecast_checked(&lim, job),
            (1, "machine-pressure".to_string())
        );
        // That job is running now.
        assert_eq!(forecast(&lim), (0, "machine-pressure".to_string()));
    }

    #[test]
    fn the_forecast_counts_the_light_extras_beside_a_machine_holds_job() {
        let lim = forecast_limiter(cfg());
        lim.set_light_extras(true);
        lim.pin("owner/demo::1::lint", container_limits(512, 256, 0.0));
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Warn))), now_ms());
        // The floor's job and two extras, as `LIGHT_EXTRAS_MAX` has it.
        assert_eq!(
            forecast_checked(&lim, res(768, TYPICAL_MCPU)),
            (3, "machine-pressure".to_string())
        );
    }

    #[test]
    fn the_forecast_admits_a_job_wider_than_the_cpu_budget_alone() {
        let lim = forecast_limiter(cfg_cpu(CpuMode::Auto));
        lim.set_ncpu_for_test(4);
        assert_eq!(lim.snapshot().cpu.budget_mcpu, 4000);
        let h = lim.snapshot().headroom.unwrap();
        assert_eq!(h.job_mcpu, TYPICAL_MCPU, "shown as reserved, not clamped");
        assert_eq!(
            forecast_checked(&lim, res(TYPICAL_MIB, TYPICAL_MCPU)),
            (1, "cpu".to_string())
        );
        // Anything on the CPU ledger, however small, and it no longer fits.
        let lim = forecast_limiter(cfg_cpu(CpuMode::Auto));
        lim.set_ncpu_for_test(4);
        let _running = lim.adopt(res(100, 100));
        assert_eq!(forecast(&lim), (0, "cpu".to_string()));
    }

    #[test]
    fn a_vm_memory_freeze_that_has_cleared_leaves_room_and_reading_it_changes_nothing() {
        let lim = forecast_limiter(cfg());
        let flags = || {
            let inner = lim.inner.lock().unwrap();
            (inner.frozen, inner.cpu_frozen)
        };
        lim.available_mib.store(900, Ordering::SeqCst);
        assert_eq!(forecast(&lim), (0, "vm-memory".to_string()));
        assert_eq!(flags(), (false, false), "a snapshot freezes nothing");
        assert!(lim.try_admit(NO_TICKET, 100).is_err());
        assert_eq!(flags(), (true, false));

        // Inside the band the freeze stands, whatever the job.
        lim.available_mib.store(1100, Ordering::SeqCst);
        assert_eq!(forecast(&lim), (0, "vm-memory".to_string()));
        assert!(lim.snapshot().frozen);

        // Recovered, with no claim having asked since.
        lim.available_mib.store(20_000, Ordering::SeqCst);
        assert_eq!(forecast(&lim), (2, "memory".to_string()));
        assert!(!lim.snapshot().frozen, "nor does the state call it frozen");
        assert_eq!(flags(), (true, false), "and thaws nothing");
        assert_eq!(
            forecast_checked(&lim, res(TYPICAL_MIB, TYPICAL_MCPU)),
            (2, "memory".to_string())
        );
        assert_eq!(flags(), (false, false), "an admission does");
    }

    #[test]
    fn under_p75_the_forecast_keeps_a_jobs_whole_cap_free_in_the_vm() {
        let (lim, k) = skewed(ReserveSetting::P75);
        lim.set_vm_total_for_test(2048 + 14 * 1024);
        let job = lim.reservation_for(k, true);
        assert_eq!((job.mib, job.shadow_mib), (9256, 1000), "cap and debit");
        assert_eq!(lim.snapshot().headroom.unwrap().job_mib, 1000);

        // Room for five debits above the headroom, and for no cap.
        lim.available_mib.store(1024 + 5000, Ordering::SeqCst);
        assert_eq!(
            lim.try_admit(NO_TICKET, job).unwrap_err().view().gate,
            "vm-memory"
        );
        assert_eq!(forecast(&lim), (0, "vm-memory".to_string()));

        // Exactly one cap's room: one job, by both.
        lim.available_mib.store(1024 + 9256, Ordering::SeqCst);
        assert_eq!(forecast(&lim), (1, "vm-memory".to_string()));
        assert_eq!(lim.try_admit(NO_TICKET, job), Ok(()));
    }

    #[test]
    fn the_forecast_names_the_gate_admission_names_as_each_one_opens() {
        // Every gate closed at once, then opened one at a time in admission's
        // order: at each step the forecast must stop where a real claim stops.
        let mut c = cfg_cpu(CpuMode::Auto);
        c.hard_ceiling = HardCeiling::Fixed(1);
        let lim = forecast_limiter(c);
        let job = res(TYPICAL_MIB, TYPICAL_MCPU);
        lim.set_ncpu_for_test(4); // a CPU budget of 4000
        let running = lim.adopt(res(20_000, 100)); // the ceiling's slot, and the memory
        lim.hold("VM resize pending".to_string(), 1_000);
        lim.pause(Pause::Operator);
        lim.set_grow_hold(true);
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Warn))), now_ms());
        lim.probe_misses.store(UNHEALTHY_AFTER, Ordering::SeqCst);
        lim.set_disk_admission(DiskAdmission::Floor(10));
        lim.set_disk_free_for_test(Some(1024), now_ms());
        lim.set_wall_required(true);
        lim.hold_for_adoption();
        lim.available_mib.store(900, Ordering::SeqCst);
        lim.set_cpu_pressure_for_test(Some(90.0));

        let shut_at = |gate: &str| {
            let refused = lim.try_admit(NO_TICKET, job).unwrap_err().view().gate;
            assert_eq!(refused, gate, "admission");
            assert_eq!(forecast(&lim), (0, gate.to_string()), "the forecast");
        };
        shut_at("held");
        assert!(lim.release_hold());
        shut_at("paused");
        assert!(lim.resume(Pause::Operator));
        shut_at("held"); // the disk grow's
        lim.set_grow_hold(false);
        shut_at("machine-pressure");
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Normal))), now_ms());
        shut_at("docker");
        lim.probe_misses.store(0, Ordering::SeqCst);
        *lim.probe_failures.lock().unwrap() = ProbeFailures {
            run: UNHEALTHY_AFTER,
            answered: Some("the memory probe fails".to_string()),
        };
        shut_at("memory-probe");
        *lim.probe_failures.lock().unwrap() = ProbeFailures::default();
        shut_at("disk");
        lim.set_disk_free_for_test(Some(400 * 1024), now_ms());
        shut_at("wall");
        lim.observe_wall(Judgement::Green);
        shut_at("ceiling");
        lim.cfg.write().unwrap().hard_ceiling = HardCeiling::Off;
        shut_at("adoption");
        lim.adoption_settled();
        shut_at("memory");
        drop(running);
        let running = lim.adopt(res(0, 100)); // holds CPU alone
        shut_at("cpu");
        drop(running);
        shut_at("vm-memory");
        lim.available_mib.store(200_000, Ordering::SeqCst);
        shut_at("cpu-pressure");
        lim.set_cpu_pressure_for_test(Some(5.0));
        assert_eq!(forecast(&lim), (1, "cpu".to_string()));
        assert_eq!(lim.try_admit(NO_TICKET, job), Ok(()));
    }

    #[tokio::test]
    async fn auto_hard_ceiling_caps_concurrent_docker_admissions() {
        // AUTO_HARD_CEILING is 4: a budget with plenty of room must still refuse
        // a 5th concurrent job, and freeing one of the four must let it in.
        let mut c = cfg();
        c.hard_ceiling = HardCeiling::Auto;
        let lim = Limiter::new(c, &HashMap::new());
        lim.set_vm_total_for_test(1 << 20); // budget far larger than 4 × 100 MiB

        let mut guards = Vec::new();
        for _ in 0..4 {
            guards.push(lim.admit(100.into(), |_| {}).await);
        }
        assert_eq!(lim.inner.lock().unwrap().docker_inflight, 4);

        // A 5th caller is refused by the ceiling, not the budget — it must park
        // rather than being admitted.
        let fifth = lim.admit(100.into(), |_| {});
        tokio::select! {
            biased;
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            _ = fifth => panic!("admitted a 5th job over the auto hard ceiling"),
        }

        // Freeing one of the four lets a new admission back in.
        guards.pop();
        let guard = lim.admit(100.into(), |_| {}).await;
        assert_eq!(lim.inner.lock().unwrap().docker_inflight, 4);
        drop(guard);
        drop(guards);
    }

    // --- ADR-0011 ---------------------------------------------------------

    #[test]
    fn adoption_charges_the_ledger_with_no_gate_and_releases_like_any_claim() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        // Budget deliberately left unprobed (0): Gate 1 would refuse everything,
        // and adoption must charge anyway — the container already holds the
        // memory, so refusing here would free nothing and only make the ledger
        // lie about a host that is genuinely full.
        let guard = lim.adopt(3000.into());
        assert_eq!(lim.inner.lock().unwrap().reserved_mib, 3000);
        assert_eq!(lim.inner.lock().unwrap().docker_inflight, 1);

        // With a real budget, a new claim now queues behind an honest number
        // rather than behind a zero.
        lim.mem_total_mib.store(6144, Ordering::SeqCst); // budget 4096
        lim.recompute_budget();
        assert!(
            lim.try_admit(NO_TICKET, 2000).is_err(),
            "3000 + 2000 > 4096"
        );
        assert!(lim.try_admit(NO_TICKET, 1000).is_ok());

        drop(guard);
        assert_eq!(lim.inner.lock().unwrap().reserved_mib, 1000);
    }

    /// ADR-0046 §7: a shared service server's memory debits the Docker budget
    /// while it runs, takes no job slot, and comes back on drop.
    #[test]
    fn a_service_hold_debits_the_budget_without_taking_a_job_slot() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst); // budget 4096
        lim.recompute_budget();
        let hold = lim.hold_service(2048);
        {
            let inner = lim.inner.lock().unwrap();
            assert_eq!(inner.reserved_mib, 2048);
            assert_eq!(inner.docker_inflight, 0, "a server is not a job");
        }
        assert!(
            lim.try_admit(NO_TICKET, 3000).is_err(),
            "2048 + 3000 > 4096: admission sees the server's memory as spent"
        );
        assert!(lim.try_admit(NO_TICKET, 2000).is_ok());
        drop(hold);
        assert_eq!(lim.inner.lock().unwrap().reserved_mib, 2000);
    }

    #[test]
    fn admission_is_held_shut_until_adoption_settles() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(20480, Ordering::SeqCst);
        lim.recompute_budget();
        // Everything else is open, so only the hold can be refusing.
        assert!(lim.try_admit(NO_TICKET, 100).is_ok());

        lim.hold_for_adoption();
        assert!(lim.awaiting_adoption());
        assert!(
            lim.try_admit(NO_TICKET, 100).is_err(),
            "a host that has not yet said what is running must admit nothing"
        );

        lim.adoption_settled();
        assert!(!lim.awaiting_adoption());
        assert!(lim.try_admit(NO_TICKET, 100).is_ok());
    }

    #[test]
    fn a_limiter_is_not_born_waiting_for_an_adoption_that_never_comes() {
        // Hosts with no Docker profile and every test construct a Limiter without an
        // adoption pass; defaulting the hold to *on* would deadlock them.
        let lim = Limiter::new(cfg(), &HashMap::new());
        assert!(!lim.awaiting_adoption());
    }

    #[test]
    fn gate1_blocks_when_ledger_full() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst); // budget = 6144 − 2048 = 4096
        lim.recompute_budget();
        // available unknown → Gate 2 open; Gate 1 alone.
        assert!(lim.try_admit(NO_TICKET, 4000).is_ok());
        assert!(lim.try_admit(NO_TICKET, 200).is_err()); // 4000 + 200 > 4096
    }

    #[test]
    fn gate2_freeze_band_hysteresis() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(20480, Ordering::SeqCst);
        lim.recompute_budget();
        // available just below headroom → freeze.
        lim.available_mib.store(900, Ordering::SeqCst);
        assert!(lim.try_admit(NO_TICKET, 100).is_err());
        // climbs to headroom but not headroom+band → stays frozen.
        lim.available_mib.store(1024, Ordering::SeqCst);
        assert!(lim.try_admit(NO_TICKET, 100).is_err());
        // clears the band → admits.
        lim.available_mib.store(4000, Ordering::SeqCst);
        assert!(lim.try_admit(NO_TICKET, 100).is_ok());
    }

    /// The regression this gate exists for: a crashed Docker VM left `budget`
    /// holding its last good value while the dead jobs' guards drained
    /// `reserved_mib` back to zero, and Gate 2 was skipped for want of a probe —
    /// so admission looked wide open and minted claims into a daemon that was
    /// never coming back.
    #[test]
    fn gate0_refuses_admission_when_docker_unreachable() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(20480, Ordering::SeqCst);
        lim.recompute_budget();
        // Exactly the post-crash shape: healthy stale budget, empty ledger, no
        // availability reading at all.
        lim.available_mib.store(AVAILABLE_UNKNOWN, Ordering::SeqCst);
        assert!(
            lim.try_admit(NO_TICKET, 1024).is_ok(),
            "a reachable daemon still admits"
        );

        lim.probe_misses.store(UNHEALTHY_AFTER, Ordering::SeqCst);
        assert!(!lim.docker_reachable());
        assert!(
            lim.try_admit(NO_TICKET, 1024).is_err(),
            "unreachable Docker must refuse even with budget to spare"
        );
        assert!(!lim.snapshot().docker_reachable);
    }

    #[test]
    fn gate0_refuses_while_the_linux_vm_is_not_in_service() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(20480, Ordering::SeqCst);
        lim.recompute_budget();
        // The probe is green, but the engine driver says its VM is booting: the
        // Docker faber would admit into is not served yet (ADR-0026).
        lim.set_engine_fault(Some("faber's Linux VM is booting (ADR-0026)".into()));
        assert!(!lim.docker_reachable());
        assert!(lim.try_admit(NO_TICKET, 1024).is_err());
        assert_eq!(
            lim.engine_fault().as_deref(),
            Some("faber's Linux VM is booting (ADR-0026)")
        );
        lim.set_engine_fault(None);
        assert!(lim.docker_reachable());
        assert!(lim.try_admit(NO_TICKET, 1024).is_ok());
    }

    #[test]
    fn gate0_tolerates_a_transient_probe_miss() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(20480, Ordering::SeqCst);
        lim.recompute_budget();
        // A blip short of the run still counts as reachable — a single missing
        // image or slow probe must not stall CI.
        lim.probe_misses
            .store(UNHEALTHY_AFTER - 1, Ordering::SeqCst);
        assert!(lim.docker_reachable());
        assert!(lim.try_admit(NO_TICKET, 1024).is_ok());
    }

    fn probe_failed(error: &str, docker_answers: bool) -> Result<docker::VmPressure, ProbeFailure> {
        Err(ProbeFailure {
            error: error.to_string(),
            docker_answers,
        })
    }

    fn probe_read(mem_available_mib: u64) -> Result<docker::VmPressure, ProbeFailure> {
        Ok(docker::VmPressure {
            mem_available_mib,
            cpu_some_avg60: None,
        })
    }

    #[test]
    fn a_probe_that_fails_while_docker_answers_is_not_a_dead_docker() {
        for error in [
            "vm-pressure probe failed: Unable to find image 'example-probe:1' locally",
            "vm-pressure probe failed: exec: \"sh\": executable file not found in $PATH",
            "vm-pressure probe failed: exec sh: permission denied",
            "vm-pressure probe failed: grep: /proc/meminfo: No such file or directory",
            "unparsable MemAvailable line: \"\"",
            // A pull that hangs times the probe out on a healthy engine.
            "docker run --rm exceeded 180s — no answer in time",
        ] {
            let lim = Limiter::new(cfg(), &HashMap::new());
            lim.set_vm_total_for_test(20_480);
            for _ in 1..UNHEALTHY_AFTER {
                lim.observe_probe("example-probe:1", probe_failed(error, true), now_ms());
            }
            assert!(lim.probe_fault().is_none(), "a blip is tolerated");
            assert!(lim.try_admit(NO_TICKET, 1024).is_ok());

            lim.observe_probe("example-probe:1", probe_failed(error, true), now_ms());
            assert!(lim.docker_reachable(), "{error}");
            let view = lim.try_admit(NO_TICKET, 1024).unwrap_err().view();
            assert_eq!(view.gate, "memory-probe");
            assert!(view.detail.starts_with(
                "the memory probe (image example-probe:1) fails although Docker answers: "
            ));
            let snap = lim.snapshot();
            assert!(snap.docker_reachable);
            assert_eq!(snap.headroom.unwrap().binds, "memory-probe");

            // The first good answer reopens it.
            lim.observe_probe("example-probe:1", probe_read(16_384), now_ms());
            assert!(lim.probe_fault().is_none());
            assert!(lim.try_admit(NO_TICKET, 1024).is_ok());
        }
    }

    #[test]
    fn a_docker_that_does_not_answer_is_unreachable_and_outranks_the_probe() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(20_480);
        let hang = || probe_failed("docker run --rm exceeded 180s — no answer in time", false);
        let broken = || probe_failed("vm-pressure probe failed: no such image", true);
        for _ in 0..UNHEALTHY_AFTER {
            lim.observe_probe("example-probe:1", hang(), now_ms());
        }
        assert!(!lim.docker_reachable());
        assert!(lim.probe_fault().is_none(), "one fault at a time");
        assert_eq!(
            lim.try_admit(NO_TICKET, 1024).unwrap_err(),
            Wait::DockerUnreachable
        );
        // Docker is back and the probe is not: no restart is due any more, and
        // admission waits for a good probe, as ever.
        lim.observe_probe("example-probe:1", broken(), now_ms());
        assert!(lim.docker_reachable());
        assert!(matches!(
            lim.try_admit(NO_TICKET, 1024),
            Err(Wait::MemoryProbe { .. })
        ));
        // Misses count from the last answer; the gate stays shut throughout.
        for _ in 1..UNHEALTHY_AFTER {
            lim.observe_probe("example-probe:1", hang(), now_ms());
            assert!(lim.docker_reachable());
            assert!(lim.try_admit(NO_TICKET, 1024).is_err());
        }
        lim.observe_probe("example-probe:1", hang(), now_ms());
        assert!(!lim.docker_reachable());
        lim.observe_probe("example-probe:1", probe_read(16_384), now_ms());
        assert!(lim.docker_reachable() && lim.try_admit(NO_TICKET, 1024).is_ok());
    }

    #[test]
    fn gate0_reopens_on_recovery() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(20480, Ordering::SeqCst);
        lim.recompute_budget();
        lim.probe_misses
            .store(UNHEALTHY_AFTER + 5, Ordering::SeqCst);
        assert!(lim.try_admit(NO_TICKET, 1024).is_err());
        // One good probe clears the whole streak, however long the outage ran.
        lim.probe_misses.store(0, Ordering::SeqCst);
        assert!(lim.docker_reachable());
        assert!(lim.try_admit(NO_TICKET, 1024).is_ok());
    }

    #[test]
    fn escalation_holds_and_warns() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst); // budget 4096, threshold 2048
        lim.recompute_budget();
        let k = "repo::1::heavy";
        // peak 2000 → want 3000 reservation on runner alone > 2048 threshold.
        lim.record_run(k, "heavy", &report(2000, 200));
        let (limits, _) = lim.limits_for(k, true);
        // Held at min(want, ceiling): the want (3000) is under the 4096 ceiling, so
        // the clamp leaves it alone — the guard must not round it *up* to 4096.
        assert_eq!(limits.runner.memory_mib, 3000);
        assert_eq!(limits.dind.memory_mib, 300);
        assert!(!lim.snapshot().warnings.is_empty());
        assert_eq!(lim.snapshot().classes[0].status, CapStatus::Warned);
    }

    #[test]
    fn a_replayed_oom_grows_once_the_budget_is_measured() {
        // Replay runs with no budget, so it can only clamp; the first measured
        // budget re-evaluates, or the first live run would die at the ceiling again.
        let lim = Limiter::new(cfg(), &HashMap::new());
        let k = "repo::1::ci";
        let oom = RunReport {
            oom_runner: true,
            ..report(4090, 100)
        };
        lim.replay(k, "ci", &FinishedRun::from(&oom));
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 4096);
        lim.mem_total_mib.store(20480 + 2048, Ordering::SeqCst);
        lim.recompute_budget();
        // 4090 × margin 1.5 = 6135: past the ceiling, under the 10240 threshold.
        assert_eq!(lim.limits_for(k, true).0.runner.memory_mib, 6135);
        assert_eq!(lim.snapshot().classes[0].status, CapStatus::Learned);
    }

    #[test]
    fn head_of_queue_reservation_is_set_aside_for_the_oldest_waiter() {
        // budget 4096. A 3000 MiB request parks first; a 2000 MiB one must not take
        // room the head needs, even though it would fit on its own.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst);
        lim.recompute_budget();
        let head = lim.take_ticket(3000);
        let junior = lim.take_ticket(2000);
        // 1500 already reserved leaves 2596 — enough for the junior alone, but it
        // would strand the head, so it is refused.
        assert!(lim.try_admit(head.id, 1500).is_ok());
        assert!(lim.try_admit(junior.id, 2000).is_err());
        // The head itself is still free to take what it set aside.
        assert!(lim.try_admit(head.id, 2500).is_ok());
    }

    #[test]
    fn a_younger_priority_waiter_is_the_head_ahead_of_an_older_normal_one() {
        // ADR-0036. budget 4096. A normal 3000 MiB claim parked first, then a
        // priority 2000 MiB one. The priority claim is the head, so the older
        // normal claim is the one set aside around it.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst);
        lim.recompute_budget();
        let normal = lim.take_ticket(3000);
        let prio = lim.take_ticket_ranked(2000, Rank::Priority);
        // 1500 reserved leaves 2596: the normal claim fits alone, but would strand
        // the priority head's 2000, so it is refused and says why.
        assert!(lim.try_admit(prio.id, 1500).is_ok());
        let wait = lim.try_admit(normal.id, 1000).unwrap_err();
        assert_eq!(
            wait.view().detail,
            "needs 1000 MiB, 2596 MiB free of 4096 MiB, 2000 MiB set aside for a priority claim"
        );
        // The head itself takes what it set aside.
        assert!(lim.try_admit(prio.id, 2000).is_ok());
    }

    #[test]
    fn two_priority_waiters_stay_first_come_first_served() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst);
        lim.recompute_budget();
        let _normal = lim.take_ticket(500);
        let first = lim.take_ticket_ranked(3000, Rank::Priority);
        let second = lim.take_ticket_ranked(2000, Rank::Priority);
        // The older priority claim is the head: the younger one is set aside
        // around it, and is told it is an older (same-tier) claim.
        assert!(lim.try_admit(first.id, 1500).is_ok());
        let wait = lim.try_admit(second.id, 2000).unwrap_err();
        assert_eq!(
            wait.view().detail,
            "needs 2000 MiB, 2596 MiB free of 4096 MiB, 3000 MiB set aside for an older claim"
        );
        assert!(lim.try_admit(first.id, 2500).is_ok());
    }

    #[test]
    fn a_demoted_claim_ranks_below_a_younger_normal_one() {
        // ADR-0063 §5. budget 4096. A claim demoted from ticket 0 is older than the
        // normal claim behind it, but the normal one is the head.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst);
        lim.recompute_budget();
        let first = lim.take_ticket(3000);
        let ticket = first.id;
        drop(first);
        let normal = lim.take_ticket(2000);
        let wasted = lim.take_ticket_ranked(3000, Rank::Waste { ticket });
        assert_eq!(wasted.id, ticket, "a demote keeps its ticket");
        // 1500 reserved leaves 2596: the demoted claim fits alone, but would
        // strand the normal head's 2000.
        assert!(lim.try_admit(normal.id, 1500).is_ok());
        let wait = lim.try_admit(wasted.id, 1000).unwrap_err();
        assert_eq!(
            wait.view().detail,
            "needs 1000 MiB, 2596 MiB free of 4096 MiB, 2000 MiB set aside for an older claim"
        );
        assert!(lim.try_admit(normal.id, 2000).is_ok());
    }

    #[test]
    fn demoted_claims_keep_their_ticket_order() {
        // Two claims demoted in the opposite order to the one they queued in: the
        // older ticket is still the head of the waste tier.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst);
        lim.recompute_budget();
        let (old, young) = (lim.take_ticket(3000), lim.take_ticket(2000));
        let (old_id, young_id) = (old.id, young.id);
        drop((old, young));
        let young = lim.take_ticket_ranked(2000, Rank::Waste { ticket: young_id });
        let old = lim.take_ticket_ranked(3000, Rank::Waste { ticket: old_id });
        assert!(lim.try_admit(old.id, 1500).is_ok());
        let wait = lim.try_admit(young.id, 2000).unwrap_err();
        assert_eq!(
            wait.view().detail,
            "needs 2000 MiB, 2596 MiB free of 4096 MiB, 3000 MiB set aside for an older claim"
        );
        // With no other claim parked, the waste tier's head is admitted.
        assert!(lim.try_admit(old.id, 2500).is_ok());
    }

    #[tokio::test]
    async fn a_demote_returns_the_reservation_and_requeues_on_its_ticket() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst);
        lim.recompute_budget();
        lim.set_docker_reachable_for_test(true);
        let res = Reservation::from(1000);
        let guard = lim.admit_ranked(res, Rank::Normal, |_| {}).await;
        let ticket = guard.ticket().unwrap();
        assert_eq!(lim.inner.lock().unwrap().reserved_mib, 1000);
        drop(guard);
        assert_eq!(lim.inner.lock().unwrap().reserved_mib, 0);
        let again = lim.admit_ranked(res, Rank::Waste { ticket }, |_| {}).await;
        assert_eq!(again.ticket(), Some(ticket));
        drop(again);
        let inner = lim.inner.lock().unwrap();
        assert!(inner.waste_tickets.is_empty() && inner.waiters.is_empty());
    }

    #[test]
    fn priority_repos_match_case_insensitively_and_empty_matches_nothing() {
        let lim = Limiter::new(cfg(), &HashMap::new()); // cfg(): ["Acme/Tooling"]
        assert!(lim.is_priority_repo("acme/tooling"));
        assert!(lim.is_priority_repo("ACME/TOOLING"));
        assert!(!lim.is_priority_repo("acme/app"));
        let mut empty = cfg();
        empty.priority_repos.clear();
        let lim = Limiter::new(empty, &HashMap::new());
        assert!(!lim.is_priority_repo("acme/tooling"));
    }

    #[test]
    fn cancelled_priority_waiter_stops_outranking() {
        // The priority set must shrink with the queue, or a vanished priority
        // claim would keep setting room aside forever.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst);
        lim.recompute_budget();
        let normal = lim.take_ticket(2000);
        {
            let _prio = lim.take_ticket_ranked(3000, Rank::Priority);
            assert!(lim.try_admit(normal.id, 1500).is_err()); // 1500 + 3000 > 4096
        }
        {
            let inner = lim.inner.lock().unwrap();
            assert!(inner.priority_tickets.is_empty());
            assert_eq!(inner.waiters.len(), 1);
        }
        assert!(lim.try_admit(normal.id, 1500).is_ok());
    }

    #[test]
    fn junior_still_fills_room_beyond_the_head() {
        // Fairness must not idle the pool: a junior that fits *alongside* the head's
        // set-aside is admitted immediately.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst); // budget 4096
        lim.recompute_budget();
        let head = lim.take_ticket(3000);
        let junior = lim.take_ticket(1000);
        assert!(lim.try_admit(junior.id, 1000).is_ok()); // 1000 + 3000 set-aside == budget
        assert!(lim.try_admit(junior.id, 200).is_err()); // 1000 + 200 + 3000 > budget
        drop(head);
        assert!(lim.try_admit(junior.id, 3000).is_ok()); // head gone → its room is free
    }

    #[test]
    fn an_unsatisfiable_head_is_not_set_aside() {
        // A head that cannot fit the budget at all must not wedge the pool: without
        // this, one over-budget class would block every other job forever.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst); // budget 4096
        lim.recompute_budget();
        let _impossible = lim.take_ticket(99_999);
        let junior = lim.take_ticket(1000);
        assert!(lim.try_admit(junior.id, 1000).is_ok());
    }

    #[test]
    fn cancelled_waiter_leaves_the_queue() {
        // The admit future is dropped when a parked claim is reclaimed. If the
        // ticket outlived it, the vanished waiter's set-aside would be held forever.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst); // budget 4096
        lim.recompute_budget();
        let junior = {
            let _head = lim.take_ticket(3000);
            let junior = lim.take_ticket(2000);
            assert!(lim.try_admit(junior.id, 2000).is_err()); // blocked by the head
            junior
        };
        assert!(lim.inner.lock().unwrap().waiters.len() == 1);
        assert!(lim.try_admit(junior.id, 2000).is_ok()); // head cancelled → junior proceeds
    }

    #[tokio::test]
    async fn admit_dequeues_on_both_admission_and_cancel() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.mem_total_mib.store(6144, Ordering::SeqCst); // budget 4096
        lim.recompute_budget();
        let guard = lim.admit(1000.into(), |_| {}).await;
        assert!(
            lim.inner.lock().unwrap().waiters.is_empty(),
            "an admitted caller must not stay queued"
        );
        // A second request that cannot fit parks; dropping the future dequeues it.
        let parked = lim.admit(4000.into(), |_| {});
        tokio::select! {
            biased;
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            _ = parked => panic!("admitted over budget"),
        }
        assert!(
            lim.inner.lock().unwrap().waiters.is_empty(),
            "a cancelled caller must not stay queued"
        );
        drop(guard);
        assert_eq!(lim.inner.lock().unwrap().reserved_mib, 0);
    }

    // --- ADR-0019: CPU-aware admission --------------------------------------
    //
    // Memory alone admitted more heavy jobs than the VM had cores; every container
    // saw every core and sized its worker pools to them, the load average climbed
    // far past the core count, and jobs failed on their own timeouts. CPU is
    // reserved, enforced and learned like memory, and a PSI gate backs the ledger
    // up.

    use crate::config::{CpuConfig, CpuMode};

    /// `cfg()` with CPU admission in `mode` and the default CPU knobs: overcommit
    /// 1.25, one core reserved, a four-core profiling share, pause at 40% pressure
    /// and resume at 25%.
    pub(crate) fn cfg_cpu(mode: CpuMode) -> AutoLimitConfig {
        AutoLimitConfig {
            cpu: CpuConfig {
                mode,
                ..CpuConfig::default()
            },
            ..cfg()
        }
    }

    /// A limiter with room to spare on memory (so only CPU can refuse) and a VM
    /// of `ncpu` cores: a CPU budget of `ncpu × 1250 − 1000` millicores.
    fn cpu_limiter(mode: CpuMode, ncpu: u64) -> Arc<Limiter> {
        let lim = Limiter::new(cfg_cpu(mode), &HashMap::new());
        lim.set_vm_total_for_test(40_960);
        lim.set_ncpu_for_test(ncpu);
        lim
    }

    fn res(mib: u64, mcpu: u64) -> Reservation {
        Reservation {
            mib,
            mcpu,
            disk_mib: DISK_CHARGE_MIB,
            shadow_mib: mib,
            shadow_p90_mib: mib,
        }
    }

    pub(crate) fn usage(peak_mcpu: u64, throttled_ratio: f64) -> Option<CpuUsage> {
        Some(CpuUsage {
            peak_mcpu,
            avg_mcpu: peak_mcpu / 2,
            throttled_ratio,
        })
    }

    /// An unthrottled run with a small memory footprint and these CPU peaks.
    pub(crate) fn cpu_report(runner_peak_mcpu: u64, dind_peak_mcpu: u64) -> RunReport {
        RunReport {
            job_ok: true,
            runner_peak_mib: Some(500),
            dind_peak_mib: Some(100),
            runner_cpu: usage(runner_peak_mcpu, 0.0),
            dind_cpu: usage(dind_peak_mcpu, 0.0),
            ..Default::default()
        }
    }

    fn class_view(lim: &Limiter, key: &str) -> ClassCapView {
        lim.snapshot()
            .classes
            .into_iter()
            .find(|c| c.key == key)
            .expect("class is known")
    }

    #[test]
    fn cpu_gate1_refuses_a_job_over_the_cpu_budget_in_auto() {
        let lim = cpu_limiter(CpuMode::Auto, 4); // 4 × 1250 − 1000 = 4000
        assert!(lim.try_admit(NO_TICKET, res(100, 2500)).is_ok());
        assert!(
            lim.try_admit(NO_TICKET, res(100, 2000)).is_err(),
            "2500 + 2000 > 4000, with memory to spare"
        );
        assert!(
            lim.try_admit(NO_TICKET, res(100, 1500)).is_ok(),
            "exactly full fits"
        );
        let cpu = lim.snapshot().cpu;
        assert_eq!(cpu.mode, "auto");
        assert_eq!(cpu.ncpu, Some(4));
        assert_eq!(cpu.budget_mcpu, 4000);
        assert_eq!(cpu.reserved_mcpu, 4000);
    }

    #[test]
    fn cpu_off_and_unstated_never_gate_but_still_track_the_reservation() {
        // Tracking in every mode is what lets the dashboard show CPU demand before
        // an operator turns the gates on — and an absent key must change nothing.
        for mode in [CpuMode::Off, CpuMode::Unstated] {
            let lim = cpu_limiter(mode, 4);
            lim.set_cpu_pressure_for_test(Some(95.0));
            for _ in 0..3 {
                assert!(
                    lim.try_admit(NO_TICKET, res(100, 3000)).is_ok(),
                    "{mode:?}: neither the CPU ledger nor pressure may refuse"
                );
            }
            let cpu = lim.snapshot().cpu;
            assert_eq!(cpu.mode, mode.as_str());
            assert_eq!(cpu.reserved_mcpu, 9000, "{mode:?}: 3 × 3000 tracked");
            assert!(cpu.frozen, "{mode:?}: the hysteresis is still shown");
        }
    }

    #[tokio::test]
    async fn a_cpu_need_above_the_whole_budget_runs_alone_rather_than_never() {
        let lim = cpu_limiter(CpuMode::Auto, 2); // 2 × 1250 − 1000 = 1500
        let small = lim.admit(res(100, 1000), |_| {}).await;
        // Clamped to the budget, the big job still cannot join a non-empty ledger…
        assert!(lim.try_admit(NO_TICKET, res(100, 5000)).is_err());
        drop(small);
        // …but it is admitted the moment the ledger is empty, and then holds the
        // whole budget by itself.
        let big = lim.admit(res(100, 5000), |_| {}).await;
        assert!(lim.try_admit(NO_TICKET, res(100, 100)).is_err());
        drop(big);
        assert!(lim.try_admit(NO_TICKET, res(100, 100)).is_ok());
    }

    #[test]
    fn a_vm_whose_reserve_eats_the_cpu_budget_admits_one_job_at_a_time() {
        // A known VM with nothing left after the reserve is not an unknown one:
        // it runs CPU work serially instead of not gating at all.
        let lim = Limiter::new(
            AutoLimitConfig {
                cpu: CpuConfig {
                    mode: CpuMode::Auto,
                    reserve_cpus: 8.0,
                    ..CpuConfig::default()
                },
                ..cfg()
            },
            &HashMap::new(),
        );
        lim.set_vm_total_for_test(40_960);
        lim.set_ncpu_for_test(2);
        assert_eq!(lim.snapshot().cpu.budget_mcpu, 0);
        assert!(lim.try_admit(NO_TICKET, res(100, 1000)).is_ok());
        assert!(lim.try_admit(NO_TICKET, res(100, 1000)).is_err());
    }

    #[test]
    fn an_unprobed_vm_skips_the_cpu_ledger() {
        // Memory still bounds admission; refusing on a budget nobody has measured
        // would stall CI on a probe failure.
        let lim = cpu_limiter(CpuMode::Auto, 0);
        assert_eq!(lim.snapshot().cpu.ncpu, None);
        for _ in 0..4 {
            assert!(lim.try_admit(NO_TICKET, res(100, 8000)).is_ok());
        }
    }

    #[test]
    fn the_head_set_aside_protects_a_cpu_heavy_head_from_cpu_small_juniors() {
        // The memory starvation this set-aside was built for, in CPU: a stream of
        // small jobs keeping the CPU ledger just full enough that a large share
        // never fits.
        let lim = cpu_limiter(CpuMode::Auto, 4); // budget 4000
        let running = lim.adopt(res(100, 2000));
        let head = lim.take_ticket(res(100, 2500));
        let junior = lim.take_ticket(res(100, 1500));
        assert!(
            lim.try_admit(junior.id, res(100, 1500)).is_err(),
            "2000 + 1500 fits alone, but would strand the head's 2500"
        );
        assert!(
            lim.try_admit(head.id, res(100, 2500)).is_err(),
            "2000 + 2500 > 4000"
        );
        drop(running);
        assert!(lim.try_admit(head.id, res(100, 2500)).is_ok());
        drop(head);
        assert!(
            lim.try_admit(junior.id, res(100, 1500)).is_ok(),
            "room beyond the head is still filled"
        );
    }

    #[test]
    fn a_head_that_can_never_fit_in_memory_sets_no_cpu_aside() {
        // It is never admitted, so CPU held for it would idle for good — and a
        // clamped set-aside the size of the whole budget would wedge the pool.
        let lim = cpu_limiter(CpuMode::Auto, 4);
        let _impossible = lim.take_ticket(res(99_999, 4000));
        let junior = lim.take_ticket(res(100, 1000));
        assert!(lim.try_admit(junior.id, res(100, 1000)).is_ok());
    }

    #[test]
    fn cpu_pressure_pauses_admission_with_hysteresis_and_fails_open_when_unknown() {
        let lim = cpu_limiter(CpuMode::Auto, 12);
        let small = res(100, 100);
        assert!(
            lim.try_admit(NO_TICKET, small).is_ok(),
            "no reading yet: fail open"
        );

        lim.set_cpu_pressure_for_test(Some(45.0));
        assert!(lim.try_admit(NO_TICKET, small).is_err(), "≥ 40% pauses");
        let cpu = lim.snapshot().cpu;
        assert_eq!(cpu.pressure, Some(45.0));
        assert!(cpu.frozen);

        lim.set_cpu_pressure_for_test(Some(30.0));
        assert!(
            lim.try_admit(NO_TICKET, small).is_err(),
            "30% is inside the band"
        );

        lim.set_cpu_pressure_for_test(Some(25.0));
        assert!(lim.try_admit(NO_TICKET, small).is_ok(), "≤ 25% resumes");

        lim.set_cpu_pressure_for_test(Some(39.0));
        assert!(
            lim.try_admit(NO_TICKET, small).is_ok(),
            "rising inside the band stays open"
        );

        lim.set_cpu_pressure_for_test(Some(40.0));
        assert!(
            lim.try_admit(NO_TICKET, small).is_err(),
            "exactly the pause threshold"
        );

        lim.set_cpu_pressure_for_test(None);
        assert!(
            lim.try_admit(NO_TICKET, small).is_ok(),
            "a lost reading fails open"
        );
        assert!(!lim.snapshot().cpu.frozen, "and does not read as a pause");
    }

    /// #105: a PSI figure that is no percentage — past 100, `inf`, `NaN` — holds
    /// admission, as a figure past 100 always did. Read as a lost signal it would
    /// fail open.
    #[test]
    fn a_psi_figure_that_is_no_percentage_holds_admission() {
        for avg60 in ["150.00", "inf", "NaN"] {
            let lim = cpu_limiter(CpuMode::Auto, 12);
            let line = format!("some avg10=0.00 avg60={avg60} avg300=0.00 total=1\n");
            lim.set_cpu_pressure_for_test(crate::cpu::parse_psi_some_avg60(&line));
            assert!(
                lim.try_admit(NO_TICKET, res(100, 100)).is_err(),
                "{avg60} must hold admission"
            );
            assert!(lim.snapshot().cpu.frozen, "{avg60}");
        }
    }

    #[test]
    fn a_spike_between_admissions_still_freezes_the_gate() {
        // The hysteresis steps on every reading, not only when someone is waiting:
        // a job arriving at 30% after an unwatched spike to 60% must still wait.
        let lim = cpu_limiter(CpuMode::Auto, 12);
        lim.set_cpu_pressure_for_test(Some(60.0));
        lim.set_cpu_pressure_for_test(Some(30.0));
        assert!(lim.try_admit(NO_TICKET, res(100, 100)).is_err());
    }

    #[test]
    fn a_share_wanting_more_than_the_ceiling_is_held_there_and_warned() {
        let lim = cpu_limiter(CpuMode::Auto, 12);
        let k = "repo::1::e2e";
        lim.record_run(k, "repo · ci · e2e", &cpu_report(6000, 100)); // wants 9000
        let c = class_view(&lim, k);
        assert_eq!(c.runner_mcpu, 4000, "held at profiling_cpus");
        assert_eq!(c.dind_mcpu, 150);
        assert_eq!(c.cpu_status, CapStatus::Warned);
        let snap = lim.snapshot();
        let warnings = snap.warnings;
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("runner wants 9 cores, held at 4 — pin to allow")),
            "{warnings:?}"
        );
        // The keyed twin: same texts, same order, a stable key per class and learner.
        assert_eq!(snap.warning_items.len(), warnings.len());
        assert_eq!(snap.warning_items[0].key, format!("cpu:{k}"));
        assert_eq!(snap.warning_items[0].text, warnings[0]);

        // With CPU admission off nothing is held, so nothing is said — but the
        // class still shows what `auto` would hold.
        let lim = cpu_limiter(CpuMode::Off, 12);
        lim.record_run(k, "repo · ci · e2e", &cpu_report(6000, 100));
        assert_eq!(class_view(&lim, k).cpu_status, CapStatus::Warned);
        assert!(lim.snapshot().warnings.is_empty());
    }

    #[test]
    fn a_class_held_run_after_run_is_one_warning_until_a_pin_clears_it() {
        // The panel keeps the newest warnings; one busy matrix class used to fill
        // all of them with copies of itself and push every other class out.
        let lim = cpu_limiter(CpuMode::Auto, 12);
        let (a, b) = ("repo::1::visual (1)", "repo::1::e2e");
        for peak in [6000, 6100, 6200] {
            lim.record_run(a, "repo · ci · visual (1)", &cpu_report(peak, 100));
        }
        lim.record_run(b, "repo · ci · e2e", &cpu_report(6000, 100));
        let warnings = lim.snapshot().warnings;
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].starts_with("repo · ci · e2e:"), "newest first");
        assert!(
            warnings[1].contains("runner wants 9.3 cores"),
            "the repeat replaced the earlier entry: {warnings:?}"
        );

        lim.pin(a, pinned(8.0, 0.0));
        let warnings = lim.snapshot().warnings;
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].starts_with("repo · ci · e2e:"));
    }

    /// A run heavy on memory and, when `cpu_peak` is set, on CPU.
    fn heavy_report(cpu_peak: Option<u64>) -> RunReport {
        RunReport {
            runner_cpu: cpu_peak.and_then(|p| usage(p, 0.0)),
            ..report(2000, 200)
        }
    }

    #[test]
    fn a_memory_warning_is_one_per_class_and_clears_when_the_hold_lifts() {
        let lim = cpu_limiter(CpuMode::Auto, 12);
        lim.mem_total_mib.store(6144, Ordering::SeqCst); // budget 4096, threshold 2048
        lim.recompute_budget();
        let k = "repo::1::heavy";
        for _ in 0..3 {
            lim.record_run(k, "heavy", &heavy_report(None));
        }
        let warnings = lim.snapshot().warnings;
        assert_eq!(warnings.len(), 1, "repeats replace the entry: {warnings:?}");
        // The heavy samples age out of the window: the hold lifts, the warning goes.
        for _ in 0..3 {
            lim.record_run(k, "heavy", &report(100, 50));
        }
        let warnings = lim.snapshot().warnings;
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_memory_pin_clears_the_memory_warning_but_not_the_cpu_one() {
        let lim = cpu_limiter(CpuMode::Auto, 12);
        lim.mem_total_mib.store(6144, Ordering::SeqCst);
        lim.recompute_budget();
        let k = "repo::1::heavy";
        lim.record_run(k, "heavy", &heavy_report(Some(6000)));
        assert_eq!(lim.snapshot().warnings.len(), 2, "memory and CPU");
        // `cpus` 0.0 pins memory only, so the CPU hold still stands.
        lim.pin(k, pinned(0.0, 0.0));
        let warnings = lim.snapshot().warnings;
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("runner wants"), "{warnings:?}");
    }

    /// Operator limits as the pin endpoint builds them: memory plus these cores.
    pub(crate) fn pinned(runner_cpus: f64, dind_cpus: f64) -> Limits {
        Limits {
            runner: ResourceLimits {
                cpus: runner_cpus,
                memory_mib: 1024,
            },
            dind: ResourceLimits {
                cpus: dind_cpus,
                memory_mib: 512,
            },
        }
    }

    #[test]
    fn a_replayed_hold_warns_nobody() {
        // Held at the ceiling (see the learner's own test); replay restores state, so
        // it raises nothing.
        let lim = cpu_limiter(CpuMode::Auto, 12);
        let k = "repo::1::e2e";
        let throttled = RunReport {
            runner_cpu: usage(3000, 0.3),
            applied_runner_mcpu: 3000,
            ..Default::default()
        };
        lim.replay(k, "e2e", &FinishedRun::from(&throttled));
        assert_eq!(class_view(&lim, k).cpu_status, CapStatus::Warned);
        assert!(lim.snapshot().warnings.is_empty());
    }

    #[tokio::test]
    async fn adoption_and_admission_carry_cpu_and_their_guards_release_it() {
        let lim = cpu_limiter(CpuMode::Auto, 4); // budget 4000
        let adopted = lim.adopt(res(1000, 3000));
        let view = lim.snapshot();
        assert_eq!(view.cpu.reserved_mcpu, 3000);
        assert_eq!(view.docker_inflight, 1);
        assert!(
            lim.try_admit(NO_TICKET, res(100, 1500)).is_err(),
            "new work queues behind the adopted CPU"
        );
        drop(adopted);
        assert_eq!(lim.snapshot().cpu.reserved_mcpu, 0);

        let admitted = lim.admit(res(100, 1500), |_| {}).await;
        assert_eq!(lim.snapshot().cpu.reserved_mcpu, 1500);
        drop(admitted);
        assert_eq!(lim.snapshot().cpu.reserved_mcpu, 0);
    }

    #[test]
    fn the_dashboard_contract_field_names() {
        // The dashboard and the menu-bar app read these by name.
        let lim = cpu_limiter(CpuMode::Auto, 12);
        lim.set_cpu_pressure_for_test(Some(12.5));
        lim.record_run("repo::1::build", "build", &cpu_report(2000, 400));
        let json = serde_json::to_value(lim.snapshot()).unwrap();
        let cpu = &json["cpu"];
        assert_eq!(cpu["mode"], "auto");
        assert_eq!(cpu["ncpu"], 12);
        assert_eq!(cpu["budget_mcpu"], 14000);
        assert_eq!(cpu["reserved_mcpu"], 0);
        assert_eq!(cpu["pressure"], 12.5);
        assert_eq!(cpu["frozen"], false);
        assert_eq!(cpu["overcommit"], 1.25);
        assert_eq!(cpu["reserve_cpus"], 1.0);
        assert_eq!(cpu["profiling_cpus"], 4.0);
        let class = &json["classes"][0];
        assert_eq!(class["runner_mcpu"], 3000);
        assert_eq!(class["dind_mcpu"], 600);
        assert_eq!(class["cpu_status"], "learned");
        assert_eq!(class["cpu_pinned"], false);
        // The machine (ADR-0021): present before it is read, with its share.
        assert_eq!(json["machine"]["share"], "unstated");
        assert_eq!(json["machine"]["mem_mib"], serde_json::Value::Null);
        assert_eq!(json["machine"]["hold"], serde_json::Value::Null);
    }

    // --- the hold, and every refusal named (issue #66) ------------------------
    //
    // A zero ceiling held one host's Docker admission for hours while the
    // dashboard read healthy and every claim sat parked with no reason given. The
    // hold is the named, dated replacement, and a refusal now says which gate.

    #[test]
    fn a_hold_is_checked_before_every_other_gate_and_the_rest_keep_their_order() {
        // Every gate closed at once, then opened one at a time: each refusal must
        // name the first gate still closed, in the order `try_admit` checks them.
        let mut c = cfg();
        c.hard_ceiling = HardCeiling::Fixed(1);
        let lim = Limiter::new(c, &HashMap::new());
        let running = lim.adopt(100.into()); // the ceiling's one slot; budget unprobed
        lim.hold_for_adoption();
        lim.probe_misses.store(UNHEALTHY_AFTER, Ordering::SeqCst);
        lim.hold("VM resize pending".to_string(), 1_000);
        lim.pause(Pause::Operator);
        lim.set_machine_share(example_share());
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Warn))), now_ms());
        lim.set_disk_admission(DiskAdmission::Floor(10));
        lim.set_disk_free_for_test(Some(1024), now_ms());

        assert_eq!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Held {
                reason: "VM resize pending".to_string()
            })
        );
        assert!(lim.release_hold());
        // Pause next (ADR-0023): after the operator's word, before the machine's.
        assert_eq!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Paused {
                by: Pause::Operator
            })
        );
        assert!(lim.resume(Pause::Operator));
        // The machine next (ADR-0021 §2c): it holds macOS VM jobs too, so it sits
        // with pause, ahead of everything about the daemon.
        assert_eq!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Machine(MachineHold::Pressure(PressureLevel::Warn)))
        );
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Normal))), now_ms());
        assert_eq!(lim.try_admit(NO_TICKET, 100), Err(Wait::DockerUnreachable));
        lim.probe_misses.store(0, Ordering::SeqCst);
        // The disk right behind liveness (ADR-0024): both are about the VM.
        assert_eq!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Disk {
                free_mib: 1024,
                volume: crate::host::DiskVolume::Docker,
                ramping: 0,
                held_mib: 0,
                charge_mib: DISK_CHARGE_MIB,
                floor_gib: 10,
            })
        );
        lim.set_disk_free_for_test(Some(40 * 1024), now_ms());
        assert_eq!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Ceiling {
                inflight: 1,
                max: 1
            })
        );
        drop(running);
        assert_eq!(lim.try_admit(NO_TICKET, 100), Err(Wait::Adoption));
        lim.adoption_settled();
        let unmeasured = lim.try_admit(NO_TICKET, 100).unwrap_err();
        assert_eq!(
            unmeasured,
            Wait::Memory {
                need_mib: 100,
                reserved_mib: 0,
                budget_mib: 0,
                setaside_mib: 0,
                setaside_priority: false,
            }
        );
        assert_eq!(unmeasured.view().detail, "memory budget not measured yet");
        lim.set_vm_total_for_test(6144);
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
    }

    #[test]
    fn a_memory_refusal_says_what_blocks_it() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(6144); // budget 4096
        let _running = lim.adopt(1000.into());
        let full = lim.try_admit(NO_TICKET, 3500).unwrap_err();
        assert_eq!(
            full,
            Wait::Memory {
                need_mib: 3500,
                reserved_mib: 1000,
                budget_mib: 4096,
                setaside_mib: 0,
                setaside_priority: false,
            }
        );
        assert_eq!(full.view().gate, "memory");
        assert_eq!(
            full.view().detail,
            "needs 3500 MiB, 3096 MiB free of 4096 MiB"
        );

        // Fits on its own, but not beside what the head of the queue has set aside.
        let _head = lim.take_ticket(3000);
        let junior = lim.take_ticket(1000);
        assert_eq!(
            lim.try_admit(junior.id, 1000).unwrap_err().view().detail,
            "needs 1000 MiB, 3096 MiB free of 4096 MiB, 3000 MiB set aside for an older claim"
        );

        // A reservation the whole budget cannot hold is said to be one.
        assert_eq!(
            lim.try_admit(NO_TICKET, 5000).unwrap_err().view().detail,
            "needs 5000 MiB, more than the whole 4096 MiB budget"
        );
    }

    #[test]
    fn the_live_pressure_gates_say_what_they_read() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(20_480);
        // Below headroom: frozen until it clears headroom + band.
        lim.available_mib.store(900, Ordering::SeqCst);
        let frozen = lim.try_admit(NO_TICKET, 100).unwrap_err();
        assert_eq!(
            frozen,
            Wait::VmMemory {
                need_mib: 100,
                available_mib: 900,
                headroom_mib: 1024,
                resume_mib: 1536,
                frozen: true,
            }
        );
        assert_eq!(frozen.view().gate, "vm-memory");
        assert_eq!(
            frozen.view().detail,
            "VM memory frozen under pressure: 900 MiB available, resumes at 1536 MiB"
        );
        // Thawed, but not enough for this job plus headroom.
        lim.available_mib.store(2000, Ordering::SeqCst);
        assert_eq!(
            lim.try_admit(NO_TICKET, 1500).unwrap_err().view().detail,
            "VM memory: 2000 MiB available, needs 1500 + 1024 MiB headroom"
        );

        // CPU: the ledger, then the pressure gate.
        let lim = cpu_limiter(CpuMode::Auto, 4); // budget 4000
        assert!(lim.try_admit(NO_TICKET, res(100, 2500)).is_ok());
        let ledger = lim.try_admit(NO_TICKET, res(100, 2000)).unwrap_err();
        assert_eq!(ledger.view().gate, "cpu");
        assert_eq!(ledger.view().detail, "needs 2 cores, 1.5 free of 4");
        lim.set_cpu_pressure_for_test(Some(45.0));
        let pressure = lim.try_admit(NO_TICKET, res(100, 100)).unwrap_err();
        assert_eq!(
            pressure,
            Wait::CpuPressure {
                pressure: 45.0,
                resume: 25.0
            }
        );
        assert_eq!(pressure.view().gate, "cpu-pressure");
        assert_eq!(
            pressure.view().detail,
            "VM CPU pressure 45%, resumes at 25%"
        );
    }

    #[test]
    fn every_gate_has_its_contract_key() {
        // The dashboard and the menu-bar app read `gate` by name.
        let keys: Vec<String> = [
            Wait::Held {
                reason: "resize".to_string(),
            },
            Wait::Paused {
                by: Pause::Operator,
            },
            Wait::Machine(MachineHold::Pressure(PressureLevel::Warn)),
            Wait::Machine(MachineHold::Swap { rise_mib: 1024 }),
            Wait::DockerUnreachable,
            Wait::MemoryProbe {
                why: "no image".to_string(),
            },
            Wait::Disk {
                free_mib: 0,
                volume: crate::host::DiskVolume::Docker,
                ramping: 0,
                held_mib: 0,
                charge_mib: DISK_CHARGE_MIB,
                floor_gib: 10,
            },
            Wait::Adoption,
            Wait::Ceiling {
                inflight: 4,
                max: 4,
            },
            Wait::Memory {
                need_mib: 1,
                reserved_mib: 0,
                budget_mib: 0,
                setaside_mib: 0,
                setaside_priority: false,
            },
            Wait::Cpu {
                need_mcpu: 1,
                reserved_mcpu: 0,
                budget_mcpu: 0,
                setaside_mcpu: 0,
                setaside_priority: false,
            },
            Wait::VmMemory {
                need_mib: 1,
                available_mib: 0,
                headroom_mib: 0,
                resume_mib: 0,
                frozen: true,
            },
            Wait::CpuPressure {
                pressure: 50.0,
                resume: 25.0,
            },
        ]
        .iter()
        .map(|w| w.view().gate)
        .collect();
        assert_eq!(
            keys,
            [
                "held",
                "paused",
                "machine-pressure",
                "swap",
                "docker",
                "memory-probe",
                "disk",
                "adoption",
                "ceiling",
                "memory",
                "cpu",
                "vm-memory",
                "cpu-pressure"
            ]
        );
        let held = Wait::Held {
            reason: "VM resize".to_string(),
        };
        assert_eq!(held.view().detail, "Docker admission held: VM resize");
        // Who paused is told apart: the janitor's lifts itself, the operator's
        // waits for someone to resume.
        assert_eq!(
            Wait::Paused {
                by: Pause::Operator
            }
            .view()
            .detail,
            "faber is paused — nothing new starts until it resumes"
        );
        assert_eq!(
            Wait::Paused { by: Pause::Reclaim }.view(),
            WaitView::new("paused", "paused while the janitor reclaims disk")
        );
        let ceiling = Wait::Ceiling {
            inflight: 4,
            max: 4,
        };
        assert_eq!(
            ceiling.view().detail,
            "hard ceiling: 4 of 4 Docker jobs running"
        );
        assert_eq!(
            serde_json::to_value(held.view()).unwrap(),
            serde_json::json!({"gate": "held", "detail": "Docker admission held: VM resize"})
        );
    }

    // --- the machine's share (ADR-0021) ----------------------------------------

    /// An example machine: 32 GiB and 10 cores.
    fn machine(pressure: Option<PressureLevel>) -> MachineReading {
        MachineReading {
            mem_mib: 32 * 1024,
            cpus: 10,
            pressure,
            swap_used_mib: Some(0),
            ..MachineReading::default()
        }
    }

    fn example_share() -> MachineShare {
        MachineShare {
            keep_memory_gib: Some(16),
            keep_cpus: Some(2),
        }
    }

    #[test]
    fn the_limiter_queues_a_machine_event_per_change_and_none_per_tick() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_machine_share(example_share());
        let t0 = 1_000_000;
        let read = |level, swap_mib| MachineReading {
            swap_used_mib: Some(swap_mib),
            swapouts_pages: Some(0),
            anon_pages: Some(1_000),
            compressed_pages: Some(1_000),
            page_bytes: Some(4_096),
            ..machine(Some(level))
        };
        let at = |i: u64, level, swap_mib| {
            lim.set_machine_for_test(Some(read(level, swap_mib)), t0 + i * 60_000);
            lim.take_machine_events()
                .into_iter()
                .map(|e| (e.action, e.reason))
                .collect::<Vec<_>>()
        };
        assert_eq!(at(0, PressureLevel::Normal, 0), [("pressure", "normal")]);
        assert!(at(1, PressureLevel::Normal, 0).is_empty());
        // Swap grows past its threshold: the hold starts.
        assert_eq!(at(2, PressureLevel::Normal, 2_048), [("swap", "started")]);
        assert!(at(3, PressureLevel::Normal, 2_048).is_empty());
        // Pressure is named first, so the swap hold ends as the level moves.
        assert_eq!(
            at(4, PressureLevel::Warn, 2_048),
            [("pressure", "warn"), ("swap", "ended")]
        );
        // A failed reading changes nothing.
        lim.set_machine_for_test(None, t0 + 5 * 60_000);
        assert!(lim.take_machine_events().is_empty());
    }

    #[test]
    fn the_budgets_are_planned_within_the_machines_share() {
        let lim = cpu_limiter(CpuMode::Auto, 10);
        lim.set_vm_total_for_test(24 * 1024);
        // Unstated: the whole VM, as before.
        assert_eq!(lim.snapshot().budget_mib, 24 * 1024 - 2048);
        assert_eq!(lim.snapshot().cpu.budget_mcpu, 11500);
        lim.set_machine_for_test(Some(machine(None)), now_ms());
        assert_eq!(lim.snapshot().budget_mib, 24 * 1024 - 2048);
        // Declared: min(VM, machine − keep), less the same reserves.
        lim.set_machine_share(example_share());
        assert_eq!(lim.snapshot().budget_mib, 16 * 1024 - 2048);
        // 8 cores × 1.25 − 1.
        assert_eq!(lim.snapshot().cpu.budget_mcpu, 9000);
        // The runner's quota stays bounded by the VM, not the plan.
        assert_eq!(lim.snapshot().machine.vm_cpus, Some(10));
        assert_eq!(lim.snapshot().machine.encroaches.len(), 2);
        // A VM already inside the share plans as it always did.
        lim.set_vm_total_for_test(12 * 1024);
        assert_eq!(lim.snapshot().budget_mib, 12 * 1024 - 2048);
    }

    #[test]
    fn the_share_counts_macos_vms_only_where_a_profile_can_start_one() {
        // An 8 GiB Linux VM on a 32 GiB machine that keeps 16: it fits on its own,
        // and only two 8 GiB macOS VMs beside it would not.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(8 * 1024);
        lim.set_machine_for_test(Some(machine(None)), now_ms());
        lim.set_machine_share(MachineShare {
            keep_memory_gib: Some(16),
            keep_cpus: None,
        });
        lim.set_linux_vm_mib(8 * 1024);
        assert!(lim.snapshot().machine.encroaches.is_empty());
        assert!(!lim
            .machine_warnings()
            .iter()
            .any(|w| w.contains("for macOS VMs")));

        lim.set_runs_macos_vms(true);
        let encroaches = lim.snapshot().machine.encroaches;
        assert_eq!(encroaches.len(), 1);
        assert!(encroaches[0].contains("up to 16 for macOS VMs"));

        // ADR-0051: the layout's macOS VMs, not Apple's limit. One 8 GiB VM beside
        // the 8 GiB Linux VM fits the 16 GiB share; none holds nothing back.
        lim.set_vm_layout(crate::config::VmLayout {
            macos_vms: 1,
            ..Default::default()
        });
        assert!(lim.snapshot().machine.encroaches.is_empty());
        lim.set_vm_layout(crate::config::VmLayout {
            macos_vms: 0,
            ..Default::default()
        });
        assert!(!lim
            .machine_warnings()
            .iter()
            .any(|w| w.contains("for macOS VMs")));
    }

    /// #21: the allowance charges the largest `macos-vm` profile, not only the
    /// layout's figure.
    #[test]
    fn the_macos_allowance_charges_the_largest_profile() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_linux_vm_mib(8 * 1024);
        lim.set_runs_macos_vms(true);
        assert_eq!(lim.macos_allowance_mib(), 16 * 1024);
        lim.set_largest_macos_profile_mib(4 * 1024);
        assert_eq!(lim.macos_allowance_mib(), 16 * 1024);
        lim.set_largest_macos_profile_mib(32 * 1024);
        assert_eq!(lim.macos_allowance_mib(), 64 * 1024);
    }

    #[test]
    fn gate1_holds_back_the_co_tenant_peak_once_the_share_is_declared() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(24 * 1024);
        lim.set_machine_for_test(Some(machine(None)), now_ms());
        // Say the co-tenants held 8 GiB.
        lim.observe_cotenant_for_test(8 * 1024, now_ms());
        // Unstated: measured and shown, but `reserve_mib` alone binds, as before.
        let snap = lim.snapshot();
        assert_eq!(snap.budget_mib, 24 * 1024 - 2048);
        assert_eq!(snap.cotenant.mode, "floor");
        assert_eq!(snap.cotenant.peak_mib, Some(8 * 1024));
        assert!(!snap.cotenant.peak_binds);
        // Declared: 16 GiB planned, less the 8 GiB peak.
        lim.set_machine_share(example_share());
        let snap = lim.snapshot();
        assert_eq!(snap.budget_mib, 8 * 1024);
        assert_eq!(snap.cotenant.reserve_mib, 8 * 1024);
        assert!(snap.cotenant.peak_binds);
        assert_eq!(
            snap.reserve_mib, 2048,
            "the configured floor is still shown"
        );
        // A floor above the peak still binds.
        lim.set_tuning(Some(12 * 1024), None, None, None, None);
        assert_eq!(lim.snapshot().budget_mib, 4 * 1024);
    }

    #[test]
    fn a_reserve_that_takes_the_whole_plan_is_too_small_not_unmeasured() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(24 * 1024);
        lim.set_machine_for_test(Some(machine(None)), now_ms());
        lim.set_machine_share(example_share());
        lim.observe_cotenant_for_test(24 * 1024, now_ms());
        assert_eq!(lim.snapshot().budget_mib, 1);
        let wait = lim.try_admit(NO_TICKET, 1024).unwrap_err();
        assert_eq!(
            wait.view().detail,
            "needs 1024 MiB, more than the whole 1 MiB budget"
        );
    }

    #[test]
    fn the_budget_view_carries_the_per_gate_counters() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        assert!(lim.snapshot().gates.is_empty());
        let mut cell = crate::parking::Parking::new(lim.gate_tally());
        cell.publish(WaitView::new("memory", "needs 6000 MiB"), 1_000);
        let gates = lim.snapshot().gates;
        assert_eq!(gates["memory"].parked_now, 1);
        cell.settle(61_000);
        let v = serde_json::to_value(lim.snapshot()).unwrap();
        assert_eq!(v["gates"]["memory"]["parked_now"], 0);
        assert_eq!(v["gates"]["memory"]["parked_ms"], 60_000);
        assert_eq!(v["gates"]["memory"]["binding"], 1);
        assert_eq!(v["cotenant"]["mode"], "floor");
    }

    #[tokio::test]
    async fn machine_pressure_parks_admit_and_normal_admits_at_once() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(12 * 1024);
        lim.set_machine_share(example_share());
        // One job already running: the pressure gate's floor (#160) is spent.
        let _running = lim.adopt(100.into());
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Warn))), now_ms());
        let mut held = lim.machine_signal();
        assert_eq!(
            *held.borrow_and_update(),
            Some(MachineHold::Pressure(PressureLevel::Warn))
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let task = {
            let (lim, seen) = (lim.clone(), seen.clone());
            tokio::spawn(async move {
                lim.admit(Reservation::from(1024), |w| {
                    seen.lock().unwrap().push(w.clone())
                })
                .await
            })
        };
        until_last_wait(
            &seen,
            Wait::Machine(MachineHold::Pressure(PressureLevel::Warn)),
        )
        .await;
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Normal))), now_ms());
        let _guard = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("admitted at once, not at the next retry")
            .unwrap();
        // A watcher of the hold hears the same: it lifted.
        held.changed().await.unwrap();
        assert_eq!(*held.borrow(), None);
    }

    #[test]
    fn pressure_keeps_one_docker_job_moving_and_parks_the_second() {
        // #160: the VM never returns memory, so a gate that held at zero jobs
        // would wait for pressure that nothing CI does can lower.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(12 * 1024);
        lim.set_machine_share(example_share());
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Critical))), now_ms());
        assert!(lim.current_machine_hold().is_some());
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        assert_eq!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Machine(MachineHold::Pressure(
                PressureLevel::Critical
            )))
        );
        // Growing swap keeps the same floor (ADR-0021, amendment of 2026-11-27):
        // on a machine with other tenants, stopping CI does not stop the growth.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(1 << 20);
        lim.set_machine_share(example_share());
        let t0 = now_ms();
        let swap = |mib| MachineReading {
            swap_used_mib: Some(mib),
            ..machine(Some(PressureLevel::Normal))
        };
        lim.set_machine_for_test(Some(swap(3_000)), t0);
        lim.set_machine_for_test(Some(swap(5_000)), t0 + 1);
        assert!(matches!(
            lim.current_machine_hold(),
            Some(MachineHold::Swap { .. })
        ));
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        assert!(matches!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Machine(MachineHold::Swap { .. }))
        ));
    }

    // --- light extras beside the floor (ADR-0021, amendment of 2026-11-28) ------

    /// A limiter under a machine hold, `swap` growing or memory pressure
    /// critical, with `[host] machine_hold_light_extras` on.
    fn held_with_extras(c: AutoLimitConfig, swap: bool) -> Arc<Limiter> {
        let lim = Limiter::new(c, &HashMap::new());
        lim.set_vm_total_for_test(1 << 20);
        lim.set_machine_share(example_share());
        lim.set_light_extras(true);
        let t0 = now_ms();
        if swap {
            let grow = |mib| MachineReading {
                swap_used_mib: Some(mib),
                ..machine(Some(PressureLevel::Normal))
            };
            lim.set_machine_for_test(Some(grow(3_000)), t0);
            lim.set_machine_for_test(Some(grow(5_000)), t0 + 1);
            assert!(matches!(
                lim.current_machine_hold(),
                Some(MachineHold::Swap { .. })
            ));
        } else {
            lim.set_machine_for_test(Some(machine(Some(PressureLevel::Critical))), t0);
            assert!(matches!(
                lim.current_machine_hold(),
                Some(MachineHold::Pressure(_))
            ));
        }
        lim
    }

    /// A limiter under pressure `warn` with one job of `repo` holding the floor.
    fn floor_held_by(repo: &str) -> (Arc<Limiter>, AdmissionGuard) {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(12 * 1024);
        lim.set_machine_share(example_share());
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Warn))), now_ms());
        let floor = lim.try_admit_guard(4096).expect("the floor").for_repo(repo);
        (lim, floor)
    }

    #[test]
    fn a_claim_parked_long_at_the_floor_of_its_own_repo_names_the_cycle() {
        let (lim, _floor) = floor_held_by("Owner/Demo");
        let wait = lim.try_admit(NO_TICKET, 4096).unwrap_err();
        assert!(machine_parked(Err(wait.clone())));
        let generic = wait.view();
        // Before `PARKED_LONG_MS`: today's line, to the character.
        assert_eq!(
            lim.stall(&wait, "owner/demo", 4096, PARKED_LONG_MS - 1)
                .view(),
            generic
        );
        let stalled = lim.stall(&wait, "owner/demo", 4096, PARKED_LONG_MS + 60_000);
        let view = stalled.view();
        assert_eq!(view.gate, "machine-pressure");
        assert!(
            view.detail.starts_with(&generic.detail),
            "the long-park detail must extend the generic line"
        );
        assert!(
            view.detail
                .contains("may be waiting on this one (parked 11 min)")
                && view
                    .detail
                    .ends_with("cancel the run of the job that waits on this one"),
            "the long-park detail must name the wait and the fix"
        );
        // Admission is the same either way.
        assert!(machine_parked(lim.try_admit(NO_TICKET, 4096)));
    }

    #[test]
    fn a_floor_job_of_another_repo_or_of_none_keeps_the_generic_line() {
        let (lim, _floor) = floor_held_by("owner/demo");
        let wait = lim.try_admit(NO_TICKET, 4096).unwrap_err();
        let long = PARKED_LONG_MS * 3;
        assert_eq!(lim.stall(&wait, "owner/other", 4096, long), wait);
        // A second job whose repo is not known shares the floor's slot count.
        let _other = lim.adopt(100.into());
        assert_eq!(lim.stall(&wait, "owner/demo", 4096, long), wait);
        // No gate but the machine's is ever rewritten.
        let ceiling = Wait::Ceiling {
            inflight: 1,
            max: 1,
        };
        assert_eq!(lim.stall(&ceiling, "owner/demo", 4096, long), ceiling);
    }

    #[test]
    fn the_fix_named_is_the_light_extras_key_only_for_a_light_claim_with_it_off() {
        let (lim, _floor) = floor_held_by("owner/demo");
        let wait = lim.try_admit(NO_TICKET, 4096).unwrap_err();
        let fix = |cap| {
            lim.stall(&wait, "owner/demo", cap, PARKED_LONG_MS)
                .view()
                .detail
        };
        assert!(fix(LIGHT_EXTRA_MAX_MIB).ends_with("so this light job can run beside it"));
        assert!(fix(LIGHT_EXTRA_MAX_MIB + 1)
            .ends_with("cancel the run of the job that waits on this one"));
        lim.set_light_extras(true);
        assert!(
            fix(LIGHT_EXTRA_MAX_MIB).ends_with("cancel the run of the job that waits on this one")
        );
    }

    #[test]
    fn a_floor_job_counts_for_its_repo_until_it_ends() {
        let (lim, floor) = floor_held_by("owner/demo");
        let wait = lim.try_admit(NO_TICKET, 4096).unwrap_err();
        assert_ne!(lim.stall(&wait, "owner/demo", 4096, PARKED_LONG_MS), wait);
        drop(floor);
        assert!(lim.inner.lock().unwrap().repo_running.is_empty());
    }

    /// Parked behind the machine hold, in either of its wordings.
    fn machine_parked(w: Result<(), Wait>) -> bool {
        matches!(w, Err(Wait::Machine(_) | Wait::MachineVm { .. }))
    }

    #[test]
    fn a_hold_admits_two_light_extras_beside_a_heavy_job_under_pressure_and_swap() {
        for swap in [false, true] {
            let lim = held_with_extras(cfg(), swap);
            // Nothing running: the floor takes a claim of any size, as before.
            let _heavy = lim.try_admit_guard(8 * 1024).expect("the floor");
            // A claim over 1 GiB is not light: it parks behind the hold.
            assert!(
                machine_parked(lim.try_admit(NO_TICKET, LIGHT_EXTRA_MAX_MIB + 1)),
                "swap={swap}"
            );
            // Two at exactly 1 GiB run beside it; a third parks.
            let _a = lim
                .try_admit_guard(LIGHT_EXTRA_MAX_MIB)
                .expect("first extra");
            let _b = lim
                .try_admit_guard(LIGHT_EXTRA_MAX_MIB)
                .expect("second extra");
            assert!(
                machine_parked(lim.try_admit(NO_TICKET, LIGHT_EXTRA_MAX_MIB)),
                "swap={swap}"
            );
            assert_eq!(lim.snapshot().docker_inflight, 3, "swap={swap}");
        }
    }

    #[test]
    fn light_extras_stay_off_while_the_key_is_unset() {
        let lim = held_with_extras(cfg(), false);
        lim.set_light_extras(false);
        let _heavy = lim.try_admit_guard(8 * 1024).expect("the floor");
        assert!(machine_parked(lim.try_admit(NO_TICKET, 100)));
    }

    #[test]
    fn a_light_extra_is_judged_on_its_cap_not_its_p75_debit() {
        let mut c = cfg();
        c.reserve = crate::config::ReserveSetting::P75;
        let lim = held_with_extras(c, false);
        assert!(lim.reserving_p75(now_ms()), "p75 is in force");
        let _heavy = lim.try_admit_guard(8 * 1024).expect("the floor");
        let capped = |mib, shadow_mib| Reservation {
            mib,
            mcpu: 0,
            disk_mib: DISK_CHARGE_MIB,
            shadow_mib,
            shadow_p90_mib: shadow_mib,
        };
        // Its p75 figure is under 1 GiB, but its container may take 2 GiB.
        assert!(machine_parked(lim.try_admit(NO_TICKET, capped(2048, 512))));
        // Capped at 1 GiB it is an extra, and the ledger debits its p75 figure.
        let extra = lim
            .try_admit_guard(capped(LIGHT_EXTRA_MAX_MIB, 512))
            .expect("capped at 1 GiB");
        assert_eq!(extra.reservation().mib, 512);
    }

    #[test]
    fn once_only_extras_run_the_next_claim_waits_for_them_and_takes_the_floor() {
        let lim = held_with_extras(cfg(), false);
        let heavy = lim.try_admit_guard(8 * 1024).expect("the floor");
        let a = lim.try_admit_guard(512).expect("an extra");
        let b = lim.try_admit_guard(512).expect("an extra");
        drop(heavy);
        // Only extras are left: a light claim does not join them, and a heavy
        // one does not take the floor yet.
        assert!(machine_parked(lim.try_admit(NO_TICKET, 512)));
        assert!(machine_parked(lim.try_admit(NO_TICKET, 8 * 1024)));
        drop(a);
        assert!(machine_parked(lim.try_admit(NO_TICKET, 512)));
        drop(b);
        // The extras have finished: the next claim takes the floor, whatever its
        // size, and light ones may run beside it again.
        let _next = lim.try_admit_guard(8 * 1024).expect("the floor again");
        let _c = lim.try_admit_guard(512).expect("an extra beside it");
        assert_eq!(lim.snapshot().docker_inflight, 2);
    }

    #[test]
    fn an_adopted_job_is_a_floor_job_that_extras_may_run_beside() {
        let lim = held_with_extras(cfg(), false);
        let _adopted = lim.adopt(8192.into());
        let _a = lim.try_admit_guard(512).expect("beside the adopted job");
        let _b = lim.try_admit_guard(512).expect("beside the adopted job");
        assert!(machine_parked(lim.try_admit(NO_TICKET, 512)));
    }

    #[test]
    fn a_light_extra_still_meets_the_disk_gate_and_the_hard_ceiling() {
        // The hard ceiling: one slot, taken by the floor's job.
        let mut c = cfg();
        c.hard_ceiling = HardCeiling::Fixed(1);
        let lim = held_with_extras(c, false);
        let _heavy = lim.try_admit_guard(8 * 1024).expect("the floor");
        assert_eq!(
            lim.try_admit(NO_TICKET, 512),
            Err(Wait::Ceiling {
                inflight: 1,
                max: 1
            })
        );
        // The disk gate: room for the floor's job and nothing after it.
        let lim = held_with_extras(cfg(), false);
        lim.set_disk_admission(DiskAdmission::Floor(10));
        lim.set_disk_free_for_test(Some(13 * 1024), now_ms());
        let _heavy = lim.try_admit_guard(8 * 1024).expect("the floor");
        assert!(matches!(
            lim.try_admit(NO_TICKET, 512),
            Err(Wait::Disk { .. })
        ));
        // A refused extra takes no place: with room again it is admitted.
        lim.set_disk_free_for_test(Some(64 * 1024), now_ms());
        let _a = lim.try_admit_guard(512).expect("room again");
        let _b = lim.try_admit_guard(512).expect("the second place");
        assert!(machine_parked(lim.try_admit(NO_TICKET, 512)));
    }

    #[test]
    fn under_pressure_growing_swap_is_reported_as_pressure_and_keeps_the_floor() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(12 * 1024);
        lim.set_machine_share(example_share());
        let t0 = now_ms();
        let both = |mib| MachineReading {
            swap_used_mib: Some(mib),
            ..machine(Some(PressureLevel::Warn))
        };
        lim.set_machine_for_test(Some(both(3_000)), t0);
        lim.set_machine_for_test(Some(both(5_000)), t0 + 1);
        assert_eq!(
            lim.current_machine_hold(),
            Some(MachineHold::Pressure(PressureLevel::Warn))
        );
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        assert_eq!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Machine(MachineHold::Pressure(PressureLevel::Warn)))
        );
    }

    #[test]
    fn a_vm_larger_than_the_share_is_named_as_the_reason() {
        // 24 GiB VM on a 32 GiB machine that keeps 16: 16 GiB left for CI.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(24 * 1024);
        lim.set_machine_share(example_share());
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Warn))), now_ms());
        let _running = lim.adopt(100.into());
        let refused = lim.try_admit(NO_TICKET, 100).unwrap_err();
        assert_eq!(
            refused.view(),
            WaitView::new(
                "machine-pressure",
                "macOS memory pressure is warn and the Docker VM (24 GiB) is larger than the \
                 machine share leaves for CI (16 GiB): resize the VM — running one job at a time"
            )
        );
        // With light extras on, the wording says they may join.
        lim.set_light_extras(true);
        assert!(lim
            .try_admit(NO_TICKET, 2000)
            .unwrap_err()
            .view()
            .detail
            .ends_with("running one job at a time, plus up to 2 light ones"));
        lim.set_light_extras(false);
        // A VM that fits the share gets the plain wording.
        lim.set_vm_total_for_test(12 * 1024);
        assert_eq!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Machine(MachineHold::Pressure(PressureLevel::Warn)))
        );
    }

    #[test]
    fn an_unstated_or_zero_share_never_holds_but_still_measures() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(1 << 20);
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Critical))), now_ms());
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        let view = lim.snapshot().machine;
        assert_eq!(
            (view.share, view.pressure, view.hold),
            ("unstated", Some("critical"), None)
        );
        lim.set_machine_share(MachineShare {
            keep_memory_gib: Some(0),
            keep_cpus: Some(0),
        });
        lim.set_machine_for_test(Some(machine(Some(PressureLevel::Critical))), now_ms());
        assert_eq!(lim.current_machine_hold(), None);
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
    }

    #[test]
    fn growing_swap_holds_admission_once_the_share_is_declared() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(1 << 20);
        lim.set_machine_share(example_share());
        let t0 = now_ms();
        let swap = |mib| MachineReading {
            swap_used_mib: Some(mib),
            ..machine(Some(PressureLevel::Normal))
        };
        lim.set_machine_for_test(Some(swap(3_000)), t0);
        lim.set_machine_for_test(Some(swap(5_000)), t0 + 1);
        // One job already running: the floor (#160) is spent.
        let _running = lim.adopt(100.into());
        let refused = lim.try_admit(NO_TICKET, 100).unwrap_err();
        assert_eq!(
            refused,
            Wait::Machine(MachineHold::Swap { rise_mib: 2_000 })
        );
        assert_eq!(refused.view().gate, "swap");
        assert_eq!(lim.snapshot().machine.hold, Some("swap"));
    }

    #[test]
    fn the_boot_warnings_name_the_split_an_invalid_share_and_the_fix() {
        let lim = cpu_limiter(CpuMode::Auto, 10);
        lim.set_vm_total_for_test(24 * 1024);
        lim.set_machine_for_test(Some(machine(None)), now_ms());
        let unstated = lim.machine_warnings();
        assert_eq!(unstated.len(), 2, "{unstated:?}");
        assert!(
            unstated[0].contains("The Docker VM holds 24 of this machine's 32 GiB, leaving it 8.")
        );
        lim.set_machine_share(MachineShare {
            keep_memory_gib: Some(32),
            keep_cpus: Some(2),
        });
        let warnings = lim.machine_warnings();
        assert!(
            warnings[0].starts_with("host.keep_memory_gib (32 GiB) is not smaller")
                && warnings[0].contains("planning ignores it until it fits")
                && warnings[0].contains("the pressure and swap gates still apply"),
            "{warnings:?}"
        );
        assert!(warnings[1].starts_with("the Docker VM has 10 of this machine's 10 cores"));
        // Ignored, not planned against: the whole VM still bounds memory.
        assert_eq!(lim.snapshot().budget_mib, 24 * 1024 - 2048);
    }

    #[tokio::test]
    async fn a_hold_parks_admit_and_releasing_it_admits_at_once() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(1 << 20);
        lim.hold("VM resize pending".to_string(), 1_000);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let admission = tokio::spawn({
            let (lim, seen) = (lim.clone(), seen.clone());
            async move {
                lim.admit(100.into(), move |w| seen.lock().unwrap().push(w.clone()))
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while seen.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the held admission reports why it waits");
        assert_eq!(
            seen.lock().unwrap()[0],
            Wait::Held {
                reason: "VM resize pending".to_string()
            }
        );
        assert!(!admission.is_finished(), "a hold admits nothing");

        // Released: the parked caller is woken rather than left to its next retry.
        assert!(lim.release_hold());
        let guard = tokio::time::timeout(ADMIT_RETRY / 2, admission)
            .await
            .expect("admitted as soon as the hold was released")
            .expect("admission task");
        assert_eq!(lim.snapshot().docker_inflight, 1);
        drop(guard);
    }

    #[test]
    fn a_hold_keeps_its_date_across_a_new_reason_and_releases_once() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        assert_eq!(lim.current_hold(), None);
        assert!(!lim.release_hold(), "nothing to release");
        lim.hold("VM resize".to_string(), 100);
        lim.hold("VM resize, then a Docker upgrade".to_string(), 200);
        assert_eq!(
            lim.current_hold(),
            Some(Hold {
                reason: "VM resize, then a Docker upgrade".to_string(),
                since_ms: 100,
            })
        );
        assert!(lim.release_hold());
        assert_eq!(lim.current_hold(), None);
        assert!(!lim.release_hold());
    }

    #[test]
    fn a_hold_stops_new_admissions_only() {
        // Running and adopted containers are not admissions: a hold must never
        // strand the ledger's account of what is already on the host.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(20_480);
        assert!(lim.try_admit(NO_TICKET, 1000).is_ok());
        lim.hold("resize".to_string(), 5);
        let adopted = lim.adopt(2000.into());
        let view = lim.snapshot();
        assert_eq!(view.docker_inflight, 2);
        assert_eq!(view.reserved_mib, 3000);
        assert!(lim.try_admit(NO_TICKET, 100).is_err());
        drop(adopted);
        assert_eq!(lim.snapshot().reserved_mib, 1000);
    }

    #[test]
    fn the_budget_view_always_carries_the_hold_key() {
        // `null` rather than absent, so a client can tell "not held" from "a
        // daemon too old to say".
        let lim = Limiter::new(cfg(), &HashMap::new());
        let json = serde_json::to_value(lim.snapshot()).unwrap();
        assert_eq!(json["hold"], serde_json::Value::Null);
        assert!(json.as_object().unwrap().contains_key("hold"));

        lim.hold("VM resize".to_string(), 1_790_000_000_000);
        let json = serde_json::to_value(lim.snapshot()).unwrap();
        assert_eq!(
            json["hold"],
            serde_json::json!({"reason": "VM resize", "since_ms": 1_790_000_000_000u64})
        );
    }

    // --- pause stops what starts (ADR-0023) ----------------------------------
    //
    // Pause used to stop claiming only: a claim already parked here was admitted
    // the moment it fit, under the operator's pause and in the middle of the
    // janitor's reclamation alike.

    /// Poll until `seen`'s latest refusal is `want` — the parked caller has run
    /// its re-check — or fail after five seconds.
    async fn until_last_wait(seen: &Mutex<Vec<Wait>>, want: Wait) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while seen.lock().unwrap().last() != Some(&want) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the parked admission never said {want:?}"));
    }

    #[tokio::test]
    async fn a_pause_parks_admit_and_resuming_admits_at_once() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(1 << 20); // room to spare: only the pause refuses
        assert!(lim.pause(Pause::Reclaim));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let admission = tokio::spawn({
            let (lim, seen) = (lim.clone(), seen.clone());
            async move {
                lim.admit(100.into(), move |w| seen.lock().unwrap().push(w.clone()))
                    .await
            }
        });
        until_last_wait(&seen, Wait::Paused { by: Pause::Reclaim }).await;
        assert!(!admission.is_finished(), "a pause admits nothing");

        // The operator pausing mid-reclamation takes the pause over: the parked
        // claim says so at once, and the janitor's resume no longer lifts it.
        assert!(lim.pause(Pause::Operator));
        until_last_wait(
            &seen,
            Wait::Paused {
                by: Pause::Operator,
            },
        )
        .await;
        assert!(!lim.resume(Pause::Reclaim));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!admission.is_finished(), "still the operator's pause");

        // Resumed: the parked caller is woken rather than left to its next retry.
        assert!(lim.resume(Pause::Operator));
        let guard = tokio::time::timeout(ADMIT_RETRY / 2, admission)
            .await
            .expect("admitted as soon as faber resumed")
            .expect("admission task");
        assert_eq!(lim.snapshot().docker_inflight, 1);
        drop(guard);
    }

    #[test]
    fn the_janitor_takes_only_a_free_pause_and_lifts_only_its_own() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        assert_eq!(lim.current_pause(), None);
        assert!(!lim.resume(Pause::Operator), "nothing to lift");

        assert!(lim.pause(Pause::Reclaim));
        assert!(!lim.pause(Pause::Reclaim), "already paused");
        assert!(lim.resume(Pause::Reclaim));
        assert_eq!(lim.current_pause(), None);

        // The operator's pause is never the janitor's to take or to lift.
        assert!(lim.pause(Pause::Operator));
        assert!(!lim.pause(Pause::Reclaim));
        assert!(!lim.resume(Pause::Reclaim));
        assert_eq!(lim.current_pause(), Some(Pause::Operator));
        assert!(!lim.pause(Pause::Operator), "pausing twice changes nothing");
        assert!(lim.resume(Pause::Operator));

        // The operator's resume lifts the janitor's, as it always has.
        assert!(lim.pause(Pause::Reclaim));
        assert!(lim.resume(Pause::Operator));
        assert_eq!(lim.current_pause(), None);
        assert!(!lim.resume(Pause::Reclaim), "nothing left for the janitor");
    }

    #[test]
    fn a_pause_stops_new_admissions_only() {
        // As with a hold: an adopted container is already running, so a pause
        // must never keep it off the ledger.
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(20_480);
        lim.pause(Pause::Operator);
        let adopted = lim.adopt(2000.into());
        assert_eq!(lim.snapshot().reserved_mib, 2000);
        assert!(lim.try_admit(NO_TICKET, 100).is_err());
        drop(adopted);
        assert_eq!(lim.snapshot().reserved_mib, 0);
    }

    // --- the disk gate (ADR-0024 §1) -----------------------------------------
    //
    // Several Docker jobs were admitted into a volume with little free space, then
    // more at even less, and filled it within minutes: the memory gates know
    // nothing of disk.

    /// A limiter with memory to spare and a 10 GiB admission floor, so the disk
    /// gate is the only one that can refuse.
    fn disk_limiter(free_mib: u64) -> Arc<Limiter> {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(1 << 20);
        lim.set_disk_admission(DiskAdmission::Floor(10));
        lim.set_disk_free_for_test(Some(free_mib), now_ms());
        lim
    }

    #[test]
    fn the_disk_gate_charges_the_job_it_admits_and_the_ramping_ones() {
        // 16 GiB free over a 10 GiB floor. Each admission holds 3 GiB for the next
        // ten minutes, and the job being admitted is charged its own 3 GiB too
        // (ADR-0032 §1): the second lands exactly on the floor — allowed — and
        // the third is refused.
        let lim = disk_limiter(16 * 1024);
        for _ in 0..2 {
            assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        }
        let refused = lim.try_admit(NO_TICKET, 100).unwrap_err();
        assert_eq!(
            refused,
            Wait::Disk {
                free_mib: 16 * 1024,
                volume: crate::host::DiskVolume::Docker,
                ramping: 2,
                held_mib: 6 * 1024,
                charge_mib: DISK_CHARGE_MIB,
                floor_gib: 10,
            }
        );
        assert_eq!(
            refused.view(),
            WaitView::new(
                "disk",
                "16 GiB free on the Docker volume (6 GiB held for 2 jobs still starting), \
                 needs 3 GiB above the 10 GiB admission floor"
            )
        );
        // Ten minutes on, those jobs have written what they were going to, and the
        // reading and the job's own charge alone decide again.
        for r in lim.inner.lock().unwrap().disk.ramp.iter_mut() {
            r.at_ms -= DISK_RAMP_WINDOW_MS;
        }
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        assert_eq!(lim.snapshot().disk.ramping, 1, "the aged-out two forgotten");
    }

    // --- A ramp charge is what a job has yet to write -------------------------
    //
    // In November 2026 a Linux VM with limited free space admitted three or four
    // jobs, then nothing for up to ten minutes while free space barely moved. Each
    // charge was held whole on top of a reading that already showed the job's
    // writes.

    #[test]
    fn what_ramping_jobs_have_written_is_not_held_twice() {
        let lim = disk_limiter(16 * 1024);
        for _ in 0..2 {
            assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        }
        assert!(
            lim.try_admit(NO_TICKET, 100).is_err(),
            "6 GiB held, as before"
        );
        // The two write 4 GiB between them: 12 GiB free, 2 GiB still to come.
        lim.set_disk_free_for_test(Some(12 * 1024), now_ms());
        assert_eq!(lim.snapshot().disk.held_mib, 2 * 1024);
        // 12 - 2 - 3 = 7 GiB, under the floor: still refused, on the real figure.
        assert!(lim.try_admit(NO_TICKET, 100).is_err());
        // The janitor frees 4 GiB: 16 GiB free, judged as before the window
        // started writing — 16 - 6 - 3 = 7 GiB — so nothing is credited twice.
        lim.set_disk_free_for_test(Some(16 * 1024), now_ms());
        assert_eq!(lim.snapshot().disk.held_mib, 6 * 1024);
        // Plenty more room: admitted, with the two still ramping.
        lim.set_disk_free_for_test(Some(30 * 1024), now_ms());
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
    }

    #[test]
    fn the_credit_never_exceeds_the_charges() {
        // A job that writes far more than its charge frees no one else's: the
        // credit stops at what the window was charged, and the reading does the rest.
        let mut disk = DiskLedger::default();
        let at = |free_mib| DiskReading {
            free_mib,
            at_ms: 1_000,
            volume: crate::host::DiskVolume::Docker,
        };
        disk.admitted(1_000, DISK_CHARGE_MIB, Some(at(40 * 1024)));
        assert_eq!(disk.held_against(2_000, Some(at(39 * 1024))), (1, 2 * 1024));
        assert_eq!(disk.held_against(2_000, Some(at(20 * 1024))), (1, 0));
        // Free space that rose is no write: the whole charge stands.
        assert_eq!(
            disk.held_against(2_000, Some(at(45 * 1024))),
            (1, DISK_CHARGE_MIB)
        );
    }

    #[test]
    fn writes_are_credited_only_against_the_volume_they_were_measured_on() {
        use crate::host::DiskVolume::{LinuxVm, MacVms};
        let mut disk = DiskLedger::default();
        let reading = |volume, free_mib| DiskReading {
            free_mib,
            at_ms: 1_000,
            volume,
        };
        // A macOS VM, measured on the Mac's volume, and a Docker job on the
        // Linux VM's disk.
        disk.admitted(
            1_000,
            DISK_CHARGE_DIND_MIB,
            Some(reading(MacVms, 100 * 1024)),
        );
        disk.admitted(1_000, DISK_CHARGE_MIB, Some(reading(LinuxVm, 30 * 1024)));
        let gross = DISK_CHARGE_DIND_MIB + DISK_CHARGE_MIB;
        // The Linux disk lost 2 GiB: only the Docker job's charge shrinks.
        assert_eq!(
            disk.held_against(2_000, Some(reading(LinuxVm, 28 * 1024))),
            (2, gross - 2 * 1024)
        );
        // An entry with no baseline is never credited.
        let mut bare = DiskLedger::default();
        bare.admitted(1_000, DISK_CHARGE_MIB, None);
        assert_eq!(
            bare.held_against(2_000, Some(reading(LinuxVm, 1024))),
            (1, DISK_CHARGE_MIB)
        );
        // A stale reading credits nothing.
        let stale = DiskReading {
            at_ms: 0,
            ..reading(LinuxVm, 1024)
        };
        let late = crate::host::DISK_READING_MAX_AGE_MS + 1;
        assert_eq!(disk.held_against(late, Some(stale)).1, gross);
    }

    // --- ADR-0032 §1: the gate charges the job it admits ---------------------
    //
    // In October 2026 nothing had been admitted for ten minutes, so the gate held
    // nothing back, and a dind job got in with free space barely over the floor.
    // It wrote gigabytes within minutes and took Docker down.

    #[test]
    fn a_dind_job_admitted_alone_is_charged_its_own_ten_gib() {
        let lim = disk_limiter(11 * 1024);
        let dind = lim.reservation_for("owner/demo::1::e2e", true);
        assert_eq!(dind.disk_mib, DISK_CHARGE_DIND_MIB);
        let refused = lim.try_admit(NO_TICKET, dind).unwrap_err();
        assert_eq!(
            refused,
            Wait::Disk {
                free_mib: 11 * 1024,
                volume: crate::host::DiskVolume::Docker,
                ramping: 0,
                held_mib: 0,
                charge_mib: DISK_CHARGE_DIND_MIB,
                floor_gib: 10,
            }
        );
        assert_eq!(
            refused.view().detail,
            "11 GiB free on the Docker volume, needs 10 GiB above the 10 GiB admission floor"
        );
        // It needs 20 GiB free, and at 20 it lands exactly on the floor.
        lim.set_disk_free_for_test(Some(20 * 1024 - 1), now_ms());
        assert!(lim.try_admit(NO_TICKET, dind).is_err());
        lim.set_disk_free_for_test(Some(20 * 1024), now_ms());
        assert_eq!(lim.try_admit(NO_TICKET, dind), Ok(()));
        assert_eq!(lim.snapshot().disk.held_mib, DISK_CHARGE_DIND_MIB);
    }

    #[test]
    fn a_light_job_still_runs_down_to_thirteen_gib() {
        // A profile granted no daemon is charged 3 GiB: over a 10 GiB floor it is
        // admitted at 13.5 GiB free and refused at 12.5.
        let lim = disk_limiter(13 * 1024 + 512);
        let light = lim.reservation_for("owner/demo::1::lint", false);
        assert_eq!(light.disk_mib, DISK_CHARGE_MIB);
        assert_eq!(lim.try_admit(NO_TICKET, light), Ok(()));

        let lim = disk_limiter(12 * 1024 + 512);
        assert_eq!(
            lim.try_admit(NO_TICKET, light),
            Err(Wait::Disk {
                free_mib: 12 * 1024 + 512,
                volume: crate::host::DiskVolume::Docker,
                ramping: 0,
                held_mib: 0,
                charge_mib: DISK_CHARGE_MIB,
                floor_gib: 10,
            })
        );
    }

    #[test]
    fn the_charge_follows_the_dind_grant_for_every_class() {
        // The charge is per class of job, decided by the profile's grant — the
        // learned memory caps and a pin change nothing about it.
        let mut pinned = HashMap::new();
        pinned.insert(
            "owner/demo::1::pinned".to_string(),
            container_limits(512, 512, 0.0),
        );
        let lim = Limiter::new(cfg(), &pinned);
        for class in ["owner/demo::1::new", "owner/demo::1::pinned"] {
            assert_eq!(
                lim.reservation_for(class, true).disk_mib,
                DISK_CHARGE_DIND_MIB
            );
            assert_eq!(lim.reservation_for(class, false).disk_mib, DISK_CHARGE_MIB);
        }
        let cohort = ["owner/demo::1::new".to_string()];
        assert_eq!(
            lim.sizing_for("owner/demo::1::pinned", &cohort, true)
                .reservation
                .disk_mib,
            DISK_CHARGE_DIND_MIB
        );
    }

    #[test]
    fn window_charges_of_mixed_classes_sum_what_each_was_charged() {
        // 30 GiB free over a 10 GiB floor leaves 20 GiB to charge. The window keeps
        // each admission's own charge, so a dind job and a light one hold 13 GiB
        // between them — not 6, and not 20.
        let lim = disk_limiter(30 * 1024);
        let dind = lim.reservation_for("owner/demo::1::e2e", true);
        let light = lim.reservation_for("owner/demo::1::lint", false);
        assert_eq!(lim.try_admit(NO_TICKET, dind), Ok(()));
        assert_eq!(lim.try_admit(NO_TICKET, light), Ok(()));
        // 13 held + 10 of its own is 23: the next dind job parks…
        assert_eq!(
            lim.try_admit(NO_TICKET, dind),
            Err(Wait::Disk {
                free_mib: 30 * 1024,
                volume: crate::host::DiskVolume::Docker,
                ramping: 2,
                held_mib: 13 * 1024,
                charge_mib: DISK_CHARGE_DIND_MIB,
                floor_gib: 10,
            })
        );
        let view = lim.snapshot().disk;
        assert!(!view.closed, "a light job still fits: {view:?}");
        // …while light ones still run: 13 + 3, then 16 + 3.
        assert_eq!(lim.try_admit(NO_TICKET, light), Ok(()));
        assert_eq!(lim.try_admit(NO_TICKET, light), Ok(()));
        // 19 + 3 is 22: now a light one parks too, and the gate is closed.
        assert_eq!(
            lim.try_admit(NO_TICKET, light),
            Err(Wait::Disk {
                free_mib: 30 * 1024,
                volume: crate::host::DiskVolume::Docker,
                ramping: 4,
                held_mib: 19 * 1024,
                charge_mib: DISK_CHARGE_MIB,
                floor_gib: 10,
            })
        );
        assert!(lim.snapshot().disk.closed);
        // The dind admission ages out first, and takes its whole 10 GiB with it.
        lim.inner.lock().unwrap().disk.ramp[0].at_ms -= DISK_RAMP_WINDOW_MS;
        let view = lim.snapshot().disk;
        assert_eq!((view.ramping, view.held_mib), (3, 9 * 1024));
        assert_eq!(lim.try_admit(NO_TICKET, dind), Ok(()));
        assert_eq!(lim.snapshot().disk.held_mib, 19 * 1024);
    }

    #[test]
    fn the_disk_view_names_the_charge_a_parked_claim_waits_on() {
        // 15 GiB free over a 10 GiB floor: room for a light job's 3 GiB, not for a
        // dind job's 10. The dashboard says which charge is being waited on.
        let lim = disk_limiter(15 * 1024);
        let dind = lim.reservation_for("owner/demo::1::e2e", true);
        let light = lim.reservation_for("owner/demo::1::lint", false);
        assert_eq!(lim.snapshot().disk.charge_mib, None, "nothing is parked");
        let _light_parked = lim.take_ticket(light);
        assert_eq!(
            lim.snapshot().disk.charge_mib,
            None,
            "the light claim's charge fits, so the gate holds nothing back"
        );
        let _dind_parked = lim.take_ticket(dind);
        let view = lim.snapshot().disk;
        assert_eq!(view.charge_mib, Some(DISK_CHARGE_DIND_MIB));
        assert!(!view.closed, "light jobs still start: {view:?}");
        let json = serde_json::to_value(lim.snapshot()).unwrap();
        assert_eq!(json["disk"]["charge_mib"], DISK_CHARGE_DIND_MIB);
    }

    #[test]
    fn a_disk_refusal_says_what_it_read() {
        let one = Wait::Disk {
            free_mib: 8397,
            volume: crate::host::DiskVolume::Docker,
            ramping: 1,
            held_mib: DISK_CHARGE_MIB,
            charge_mib: DISK_CHARGE_MIB,
            floor_gib: 10,
        };
        assert_eq!(
            one.view().detail,
            "8.2 GiB free on the Docker volume (3 GiB held for 1 job still starting), needs \
             3 GiB above the 10 GiB admission floor"
        );
        // Nothing held, nothing said about it — but the job's own charge always is.
        let none = Wait::Disk {
            free_mib: 170,
            volume: crate::host::DiskVolume::Docker,
            ramping: 0,
            held_mib: 0,
            charge_mib: DISK_CHARGE_DIND_MIB,
            floor_gib: 10,
        };
        assert_eq!(
            none.view().detail,
            "0.2 GiB free on the Docker volume, needs 10 GiB above the 10 GiB admission floor"
        );
    }

    #[test]
    fn a_stale_failed_or_missing_disk_reading_holds_nothing_shut() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(1 << 20);
        lim.set_disk_admission(DiskAdmission::Floor(10));
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()), "never measured");

        lim.set_disk_free_for_test(Some(1024), now_ms());
        assert!(matches!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Disk { .. })
        ));
        // A failed measurement replaces nothing: one `df` that timed out must not
        // let a parked queue through a gate a reading seconds ago had shut.
        lim.set_disk_free_for_test(None, now_ms());
        assert!(matches!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Disk { .. })
        ));
        // A reading nobody has refreshed for two minutes is no evidence.
        let stale = now_ms() - host::DISK_READING_MAX_AGE_MS - 1_000;
        lim.set_disk_free_for_test(Some(1024), stale);
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        let view = lim.snapshot().disk;
        assert_eq!(view.free_mib, Some(1024));
        assert!(!view.fresh && !view.closed, "{view:?}");
        assert!(view.reading_age_s.unwrap() > 120, "{view:?}");
        assert_eq!(lim.disk_short_of_floor(now_ms()), None);
    }

    #[test]
    fn an_unstated_or_off_disk_gate_admits_however_full_but_still_measures() {
        for admission in [DiskAdmission::Unstated, DiskAdmission::Off] {
            let lim = Limiter::new(cfg(), &HashMap::new());
            lim.set_vm_total_for_test(1 << 20);
            lim.set_disk_admission(admission);
            lim.set_disk_free_for_test(Some(0), now_ms());
            assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
            assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
            assert_eq!(
                lim.disk_short_of_floor(now_ms()),
                None,
                "nor does it hold a restart back"
            );
            // Measured and counted all the same, so the dashboard shows what a
            // floor would see before anyone sets one.
            let view = lim.snapshot().disk;
            assert_eq!(view.mode, admission.as_str());
            assert_eq!((view.floor_gib, view.closed), (None, false));
            assert_eq!(
                (view.free_mib, view.ramping, view.held_mib),
                (Some(0), 2, 2 * DISK_CHARGE_MIB)
            );
            assert_eq!(view.charge_mib, None, "and it holds no claim back");
        }
    }

    #[test]
    fn revival_asks_about_the_disk_without_the_ramp_allowance() {
        // A restart kills whatever was ramping, so only the reading itself can
        // hold one back (ADR-0024 §2) — and it admits nothing, so no job's own
        // charge is taken either (ADR-0032 §1 leaves revival as it was).
        let lim = disk_limiter(14 * 1024);
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        assert!(matches!(
            lim.try_admit(NO_TICKET, 100),
            Err(Wait::Disk { .. })
        ));
        assert_eq!(lim.disk_short_of_floor(now_ms()), None);
        lim.set_disk_free_for_test(Some(9 * 1024), now_ms());
        assert_eq!(
            lim.disk_short_of_floor(now_ms()),
            Some(ShortOfRoom {
                free_mib: 9 * 1024,
                volume: crate::host::DiskVolume::Docker,
                held_mib: 0,
                floor_gib: 10,
            })
        );
    }

    #[test]
    fn the_disk_view_contract_field_names() {
        // The dashboard reads these by name, and an unstated host must say so.
        let lim = Limiter::new(cfg(), &HashMap::new());
        assert_eq!(
            serde_json::to_value(lim.snapshot()).unwrap()["disk"],
            serde_json::json!({
                "mode": "unstated", "floor_gib": null, "free_mib": null, "volume": null,
                "reading_age_s": null, "fresh": false, "host_free_mib": null,
                "vm_free_mib": null, "vm_reading_age_s": null, "vm_unreadable": null,
                "ramping": 0, "held_mib": 0, "charge_mib": null, "closed": false,
                "vm_grow": null
            })
        );
        let lim = disk_limiter(8 * 1024);
        let disk = &serde_json::to_value(lim.snapshot()).unwrap()["disk"];
        assert_eq!(disk["mode"], "on");
        assert_eq!(disk["floor_gib"], 10);
        assert_eq!(disk["free_mib"], 8 * 1024);
        assert!(disk["reading_age_s"].as_u64().unwrap() < 60);
        assert_eq!(disk["fresh"], true);
        assert_eq!(disk["closed"], true);
        assert_eq!(disk["volume"], "docker");
    }

    fn vm_reading(free_mib: u64, at_ms: u64) -> host::VmDisk {
        host::VmDisk::Read(DiskReading {
            free_mib,
            at_ms,
            volume: host::DiskVolume::LinuxVm,
        })
    }

    #[test]
    fn a_full_linux_vm_disk_closes_the_gate_whatever_the_host_volume_reads() {
        // #410: 200 GiB free on the host volume, 1 GiB left inside the VM. The
        // gate used to read only the first and admitted into the second.
        let lim = disk_limiter(200 * 1024);
        lim.set_vm_disk_for_test(vm_reading(1024, now_ms()), now_ms());
        let refused = lim.try_admit(NO_TICKET, 100).unwrap_err();
        assert_eq!(
            refused,
            Wait::Disk {
                free_mib: 1024,
                volume: host::DiskVolume::LinuxVm,
                ramping: 0,
                held_mib: 0,
                charge_mib: DISK_CHARGE_MIB,
                floor_gib: 10,
            }
        );
        assert!(
            refused
                .view()
                .detail
                .starts_with("1 GiB free on the Linux VM's disk"),
            "the claim names the volume that is short: {}",
            refused.view().detail
        );
        // The critical floor reads the same tighter reading.
        let fresh = lim.fresh_disk_reading(now_ms()).unwrap();
        assert_eq!(
            (fresh.free_mib, fresh.volume),
            (1024, host::DiskVolume::LinuxVm)
        );
        // The host volume's own reading stays apart: a macOS VM job is not in there.
        let host = lim.fresh_host_reading(now_ms()).unwrap();
        assert_eq!(host.free_mib, 200 * 1024);
        assert_ne!(host.volume, host::DiskVolume::LinuxVm);
        // `/api/state` says which volume bound, and shows both.
        let view = lim.snapshot().disk;
        assert_eq!(view.volume, Some(host::DiskVolume::LinuxVm));
        assert_eq!(
            (view.free_mib, view.host_free_mib, view.vm_free_mib),
            (Some(1024), Some(200 * 1024), Some(1024))
        );
        assert!(view.closed);
        // Revival asks about the host volume only: a full VM disk is room only
        // Docker can make, so it must not hold Docker down.
        assert_eq!(lim.disk_short_of_floor(now_ms()), None);
        // Room back inside the VM opens the gate again.
        lim.set_vm_disk_for_test(vm_reading(40 * 1024, now_ms()), now_ms());
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
    }

    #[test]
    fn an_unreadable_linux_vm_disk_is_surfaced_and_not_acted_on() {
        let lim = disk_limiter(200 * 1024);
        lim.set_vm_disk_for_test(
            host::VmDisk::Unreadable("vm-disk probe failed: no such image".into()),
            now_ms(),
        );
        // Not breached: the gate is where the host volume alone puts it.
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        let view = lim.snapshot().disk;
        assert_eq!(
            view.vm_unreadable.as_deref(),
            Some("vm-disk probe failed: no such image")
        );
        assert_eq!(view.volume, Some(host::DiskVolume::Docker));
        assert_eq!(view.vm_free_mib, None);
        // A last good reading that has aged out counts for nothing either.
        lim.set_vm_disk_for_test(
            vm_reading(0, now_ms() - host::DISK_READING_MAX_AGE_MS - 1),
            now_ms(),
        );
        assert_eq!(
            lim.snapshot().disk.vm_unreadable,
            None,
            "a reading clears it"
        );
        assert_eq!(lim.try_admit(NO_TICKET, 100), Ok(()));
        // And a host without a Linux VM is unchanged by the call.
        lim.set_vm_disk_for_test(host::VmDisk::Absent, now_ms());
        assert_eq!(lim.snapshot().disk.vm_free_mib, Some(0));
    }

    #[test]
    fn a_probe_failing_with_enospc_keeps_the_gate_shut() {
        // The probe reads a full disk as a zero reading (docker.rs), not as
        // unreadable, so it neither ages out to the Mac volume nor opens the gate.
        let lim = disk_limiter(200 * 1024);
        lim.set_vm_disk_for_test(vm_reading(0, now_ms()), now_ms());
        assert!(lim.try_admit(NO_TICKET, 100).is_err());
        let view = lim.snapshot().disk;
        assert_eq!(view.volume, Some(host::DiskVolume::LinuxVm));
        assert_eq!(view.vm_free_mib, Some(0));
        assert_eq!(view.vm_unreadable, None);
    }

    #[tokio::test]
    async fn a_claim_parked_on_disk_is_admitted_as_soon_as_room_returns() {
        let lim = disk_limiter(2 * 1024);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let admission = tokio::spawn({
            let (lim, seen) = (lim.clone(), seen.clone());
            async move {
                lim.admit(100.into(), move |w| seen.lock().unwrap().push(w.clone()))
                    .await
            }
        });
        until_last_wait(
            &seen,
            Wait::Disk {
                free_mib: 2 * 1024,
                volume: crate::host::DiskVolume::Docker,
                ramping: 0,
                held_mib: 0,
                charge_mib: DISK_CHARGE_MIB,
                floor_gib: 10,
            },
        )
        .await;
        assert!(!admission.is_finished(), "a full disk admits nothing");

        // Room back: the reading wakes the parked claim rather than leaving it to
        // its next retry.
        lim.set_disk_free_for_test(Some(40 * 1024), now_ms());
        let guard = tokio::time::timeout(ADMIT_RETRY / 2, admission)
            .await
            .expect("admitted as soon as there was room")
            .expect("admission task");
        assert_eq!(lim.snapshot().disk.ramping, 1);
        drop(guard);
    }

    #[tokio::test]
    async fn a_failed_provision_leaves_ramping_unchanged() {
        // #89: a GitHub 5xx burst failed dozens of mints in an hour, each holding
        // 3 GiB for ten minutes, and the gate refused with plenty of space free. A
        // guard dropped before any container started gives its charge back with its
        // memory.
        let lim = disk_limiter(40 * 1024);
        let failed = lim.admit(100.into(), |_| {}).await;
        assert_eq!(
            lim.snapshot().disk.ramping,
            1,
            "charged while it provisions"
        );
        drop(failed);
        let disk = lim.snapshot().disk;
        assert_eq!((disk.ramping, disk.held_mib), (0, 0));

        // Giving one back takes only its own entry, not a neighbour's.
        let neighbour = lim.admit(100.into(), |_| {}).await;
        let failed = lim.admit(100.into(), |_| {}).await;
        assert_eq!(lim.snapshot().disk.ramping, 2);
        drop(failed);
        assert_eq!(lim.snapshot().disk.ramping, 1);

        // An adoption was never charged, so it has nothing to give back.
        drop(lim.adopt(100.into()));
        assert_eq!(lim.snapshot().disk.ramping, 1);
        drop(neighbour);
    }

    #[tokio::test]
    async fn a_finished_job_gives_its_ramp_charge_back() {
        // #161: short jobs kept their charge for the whole window after their
        // containers were gone, and a handful of them held tens of GiB on a disk
        // with plenty free.
        let lim = disk_limiter(40 * 1024);
        let running = lim.admit(100.into(), |_| {}).await;
        let ended = lim.admit(100.into(), |_| {}).await;
        assert_eq!(lim.snapshot().disk.held_mib, 2 * DISK_CHARGE_MIB);

        // The one that ends inside the window leaves `held_mib` lower than the
        // one still running, which keeps its charge.
        drop(ended);
        let disk = lim.snapshot().disk;
        assert_eq!((disk.ramping, disk.held_mib), (1, DISK_CHARGE_MIB));

        // Still running when the window passes: aged out, not released.
        lim.inner.lock().unwrap().disk.ramp[0].at_ms -= DISK_RAMP_WINDOW_MS;
        assert_eq!(lim.snapshot().disk.held_mib, 0);
        drop(running);
        assert_eq!(lim.snapshot().disk.ramping, 0);
    }

    #[tokio::test]
    async fn a_running_job_keeps_its_ramp_charge_until_the_window_passes() {
        let lim = disk_limiter(40 * 1024);
        let running = lim.admit(100.into(), |_| {}).await;
        assert_eq!(lim.snapshot().disk.held_mib, DISK_CHARGE_MIB);
        // Nine minutes in, still charged.
        lim.inner.lock().unwrap().disk.ramp[0].at_ms -= 9 * 60 * 1000;
        assert_eq!(lim.snapshot().disk.held_mib, DISK_CHARGE_MIB);
        // Past the window, forgotten while the job still runs.
        lim.inner.lock().unwrap().disk.ramp[0].at_ms -= 60 * 1000;
        assert_eq!(lim.snapshot().disk.held_mib, 0);
        drop(running);
    }

    #[test]
    fn releasing_a_ramp_entry_twice_or_after_it_aged_out_is_a_no_op() {
        let mut disk = DiskLedger::default();
        let a = disk.admitted(1_000, DISK_CHARGE_MIB, None);
        let b = disk.admitted(2_000, DISK_CHARGE_DIND_MIB, None);
        disk.release(a);
        disk.release(a);
        assert_eq!(disk.held(3_000), (1, DISK_CHARGE_DIND_MIB));
        // `b` aged out of the window, then is released: nothing changes.
        let later = 2_000 + DISK_RAMP_WINDOW_MS;
        assert_eq!(disk.held(later), (0, 0));
        disk.release(b);
        disk.release(b);
        assert_eq!(disk.held(3_000), (0, 0));
        // An unknown id takes nothing.
        let c = disk.admitted(4_000, DISK_CHARGE_MIB, None);
        disk.release(c + 99);
        assert_eq!(disk.held(4_000), (1, DISK_CHARGE_MIB));
    }

    #[test]
    fn cores_format_without_trailing_zeros() {
        assert_eq!(fmt_cores(4000), "4");
        assert_eq!(fmt_cores(1250), "1.25");
        assert_eq!(fmt_cores(1500), "1.5");
        assert_eq!(fmt_cores(10_000), "10");
        assert_eq!(fmt_cores(0), "0");
    }

    // --- ADR-0033 rollout step 1: the shadow p75 reservation -----------------
    //
    // Measured and shown, never debited. Each test below pins one clause of §1, or
    // the promise that admission is exactly what it was.

    #[test]
    fn the_view_carries_the_window_size() {
        // The dashboard says how far a filling window is ("12 of 20 runs") while
        // the p75 and p90 figures still equal the cap, so the view names the size.
        let mut c = cfg();
        c.window = 7;
        let lim = Limiter::new(c, &HashMap::new());
        assert_eq!(lim.snapshot().window, 7);
        let json = serde_json::to_value(lim.snapshot()).unwrap();
        assert_eq!(json["window"], 7);
    }

    #[test]
    fn the_state_view_names_the_shadow_totals() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        let json = serde_json::to_value(lim.snapshot()).unwrap();
        for key in ["reserved_p75_mib", "reserved_p90_mib"] {
            assert!(json.get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn the_p90_shadow_total_leaves_with_its_job() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(64 * 1024);
        let guard = lim.adopt(Reservation {
            mib: 3000,
            shadow_mib: 1200,
            shadow_p90_mib: 1300,
            ..Default::default()
        });
        assert_eq!(lim.snapshot().reserved_p90_mib, 1300);
        assert_eq!(lim.snapshot().reserved_mib, 3000);
        drop(guard);
        assert_eq!(lim.snapshot().reserved_p90_mib, 0);
    }

    /// The promise of step 1: admission debits exactly what it debited before, and
    /// the p75 total is a second number beside it.
    #[test]
    fn admission_debits_the_cap_not_the_shadow() {
        let mut c = cfg();
        c.window = 4;
        c.margin = 1.0;
        c.profiling_cap_mib = 16 * 1024;
        let lim = Limiter::new(c, &HashMap::new());
        lim.set_vm_total_for_test(64 * 1024);
        let k = "owner/demo::1::visual";
        for peak in [1000, 1000, 9000, 1000] {
            lim.record_run(k, "visual", &report(peak, 0));
        }
        let res = lim.reservation_for(k, false);
        assert!(res.shadow_mib < res.mib, "the shadow is smaller: {res:?}");
        assert_eq!(res.mib, 9000, "and the debit is the cap");

        let ticket = lim.take_ticket(res);
        lim.try_admit_charged(ticket.id, res).unwrap();
        let v = lim.snapshot();
        assert_eq!(v.reserved_mib, 9000, "Gate 1 debited the cap");
        assert_eq!(
            v.reserved_p75_mib, res.shadow_mib,
            "the shadow is only shown"
        );

        // And Gate 1 still refuses on the cap: 9000 + 9000 > a 14 GiB budget.
        lim.set_vm_total_for_test(2048 + 14 * 1024);
        assert!(matches!(
            lim.try_admit(NO_TICKET, res),
            Err(Wait::Memory { need_mib: 9000, .. })
        ));
    }

    #[test]
    fn the_shadow_total_leaves_with_its_job() {
        let lim = Limiter::new(cfg(), &HashMap::new());
        lim.set_vm_total_for_test(64 * 1024);
        let guard = lim.adopt(Reservation {
            mib: 3000,
            shadow_mib: 1200,
            shadow_p90_mib: 1300,
            ..Default::default()
        });
        assert_eq!(lim.snapshot().reserved_p75_mib, 1200);
        assert_eq!(lim.snapshot().reserved_mib, 3000);
        drop(guard);
        assert_eq!(lim.snapshot().reserved_p75_mib, 0);
    }

    // --- ADR-0033 rollout step 2: reserve = "max" | "p75" ----------------------

    use crate::config::ReserveSetting;
    use crate::docker::MemEvents;

    /// A skewed class (three runs at 1000, one at 9000, window 4, margin 1.0): a
    /// 9000 MiB cap and a 1000 MiB p75 reservation, on a VM with room to spare.
    fn skewed(reserve: ReserveSetting) -> (Arc<Limiter>, &'static str) {
        let mut c = cfg();
        c.window = 4;
        c.margin = 1.0;
        c.profiling_cap_mib = 16 * 1024;
        c.reserve = reserve;
        let lim = Limiter::new(c, &HashMap::new());
        lim.set_vm_total_for_test(64 * 1024);
        let k = "owner/demo::1::visual";
        for peak in [1000, 1000, 9000, 1000] {
            lim.record_run(k, "visual", &report(peak, 0));
        }
        (lim, k)
    }

    #[tokio::test]
    async fn absent_and_max_debit_the_cap_exactly_as_before() {
        for setting in [ReserveSetting::Unstated, ReserveSetting::Max] {
            let (lim, k) = skewed(setting.clone());
            let res = lim.reservation_for(k, false);
            assert_eq!((res.mib, res.shadow_mib), (9000, 1000));
            let guard = lim.admit(res, |_| {}).await;
            assert_eq!(
                guard.reservation().mib,
                9000,
                "{setting:?}: the label says the cap"
            );
            let v = lim.snapshot();
            assert_eq!(v.reserved_mib, 9000, "{setting:?}");
            assert_eq!((v.reserve.mode, v.reserve.in_force), ("max", "max"));
            assert!(!v.reserve.freeze_armed, "no memory freeze under max");
            // A freeze or a host OOM trips nothing under max.
            assert!(lim.trip_reserve(TripCause::Freeze, now_ms()).is_none());
            assert!(lim.trip_reserve(TripCause::HostOom, now_ms()).is_none());
            lim.observe_memory_for_test(Some(100), now_ms());
            lim.observe_memory_for_test(None, now_ms());
            assert!(lim.take_reserve_events().is_empty());
            assert!(!lim.may_freeze_for_memory(now_ms()));
            drop(guard);
            assert_eq!(lim.snapshot().reserved_mib, 0);
        }
    }

    #[test]
    fn an_unknown_reserve_value_runs_as_max() {
        let (lim, k) = skewed(ReserveSetting::Unknown("p50".into()));
        assert_eq!(lim.reserve_mode(), ReserveMode::Max);
        let res = lim.reservation_for(k, false);
        lim.try_admit(NO_TICKET, res).unwrap();
        assert_eq!(lim.snapshot().reserved_mib, 9000);
        assert_eq!(lim.snapshot().reserve.unknown.as_deref(), Some("p50"));
    }

    #[tokio::test]
    async fn p75_debits_the_shadow_and_the_guard_and_label_carry_it() {
        let (lim, k) = skewed(ReserveSetting::P75);
        let res = lim.reservation_for(k, false);
        // The reservation still carries the cap: the container limit is the cap.
        assert_eq!((res.mib, res.shadow_mib), (9000, 1000));
        let (limits, _) = lim.limits_for(k, false);
        assert_eq!(
            limits.runner.memory_mib, 9000,
            "the container cap is unchanged"
        );
        let guard = lim.admit(res, |_| {}).await;
        assert_eq!(guard.reservation().mib, 1000, "what the label records");
        let v = lim.snapshot();
        assert_eq!(v.reserved_mib, 1000, "Gate 1 debited the p75 reservation");
        assert_eq!((v.reserve.mode, v.reserve.in_force), ("p75", "p75"));
        drop(guard);
        assert_eq!(
            lim.snapshot().reserved_mib,
            0,
            "and gives back what it debited"
        );
    }

    #[test]
    fn p75_admits_what_the_cap_would_refuse() {
        // A 14 GiB budget: two 9000 MiB caps do not fit, two 1000 MiB p75s do.
        for (setting, second_fits) in [(ReserveSetting::Max, false), (ReserveSetting::P75, true)] {
            let (lim, k) = skewed(setting.clone());
            lim.set_vm_total_for_test(2048 + 14 * 1024);
            let res = lim.reservation_for(k, false);
            lim.try_admit(NO_TICKET, res).unwrap();
            assert_eq!(
                lim.try_admit(NO_TICKET, res).is_ok(),
                second_fits,
                "{setting:?}"
            );
        }
    }

    #[test]
    fn a_trip_falls_back_to_the_cap_until_the_cool_off_ends() {
        let (lim, k) = skewed(ReserveSetting::P75);
        let now = now_ms();
        assert!(matches!(
            lim.trip_reserve(TripCause::HostOom, now),
            Some(reserve::Event::Tripped { .. })
        ));
        let res = lim.reservation_for(k, false);
        lim.try_admit(NO_TICKET, res).unwrap();
        assert_eq!(lim.snapshot().reserved_mib, 9000, "cooling off: the cap");
        let v = lim.snapshot().reserve;
        assert_eq!((v.mode, v.in_force, v.cooling), ("p75", "max", true));
        assert_eq!(v.trips_7d, 1);
        assert!(
            lim.reserving_p75(now + reserve::DAY_MS),
            "re-armed after 24 h"
        );
    }

    #[test]
    fn under_p75_the_head_set_aside_holds_the_heads_p75() {
        let (lim, k) = skewed(ReserveSetting::P75);
        lim.set_vm_total_for_test(2048 + 14 * 1024); // budget 14336
        let head = lim.take_ticket(lim.reservation_for(k, false));
        let other = Reservation {
            mib: 12_000,
            shadow_mib: 12_000,
            shadow_p90_mib: 12_000,
            ..Default::default()
        };
        // 12000 + the head's 1000 fits; under max the head would hold 9000.
        assert!(lim.try_admit(NO_TICKET, other).is_ok());
        drop(head);
        let (max, k) = skewed(ReserveSetting::Max);
        max.set_vm_total_for_test(2048 + 14 * 1024);
        let _head = max.take_ticket(max.reservation_for(k, false));
        assert!(matches!(
            max.try_admit(NO_TICKET, other),
            Err(Wait::Memory {
                setaside_mib: 9000,
                ..
            })
        ));
    }

    #[test]
    fn a_failed_probe_after_a_low_reading_trips_the_fallback() {
        let (lim, _) = skewed(ReserveSetting::P75);
        let now = now_ms();
        // cfg(): headroom 1024.
        lim.observe_memory_for_test(Some(1000), now);
        assert!(lim.take_reserve_events().is_empty());
        lim.observe_memory_for_test(None, now + 8_000);
        let events = lim.take_reserve_events();
        assert!(
            matches!(
                events.as_slice(),
                [reserve::Event::Tripped {
                    trip: reserve::Trip {
                        cause: TripCause::Probe,
                        ..
                    },
                    ..
                }]
            ),
            "{events:?}"
        );
        assert!(!lim.reserving_p75(now + 9_000));
        // Through the squeeze the freeze is still possible; once memory is back
        // above headroom + band, the cool-off refuses it.
        assert!(lim.may_freeze_for_memory(now + 9_000));
        lim.observe_memory_for_test(Some(1024 + 512 + 1), now + 16_000);
        assert!(!lim.may_freeze_for_memory(now + 17_000));
        // Every reading reaches the memory freeze.
        let readings = lim.memory_readings();
        assert_eq!(readings.borrow().seq, 3);
        assert_eq!(readings.borrow().available_mib, Some(1537));
    }

    #[test]
    fn a_probe_failing_after_a_low_reading_trips_the_fallback_though_docker_answers() {
        for docker_answers in [true, false] {
            let (lim, _) = skewed(ReserveSetting::P75);
            let now = now_ms();
            lim.observe_probe("example-probe:1", probe_read(1000), now);
            assert!(lim.take_reserve_events().is_empty());
            let failed = probe_failed("cannot allocate memory", docker_answers);
            lim.observe_probe("example-probe:1", failed, now + 8_000);
            assert_eq!(lim.take_reserve_events().len(), 1, "{docker_answers}");
            assert!(!lim.reserving_p75(now + 9_000));
        }
    }

    // §5 — the learner, under "p75" only.

    pub(crate) fn host_killed_runner() -> RunReport {
        RunReport {
            oom_runner: true,
            runner_mem_events: Some(MemEvents {
                oom: 0,
                oom_kill: 1,
            }),
            ..report(5000, 200)
        }
    }

    #[test]
    fn the_learner_bumps_on_a_host_oom_under_max_and_not_under_p75() {
        for (setting, bumped) in [(ReserveSetting::Max, true), (ReserveSetting::P75, false)] {
            let mut c = cfg();
            c.reserve = setting.clone();
            let lim = Limiter::new(c, &HashMap::new());
            let k = "owner/demo::1::e2e";
            for _ in 0..3 {
                lim.record_run(k, "e2e", &report(1000, 100));
            }
            let before = class_view(&lim, k).runner_mib;
            let taught = lim.learn(k, "e2e", &FinishedRun::from(&host_killed_runner()));
            assert_eq!(taught, bumped, "{setting:?}");
            let after = class_view(&lim, k).runner_mib;
            assert_eq!(after > before, bumped, "{setting:?}: {before} -> {after}");
        }
    }

    #[test]
    fn the_state_view_carries_the_reserve_block_additively() {
        let (lim, _) = skewed(ReserveSetting::P75);
        let json = serde_json::to_value(lim.snapshot()).unwrap();
        let r = &json["reserve"];
        for key in [
            "mode",
            "in_force",
            "cooling",
            "squeeze",
            "freeze_armed",
            "trips_7d",
            "last_trip",
            "next_rearm_ms",
            "next_cooloff_ms",
            "trips",
        ] {
            assert!(r.get(key).is_some(), "{key}: {r}");
        }
        assert_eq!(r["mode"], "p75");
    }
}

#[cfg(test)]
mod vm_admission_tests {
    use super::*;
    use crate::machine::{MachineReading, PressureLevel};

    fn cfg() -> AutoLimitConfig {
        AutoLimitConfig {
            reserve_mib: 2048,
            headroom_mib: 1024,
            band_mib: 512,
            profiling_cap_mib: 4096,
            margin: 1.5,
            escalation_frac: 0.5,
            window: 3,
            native_concurrency: 2,
            probe_image: "busybox".to_string(),
            hard_ceiling: HardCeiling::Off,
            cpu: crate::config::CpuConfig::default(),
            reserve: crate::config::ReserveSetting::Unstated,
            priority_repos: Vec::new(),
        }
    }

    fn lim() -> Arc<Limiter> {
        let l = Limiter::new(cfg(), &HashMap::new());
        // An example machine: 32 GiB keeping 16, so the share leaves 16 GiB.
        l.set_machine_share(MachineShare {
            keep_memory_gib: Some(16),
            keep_cpus: Some(2),
        });
        l.set_machine_for_test(
            Some(MachineReading {
                mem_mib: 32 * 1024,
                cpus: 10,
                pressure: Some(PressureLevel::Normal),
                swap_used_mib: Some(0),
                ..MachineReading::default()
            }),
            now_ms(),
        );
        l
    }

    fn red() -> Judgement {
        Judgement::Red("pf is off".to_string())
    }

    fn gate_of(w: Result<VmRun, Wait>) -> &'static str {
        match w {
            Err(w) => w.view().gate.leak(),
            Ok(_) => "admitted",
        }
    }

    #[test]
    fn a_wall_nobody_has_read_admits_no_vm_job() {
        let l = lim();
        assert_eq!(gate_of(l.vm_begin(None)), "wall");
        assert_eq!(l.snapshot().vm.wall, "unread");
    }

    #[test]
    fn a_green_wall_admits_two_macos_vms_and_not_a_third() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        // No Linux VM here: two 8 GiB macOS VMs fill the 16 GiB share exactly.
        let a = l.vm_begin(None).expect("first");
        let _b = l.vm_begin(None).expect("second");
        assert_eq!(gate_of(l.vm_begin(None)), "macos_cap");
        assert_eq!(l.snapshot().vm.macos_running, 2);
        // A finished job gives its slot back.
        drop(a);
        assert_eq!(l.snapshot().vm.macos_running, 1);
        let _c = l.vm_begin(None).expect("slot freed");
    }

    #[test]
    fn the_layout_sets_the_macos_cap_and_what_each_vm_takes() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        // ADR-0051: one macOS VM on this host.
        l.set_vm_layout(crate::config::VmLayout {
            macos_vms: 1,
            ..Default::default()
        });
        let a = l.vm_begin(None).expect("first");
        assert_eq!(gate_of(l.vm_begin(None)), "macos_cap");
        assert_eq!(l.snapshot().vm.macos_cap, 1);
        drop(a);
        // Two at 12 GiB: a 16 GiB share holds one.
        l.set_vm_layout(crate::config::VmLayout {
            macos_vm_mib: 12 * 1024,
            ..Default::default()
        });
        let _b = l.vm_begin(None).expect("one fits");
        assert_eq!(gate_of(l.vm_begin(None)), "vm_memory");
        assert_eq!(l.snapshot().vm.macos_vm_mib, 12 * 1024);
        // None: the class is closed.
        drop(_b);
        l.set_vm_layout(crate::config::VmLayout {
            macos_vms: 0,
            ..Default::default()
        });
        assert_eq!(gate_of(l.vm_begin(None)), "macos_cap");
    }

    /// #21: with no `[macos_vm] memory_mib`, a 32 GiB profile is charged 32 GiB.
    #[test]
    fn a_profile_larger_than_the_layout_is_charged_its_own_size() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        // A 64 GiB share (an 80 GiB machine keeping 16) beside a 16 GiB Linux VM.
        l.set_machine_share(MachineShare {
            keep_memory_gib: Some(16),
            keep_cpus: Some(2),
        });
        l.set_machine_for_test(
            Some(MachineReading {
                mem_mib: 80 * 1024,
                cpus: 10,
                pressure: Some(PressureLevel::Normal),
                swap_used_mib: Some(0),
                ..MachineReading::default()
            }),
            now_ms(),
        );
        l.set_linux_vm_mib(16 * 1024);
        let a = l
            .vm_begin_sized(None, Some(32 * 1024))
            .expect("32 GiB fits beside the Linux VM");
        assert_eq!(l.snapshot().vm.macos_charged_mib, 32 * 1024);
        assert_eq!(l.vm_view().macos_charged_mib, 32 * 1024);
        // 16 + 32 held leaves 16: a second 32 GiB VM is refused on memory ...
        assert_eq!(
            gate_of(l.vm_begin_sized(None, Some(32 * 1024))),
            "vm_memory"
        );
        // ... and a profile at or below the layout's figure is charged exactly it.
        let b = l.vm_begin_sized(None, Some(4 * 1024)).expect("8 GiB fits");
        assert_eq!(l.snapshot().vm.macos_charged_mib, 40 * 1024);
        drop(a);
        assert_eq!(l.snapshot().vm.macos_charged_mib, 8 * 1024);
        drop(b);
        assert_eq!(l.snapshot().vm.macos_charged_mib, 0);
        // No profile (a verification run): the layout's figure.
        let _c = l.vm_begin(None).expect("fits");
        assert_eq!(l.snapshot().vm.macos_charged_mib, 8 * 1024);
    }

    #[test]
    fn an_adopted_vm_is_charged_its_profile_and_released_on_drop() {
        let l = lim();
        let known = l.vm_adopt_sized(Some(32 * 1024));
        assert_eq!(l.snapshot().vm.macos_charged_mib, 32 * 1024);
        let unknown = l.vm_adopt_sized(None);
        assert_eq!(l.snapshot().vm.macos_charged_mib, 40 * 1024);
        drop(known);
        assert_eq!(l.snapshot().vm.macos_charged_mib, 8 * 1024);
        drop(unknown);
        assert_eq!(l.snapshot().vm.macos_charged_mib, 0);
    }

    #[test]
    fn an_adopted_vm_counts_against_the_cap_whatever_the_gates_say() {
        let l = lim();
        // The wall is unread, which would refuse an admission: an adoption is not one.
        let adopted = l.vm_adopt();
        assert_eq!(l.snapshot().vm.macos_running, 1);
        l.observe_wall(Judgement::Green);
        let _b = l.vm_begin(None).expect("one more fits");
        assert_eq!(gate_of(l.vm_begin(None)), "macos_cap");
        drop(adopted);
        assert_eq!(l.snapshot().vm.macos_running, 1);
    }

    #[test]
    fn a_held_vm_counts_against_the_cap_though_no_job_runs_in_it() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        // One VM adoption holds (stopping, unmanaged or pre-instance): it is no
        // running job, but Apple's licence counts it.
        let a = l.vm_begin_reading(|| 1, None).expect("one slot is left");
        assert_eq!(l.snapshot().vm.macos_running, 1);
        assert_eq!(gate_of(l.vm_begin_reading(|| 1, None)), "macos_cap");
        // The held VM stopped: its slot is back.
        let _b = l.vm_begin_reading(|| 0, None).expect("the hold is gone");
        drop(a);
    }

    #[test]
    fn a_vm_moving_from_running_to_quarantined_is_never_counted_in_neither() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = lim();
        l.observe_wall(Judgement::Green);
        let quarantined = AtomicUsize::new(0);
        let a = l.vm_begin(None).expect("first");
        let _b = l.vm_begin(None).expect("second");
        // The job's stop is unconfirmed: quarantined first, its run drops after.
        quarantined.store(1, Ordering::SeqCst);
        drop(a);
        // The count is read with the limiter's lock held, so it cannot predate
        // the drop it is combined with.
        let read_under_lock = || {
            assert!(l.inner.try_lock().is_err(), "read outside `inner`");
            quarantined.load(Ordering::SeqCst)
        };
        assert_eq!(
            gate_of(l.vm_begin_reading(read_under_lock, None)),
            "macos_cap",
            "one running and one quarantined fill the cap of two"
        );
        assert_eq!(l.snapshot().vm.macos_running, 1);
    }

    #[test]
    fn the_vm_view_counts_held_vms_as_admission_does() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = lim();
        l.observe_wall(Judgement::Green);
        let _a = l.vm_begin(None).expect("first");
        let held = AtomicUsize::new(1);
        let read_under_lock = || {
            assert!(l.inner.try_lock().is_err(), "read outside `inner`");
            held.load(Ordering::SeqCst)
        };
        let view = l.vm_view_reading(read_under_lock);
        assert_eq!(view.refusal.map(|w| w.gate), Some("macos_cap".into()));
        held.store(0, Ordering::SeqCst);
        assert!(l
            .vm_view_reading(|| held.load(Ordering::SeqCst))
            .refusal
            .is_none());
    }

    #[test]
    fn two_held_vms_leave_no_macos_slot() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        l.set_linux_vm_mib(8 * 1024);
        assert_eq!(gate_of(l.vm_begin_reading(|| 2, None)), "macos_cap");
    }

    #[test]
    fn the_linux_vm_leaves_the_share_less_for_macos() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        // 16 GiB share, Linux VM at 8 GiB: one 8 GiB macOS VM fits, a second does not.
        l.set_linux_vm_mib(8 * 1024);
        let _a = l.vm_begin(None).expect("first");
        assert_eq!(gate_of(l.vm_begin(None)), "vm_memory");
    }

    /// #81: a lowered key does not free the share while the VM runs larger. The
    /// share leaves 16 GiB, the key says 4, the running VM reads 12: a macOS VM
    /// of 8 GiB is refused (12 + 8 > 16), though 4 + 8 would fit.
    #[test]
    fn a_lowered_linux_vm_size_is_charged_at_the_size_the_vm_runs_at() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        l.set_linux_vm_mib(4 * 1024);
        l.mem_total_mib.store(12 * 1024, Ordering::SeqCst);
        let view = l.snapshot().vm;
        assert_eq!(view.linux_vm_mib, 12 * 1024);
        assert!(view.refusal.is_some_and(|r| r.gate == "vm_memory"));
        assert_eq!(gate_of(l.vm_begin(None)), "vm_memory");
    }

    /// #81: a raised key charges the configured size; an unread `MemTotal`
    /// charges the configured size; no held VM charges nothing.
    #[test]
    fn the_linux_vm_charge_follows_the_configured_size_when_it_is_larger_or_unread() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        l.set_linux_vm_mib(12 * 1024);
        l.mem_total_mib.store(4 * 1024, Ordering::SeqCst);
        assert_eq!(l.snapshot().vm.linux_vm_mib, 12 * 1024);
        assert_eq!(gate_of(l.vm_begin(None)), "vm_memory");
        l.mem_total_mib.store(0, Ordering::SeqCst);
        assert_eq!(l.snapshot().vm.linux_vm_mib, 12 * 1024);
        l.set_linux_vm_mib(0);
        l.mem_total_mib.store(12 * 1024, Ordering::SeqCst);
        assert_eq!(l.snapshot().vm.linux_vm_mib, 0);
        assert!(l.vm_begin(None).is_ok());
    }

    /// #81: the Linux VM's `/api/state` row shows the figure the share charges.
    #[test]
    fn the_linux_vm_row_shows_the_charged_memory() {
        let l = lim();
        l.set_linux_vm_size(6, 4096);
        l.set_linux_vm_mib(4096);
        l.mem_total_mib.store(12 * 1024, Ordering::SeqCst);
        l.observe_vms(&[vm_record(VmKind::Linux, 0, "linux-engine", 1_761_700_000)]);
        let v = l.snapshot().vm;
        assert_eq!(v.vms[0].memory_mib, Some(12 * 1024));
        assert_eq!(
            v.vms[0].memory_mib,
            Some(u32::try_from(v.linux_vm_mib).unwrap())
        );
    }

    #[test]
    fn an_undeclared_share_admits_no_vm() {
        let l = Limiter::new(cfg(), &HashMap::new());
        l.observe_wall(Judgement::Green);
        assert_eq!(gate_of(l.vm_begin(None)), "share");
    }

    /// The poller's path end to end: the verdict file the root checker wrote,
    /// judged by the reader, gates admission.
    #[test]
    fn the_verdict_file_as_read_opens_and_closes_vm_admission() {
        use crate::wall::reader::tests::{evidence, green_at, NOW};
        use crate::wall::reader::{judge_reading, MAX_AGE_SECS};
        let l = lim();
        l.observe_wall(judge_reading(Ok(evidence(&green_at(NOW))), NOW).judgement);
        let running = l.vm_begin(None).expect("a fresh green file admits");
        let mut red = green_at(NOW);
        red.state = crate::wall::report::State::Red;
        let mut old = green_at(NOW);
        old.rules_version = 0;
        for (what, reading) in [
            ("red", judge_reading(Ok(evidence(&red)), NOW)),
            ("out of date", judge_reading(Ok(evidence(&old)), NOW)),
            (
                "stale",
                judge_reading(Ok(evidence(&green_at(NOW - MAX_AGE_SECS - 1))), NOW),
            ),
            ("unreadable", judge_reading(Err("ENOENT".into()), NOW)),
        ] {
            l.observe_wall(reading.judgement);
            assert_eq!(gate_of(l.vm_begin(None)), "wall", "{what}");
        }
        drop(running);
    }

    struct Probes(std::sync::Mutex<Vec<Result<(), admit::ProbeFailure>>>);

    impl crate::vm::session::Handshake for Probes {
        async fn reach(&self) -> Result<(), admit::ProbeFailure> {
            self.0.lock().unwrap().remove(0)
        }
    }

    /// Who is logged in, as the console users list would say.
    struct Seen(admit::Presence);

    impl crate::vm::session::SessionPresence for Seen {
        async fn presence(&self) -> admit::Presence {
            self.0.clone()
        }
    }

    const NOBODY: Seen = Seen(admit::Presence::Absent);

    fn other(why: &str) -> Result<(), admit::ProbeFailure> {
        Err(admit::ProbeFailure::Other(why.into()))
    }

    /// ADR-0051's "no VM session" gate: absent until the record's session
    /// account turns it on, closed until a probe answers, and fed by each
    /// probe after, ahead of the class cap and behind the wall.
    #[tokio::test]
    async fn no_vm_session_refuses_macos_jobs_until_its_supervisor_answers() {
        use crate::vm::session::probe_once;
        let l = lim();
        l.observe_wall(Judgement::Green);
        let probes = Probes(std::sync::Mutex::new(vec![
            other("ignored"),
            other("the supervisor's socket is not there"),
            Ok(()),
            other("connection refused"),
        ]));
        // No session account recorded: no gate, and a probe changes nothing.
        probe_once(&probes, &NOBODY, 600, &l).await;
        assert_eq!(l.snapshot().vm.session, "not_required");
        let a = l
            .vm_begin(None)
            .expect("ungated, as before ADR-0051's session");
        drop(a);

        l.require_vm_session(SessionMode::Unlock);
        assert_eq!(
            gate_of(l.vm_begin(None)),
            "vm_session",
            "closed until probed"
        );
        let view = l.snapshot().vm;
        assert_eq!(view.session, "unprobed");
        assert_eq!(
            view.refusal.map(|r| r.detail),
            Some(
                "no macOS VM session: unlock the disk as _faber_mac after a reboot, at the \
                 FileVault screen"
                    .to_string()
            )
        );

        probe_once(&probes, &NOBODY, 600, &l).await;
        assert_eq!(gate_of(l.vm_begin(None)), "vm_session");
        let view = l.snapshot().vm;
        assert_eq!(view.session, "down");
        assert!(view
            .session_detail
            .unwrap()
            .ends_with("the supervisor's socket is not there"));

        probe_once(&probes, &NOBODY, 600, &l).await;
        assert_eq!(l.snapshot().vm.session, "up");
        let a = l.vm_begin(None).expect("the session answers");

        // Down again: the running job keeps its slot, new ones wait, and the
        // words still name the mode.
        probe_once(&probes, &NOBODY, 600, &l).await;
        assert_eq!(gate_of(l.vm_begin(None)), "vm_session");
        assert_eq!(l.snapshot().vm.macos_running, 1);
        assert!(l
            .snapshot()
            .vm
            .session_detail
            .unwrap()
            .starts_with("unlock the disk as _faber_mac"));
        drop(a);

        // The wall is still checked first.
        l.observe_wall(red());
        assert_eq!(gate_of(l.vm_begin(None)), "wall");
    }

    /// #95: the session account is logged in and its supervisor's agent is
    /// gone. Refused under the same gate, said as the agent's fault with the
    /// command that brings it back, never the reboot mode's "unlock the disk";
    /// and open again at the first probe that answers.
    #[tokio::test]
    async fn a_logged_in_session_with_its_agent_down_says_so() {
        use crate::vm::session::probe_once;
        let l = lim();
        l.observe_wall(Judgement::Green);
        l.require_vm_session(SessionMode::Unlock);
        let probes = Probes(std::sync::Mutex::new(vec![
            Err(admit::ProbeFailure::NoSocket),
            Err(admit::ProbeFailure::NoSocket),
            Ok(()),
        ]));
        let logged_in = Seen(admit::Presence::LoggedIn);

        probe_once(&probes, &logged_in, 600, &l).await;
        assert_eq!(gate_of(l.vm_begin(None)), "vm_session");
        let view = l.snapshot().vm;
        assert_eq!(view.session, "agent_down");
        let detail = view.session_detail.unwrap();
        assert!(detail.contains("launchctl bootstrap gui/600 "), "{detail}");
        assert!(detail.contains("unsupervised"), "{detail}");
        assert!(!detail.contains("unlock the disk"), "{detail}");
        assert_eq!(view.refusal.map(|r| r.detail), Some(detail));

        // The same failure with nobody logged in is the reboot mode's.
        probe_once(&probes, &NOBODY, 600, &l).await;
        let view = l.snapshot().vm;
        assert_eq!(view.session, "down");
        assert!(view
            .session_detail
            .unwrap()
            .starts_with("unlock the disk as _faber_mac"));

        probe_once(&probes, &logged_in, 600, &l).await;
        assert_eq!(l.snapshot().vm.session, "up");
        drop(l.vm_begin(None).expect("the agent is back"));
    }

    /// The record names a session account this host lacks (a setup run that
    /// stopped after writing the record, or a removed account): faber neither
    /// connects nor says "log in", it says to re-run setup; once the account is
    /// there the handshake decides again. The only test that drives the
    /// process-wide account flag.
    #[tokio::test]
    async fn a_missing_session_account_says_re_run_setup_and_is_never_reached() {
        use crate::vm::session::{account_check, account_trusted, probe_checked};
        let l = lim();
        l.observe_wall(Judgement::Green);
        l.require_vm_session(SessionMode::Manual);
        let probes = Probes(std::sync::Mutex::new(vec![Ok(())]));

        probe_checked(&probes, &NOBODY, 600, account_check(600, None), &l).await;
        assert!(!account_trusted());
        assert_eq!(
            probes.0.lock().unwrap().len(),
            1,
            "no handshake to that uid"
        );
        assert_eq!(gate_of(l.vm_begin(None)), "vm_session");
        let view = l.snapshot().vm;
        assert_eq!(view.session, "no_account");
        let detail = view.refusal.unwrap().detail;
        assert!(detail.contains("no such account"), "{detail}");
        assert!(detail.ends_with("re-run `sudo faber setup`"), "{detail}");
        assert!(!detail.contains("log _faber_mac in"), "{detail}");

        // A uid the account no longer holds is refused the same way.
        probe_checked(&probes, &NOBODY, 600, account_check(600, Some(601)), &l).await;
        assert_eq!(l.snapshot().vm.session, "no_account");

        // The account is there: the handshake decides.
        probe_checked(&probes, &NOBODY, 600, account_check(600, Some(600)), &l).await;
        assert!(account_trusted());
        assert_eq!(l.snapshot().vm.session, "up");
        assert!(l.vm_begin(None).is_ok());
    }

    #[test]
    fn a_red_or_out_of_date_wall_stops_new_vms_and_running_ones_keep_their_slot() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        let running = l.vm_begin(None).expect("admitted while green");
        l.observe_wall(red());
        assert_eq!(gate_of(l.vm_begin(None)), "wall");
        assert_eq!(l.snapshot().vm.wall, "red");
        assert_eq!(l.snapshot().vm.macos_running, 1, "the running job finishes");
        l.observe_wall(Judgement::OutOfDate {
            installed: 1,
            wanted: 2,
        });
        assert_eq!(gate_of(l.vm_begin(None)), "wall");
        let view = l.snapshot().vm;
        assert_eq!(view.wall, "out_of_date");
        assert_eq!(view.refusal.map(|r| r.gate), Some("wall".to_string()));
        l.observe_wall(Judgement::Green);
        assert!(l.snapshot().vm.refusal.is_none());
        drop(running);
    }

    #[test]
    fn state_shows_the_supervisors_vms_and_the_image_standing() {
        let l = lim();
        let v = l.snapshot().vm;
        assert!(v.vms.is_empty());
        assert_eq!(v.images, ImagesView::default());
        l.observe_vms(&[VmRecord {
            slot: 1.try_into().unwrap(),
            kind: VmKind::Macos,
            claim: "c1".to_string().try_into().unwrap(),
            state: VmState::ProbeSent,
            stop_reason: None,
            agent_violation: None,
            failed: None,
            started_unix: 1.try_into().unwrap(),
            disk_bytes: None,
            disk_allocated_bytes: None,
        }]);
        l.observe_linux_image(ImageStanding::OutOfDate);
        l.observe_golden("xcode-27.0", Standing::Verified);
        let json = serde_json::to_value(l.snapshot().vm).unwrap();
        assert_eq!(json["vms"][0]["state"], "probe_sent");
        assert_eq!(json["vms"][0]["kind"], "macos");
        assert_eq!(json["images"]["linux"], "out_of_date");
        assert_eq!(json["images"]["macos"], "verified");
        assert_eq!(json["golden"][0]["image"], "xcode-27.0");
        assert_eq!(json["golden"][0]["standing"], "verified");
        assert!(json["golden"][0]["detail"].is_null());

        // Each image is judged by its own owner: neither setter touches the other.
        l.observe_linux_image(ImageStanding::Current);
        let images = l.snapshot().vm.images;
        assert_eq!(images.linux, ImageStanding::Current);
        assert_eq!(images.macos, Summary::Verified);
        // #268: the worst golden image is what `vm.images.macos` shows.
        l.observe_golden(
            "xcode-26.4",
            Standing::Failed {
                failed: vec![crate::vm::verify::Failure::Guest(
                    crate::vm::proto::Check::Filevault,
                )],
                why: None,
            },
        );
        let json = serde_json::to_value(l.snapshot().vm).unwrap();
        assert_eq!(json["images"]["macos"], "failed:filevault");
        assert_eq!(json["images"]["linux"], "current");
    }

    fn vm_record(kind: VmKind, slot: u8, claim: &str, started: u64) -> VmRecord {
        VmRecord {
            slot: slot.try_into().unwrap(),
            kind,
            claim: claim.to_string().try_into().unwrap(),
            state: VmState::InService,
            stop_reason: None,
            agent_violation: None,
            failed: None,
            started_unix: started.try_into().unwrap(),
            disk_bytes: None,
            disk_allocated_bytes: None,
        }
    }

    fn macos_job(claim: &str, job_name: Option<&str>) -> VmJobFacts {
        VmJobFacts {
            claim: claim.to_string(),
            cpus: 4,
            memory_mib: 8192,
            repo: "owner/demo".to_string(),
            job_name: job_name.map(str::to_string),
        }
    }

    /// popover/vms/anatomy.md O1: the Linux VM's row carries the engine's size and
    /// no job, and `listed_age_s` is null until a list answers.
    #[test]
    fn the_linux_vm_row_carries_the_engine_size_and_no_job() {
        let l = lim();
        assert_eq!(l.snapshot().vm.listed_age_s, None);
        l.set_linux_vm_size(6, 12288);
        l.observe_vms(&[vm_record(VmKind::Linux, 0, "linux-engine", 1_761_700_000)]);
        let v = l.snapshot().vm;
        assert!(v.listed_age_s.is_some_and(|a| a < 5));
        let json = serde_json::to_value(&v.vms[0]).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "kind": "linux", "slot": 0, "state": "in_service", "stop_reason": null,
                "started_unix": 1_761_700_000u64, "cpus": 6, "memory_mib": 12288,
                "job": null
            })
        );
    }

    /// A macOS row joined from its in-flight claim gets the profile's size and the
    /// job; an unmatched claim stays null.
    #[test]
    fn a_macos_row_is_joined_from_its_in_flight_claim() {
        let l = lim();
        l.observe_vms(&[
            vm_record(VmKind::Macos, 1, "42-1761700000-abcd", 1_761_700_100),
            vm_record(VmKind::Macos, 2, "43-1761700001-abcd", 1_761_700_101),
        ]);
        let mut vms = l.snapshot().vm.vms;
        join_vm_jobs(
            &mut vms,
            &[macos_job("42-1761700000-abcd", Some("release"))],
        );
        assert_eq!(
            serde_json::to_value(&vms[0]).unwrap(),
            serde_json::json!({
                "kind": "macos", "slot": 1, "state": "in_service", "stop_reason": null,
                "started_unix": 1_761_700_100u64, "cpus": 4, "memory_mib": 8192,
                "job": { "repo": "owner/demo", "job_name": "release" }
            })
        );
        let unmatched = serde_json::to_value(&vms[1]).unwrap();
        assert!(unmatched["cpus"].is_null() && unmatched["memory_mib"].is_null());
        assert!(unmatched["job"].is_null());
    }

    /// A fork or untrusted-actor job reaches the row with no job name.
    #[test]
    fn a_macos_row_for_a_fork_job_names_the_repo_only() {
        let l = lim();
        l.observe_vms(&[vm_record(VmKind::Macos, 1, "42-1-abcd", 1)]);
        let mut vms = l.snapshot().vm.vms;
        join_vm_jobs(&mut vms, &[macos_job("42-1-abcd", None)]);
        let json = serde_json::to_value(&vms[0]).unwrap();
        assert_eq!(json["job"]["repo"], "owner/demo");
        assert!(json["job"]["job_name"].is_null());
    }

    /// A live Linux list must not hide a dead macOS supervisor: the age is the
    /// oldest kind's.
    #[test]
    fn listed_age_is_that_of_the_stalest_kind() {
        let l = lim();
        l.observe_vms_of(VmKind::Macos, &[]);
        l.inner
            .lock()
            .unwrap()
            .vm
            .listed_at_ms
            .insert(VmKind::Macos, now_ms() - 60_000);
        l.observe_vms_of(VmKind::Linux, &[]);
        assert!(l.snapshot().vm.listed_age_s.unwrap() >= 60);
    }

    /// Two supervisors, one list each: a list of one kind never clears the other's.
    #[test]
    fn a_list_of_one_kind_leaves_the_other_kinds_rows() {
        let l = lim();
        l.observe_vms_of(
            VmKind::Linux,
            &[vm_record(VmKind::Linux, 0, "linux-engine", 1)],
        );
        l.observe_vms_of(
            VmKind::Macos,
            &[vm_record(VmKind::Macos, 1, "42-1-abcd", 1)],
        );
        assert_eq!(l.snapshot().vm.vms.len(), 2);
        l.observe_vms_of(VmKind::Macos, &[]);
        let vms = l.snapshot().vm.vms;
        assert_eq!(vms.len(), 1);
        assert_eq!(vms[0].kind, VmKind::Linux);
    }

    /// ADR-0049 §7: no macOS job starts on an image that is not verified, once
    /// the gate is required; a verification run (no image) is not held by it,
    /// and the refusal names the check and the fix.
    #[test]
    fn an_unverified_golden_image_admits_no_macos_job() {
        use crate::vm::verify::{Failure, Why};
        let l = lim();
        l.set_vm_total_for_test(30 * 1024);
        l.observe_wall(Judgement::Green);
        // Not required: nothing is gated, as before.
        assert!(l.vm_begin(Some("img")).is_ok());
        l.require_verified_images();
        let refusal = |l: &Arc<Limiter>| match l.vm_begin(Some("img")) {
            Err(Wait::Vm(r)) => r.describe(),
            Err(other) => panic!("refused by something else: {other:?}"),
            Ok(_) => panic!("admitted"),
        };
        // Never judged: unknown, refused.
        assert_eq!(refusal(&l).0, "golden_image");
        assert!(refusal(&l).1.contains("has not been judged"));
        // A verification run takes a place regardless.
        let held = l
            .vm_begin(None)
            .expect("a verification is not gated on its own image");
        drop(held);
        l.observe_golden("img", Standing::Verifying);
        assert!(
            refusal(&l).1.contains("is being verified"),
            "{}",
            refusal(&l).1
        );
        l.observe_golden(
            "img",
            Standing::Unverified(Why::HostChanged {
                was: "26A434".into(),
                now: "26B12".into(),
            }),
        );
        let (_, text) = refusal(&l);
        assert!(text.contains("26A434 to 26B12"), "{text}");
        assert!(text.contains("faber golden verify img"), "{text}");
        l.observe_golden(
            "img",
            Standing::Failed {
                failed: vec![Failure::Guest(crate::vm::proto::Check::AppleId)],
                why: None,
            },
        );
        let (gate, text) = refusal(&l);
        assert_eq!(gate, "golden_image");
        assert!(text.contains("(apple_id)"));
        assert!(text.contains("Apple ID is signed in"));
        assert!(text.contains("`faber golden prepare <new bundle dir> --from img`"));
        // Another image's pass does not open this one.
        l.observe_golden("other", Standing::Verified);
        assert!(l.vm_begin(Some("img")).is_err());
        l.observe_golden("img", Standing::Verified);
        assert!(l.vm_begin(Some("img")).is_ok());
    }

    /// ADR-0049 §7: admission re-checks a verified image's identity every time, so
    /// an image changed since its pass is refused at once, not at the next pass.
    #[test]
    fn a_verified_image_changed_on_disk_is_refused_at_once() {
        use crate::vm::verify::{hash_image, Identity};
        let dir = std::env::temp_dir().join(format!("faber-golden-pin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in crate::setup::vm_images::GOLDEN_FILES {
            std::fs::write(dir.join(f), f.as_bytes()).unwrap();
        }
        let l = lim();
        l.set_vm_total_for_test(30 * 1024);
        l.observe_wall(Judgement::Green);
        l.require_verified_images();
        let mut cache = std::collections::BTreeMap::new();
        let files = hash_image(&dir, &mut cache).unwrap();
        // Pinned to the identity on disk and the host's build, as a pass pins it.
        let build = Identity::now(&dir)
            .map(|i| i.macos_build)
            .unwrap_or_default();
        let pinned = Identity::of_cache(&cache, &files, &build).unwrap();
        l.observe_golden("img", Standing::Verified);
        l.pin_golden("img", dir.clone(), pinned);
        let ok = l.vm_begin(Some("img"));
        if crate::vm::verify::host_build_now().is_ok() {
            assert!(ok.is_ok(), "unchanged: admitted");
        }
        drop(ok);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.join("disk"), b"a rebuilt disk").unwrap();
        match l.vm_begin(Some("img")) {
            Err(Wait::Vm(r)) => {
                let (gate, text) = r.describe();
                assert_eq!(gate, "golden_image");
                assert!(
                    text.contains("changed since it was verified")
                        || text.contains("cannot be judged"),
                    "{text}"
                );
            }
            other => panic!("admitted a changed image: {:?}", other.is_ok()),
        }
        assert!(!l.golden("img").admits(), "and the view says so");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_green_wall_nobody_refreshes_goes_red_and_stops_vm_and_docker_admission() {
        let l = lim();
        l.set_vm_total_for_test(30 * 1024);
        l.set_wall_required(true);
        l.observe_wall(Judgement::Green);
        assert!(l.vm_begin(None).is_ok());
        // The poller dies: the verdict is a minute and a second old.
        l.inner.lock().unwrap().vm.wall_at_ms = now_ms() - admit::WALL_MAX_AGE_MS - 1_000;
        assert_eq!(gate_of(l.vm_begin(None)), "wall");
        assert_eq!(l.snapshot().vm.wall, "red");
        assert_eq!(
            l.try_admit(NO_TICKET, 100).map_err(|w| w.view().gate),
            Err("wall".to_string())
        );
        l.observe_wall(Judgement::Green);
        assert!(l.vm_begin(None).is_ok());
    }

    #[test]
    fn the_disk_floor_gates_a_vm_job_and_its_charge_is_given_back() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        l.set_disk_admission(DiskAdmission::Floor(10));
        // 18 GiB free: a 10 GiB charge on top leaves 8, under the 10 GiB floor.
        l.set_disk_free_for_test(Some(18 * 1024), now_ms());
        assert_eq!(gate_of(l.vm_begin(None)), "disk");
        l.set_disk_free_for_test(Some(21 * 1024), now_ms());
        let a = l.vm_begin(None).expect("room for one");
        // The first job's charge is held: the second would not fit.
        assert_eq!(gate_of(l.vm_begin(None)), "disk");
        drop(a);
        let _b = l.vm_begin(None).expect("charge returned with the job");
    }

    #[test]
    fn a_grow_hold_parks_docker_jobs_with_its_reason_and_leaves_vm_jobs_alone() {
        // ADR-0061 §3: the drain before a grow restart holds Docker claims only.
        let l = lim();
        l.observe_wall(Judgement::Green);
        l.set_grow_hold(true);
        assert_eq!(
            l.try_admit(NO_TICKET, 100),
            Err(Wait::Held {
                reason: crate::vm::grow::HOLD_REASON.to_string()
            })
        );
        assert!(l.vm_begin(None).is_ok(), "macOS VM jobs are not affected");
        l.set_grow_hold(false);
        assert!(!matches!(
            l.try_admit(NO_TICKET, 100),
            Err(Wait::Held { .. })
        ));
    }

    #[test]
    fn a_hold_a_pause_and_machine_pressure_stop_a_vm_job_too() {
        let l = lim();
        l.observe_wall(Judgement::Green);
        l.hold("resize".to_string(), 1);
        assert!(matches!(l.vm_begin(None), Err(Wait::Held { .. })));
        l.release_hold();
        l.pause(Pause::Operator);
        assert!(matches!(l.vm_begin(None), Err(Wait::Paused { .. })));
        l.resume(Pause::Operator);
        l.set_machine_for_test(
            Some(MachineReading {
                mem_mib: 32 * 1024,
                cpus: 10,
                pressure: Some(PressureLevel::Critical),
                swap_used_mib: Some(0),
                ..MachineReading::default()
            }),
            now_ms(),
        );
        // The floor of one job in total: the first runs, the second parks.
        let _a = l.vm_begin(None).expect("floor of one");
        assert!(matches!(l.vm_begin(None), Err(Wait::Machine(_))));
    }

    #[test]
    fn a_macos_vm_job_still_parks_while_a_light_extra_runs() {
        // ADR-0021, amendment of 2026-11-28: extras are Docker-only, and a VM
        // still needs nothing running, extras included.
        let l = lim();
        l.observe_wall(Judgement::Green);
        l.set_vm_total_for_test(1 << 20);
        l.set_light_extras(true);
        l.set_machine_for_test(
            Some(MachineReading {
                mem_mib: 32 * 1024,
                cpus: 10,
                pressure: Some(PressureLevel::Critical),
                swap_used_mib: Some(0),
                ..MachineReading::default()
            }),
            now_ms(),
        );
        let heavy = l.try_admit_guard(8 * 1024).expect("the floor");
        let _extra = l.try_admit_guard(512).expect("an extra");
        let parked = |w| matches!(w, Err(Wait::Machine(_) | Wait::MachineVm { .. }));
        assert!(parked(l.vm_begin(None)));
        drop(heavy);
        assert!(parked(l.vm_begin(None)));
    }

    #[test]
    fn docker_admission_ignores_the_wall_until_it_is_required() {
        let l = Limiter::new(cfg(), &HashMap::new());
        l.set_vm_total_for_test(30 * 1024);
        // Unread wall, not required: Docker admits as before.
        assert_eq!(l.try_admit(NO_TICKET, 100), Ok(()));
        l.set_wall_required(true);
        assert_eq!(
            l.try_admit(NO_TICKET, 100).map_err(|w| w.view().gate),
            Err("wall".to_string())
        );
        l.observe_wall(Judgement::Green);
        assert_eq!(l.try_admit(NO_TICKET, 100), Ok(()));
        l.observe_wall(red());
        assert!(l.try_admit(NO_TICKET, 100).is_err());
    }
}
