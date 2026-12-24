---
title: The Linux VM gives idle memory back through its balloon
type: adr
status: proposed
date: 2026-11-29
owner: rejifald
---

# ADR-0069: The Linux VM gives idle memory back through its balloon

## Status

proposed (2026-11-29), for
[rejifald/faber#38](https://github.com/rejifald/faber/issues/38). Nothing is decided. The
owner chooses among the options in *Decisions for the owner*; the rest of this ADR is the
design those choices plug into, and it is open to change with them.

Every statement below about faber's code was checked against `main` at
`21fcc2a6ebeeeb6e5e9eaacc9a8e3481cada3356`.

It qualifies the finding in
[ADR-0065](0065-the-share-follows-the-machine-s-own-use.md) (*Context*, "The balloon does
not return memory", and *Alternatives*, "Drive the balloon"), and proposes the rule that
ADR-0065 §3 names but leaves unspecified, returning idle memory. It builds on
[ADR-0021](0021-the-machine-share-is-declared-not-left-over.md) and
[ADR-0026](0026-job-code-runs-only-inside-vms-faber-owns.md). Like ADR-0065, it is a
proposal, and either can be accepted without the other (§6).

## Context

The Linux VM costs the Mac its full size for as long as it runs. ADR-0021 (*Why admission
alone cannot give memory back*) found why: once the guest touches a page, the page counts
against the VM's process, and Linux page cache touches every page. On a builder host this
is the memory pressure that holds CI at ADR-0021's one-job floor: the idle VM's memory sits
compressed or swapped on the Mac, and when admission opens, the Mac pages it back in and the
pressure level returns to `warn` within minutes (the first comment on #38, 2026-11-28).

ADR-0021 named a balloon that faber drives as the way out, and set it aside only because
Docker Desktop's VM was not faber's. Since ADR-0026 it is:

- The launcher gives every VM one traditional virtio balloon
  (`launcher/Sources/Machine.swift`, `baseConfiguration`), and the wall refuses a
  configuration without exactly one (`launcher/Sources/Wall.swift`).
- Nothing sets its target. No code calls `targetVirtualMachineMemorySize`, and the
  supervisor and child protocols have no request for it (`docs/vm-supervisor-protocol.md`,
  protocol 5; `launcher/Sources/Proto.swift`, child protocols 1 and 2).
- The Linux VM boots through EFI from its own disk (`linuxConfiguration`,
  `VZEFIBootLoader`). faber passes no kernel command line, and nothing in the guest files
  under `launcher/linux/` sets one, so the guest runs Debian's defaults.

ADR-0065 measured the balloon and rejected it: inflating it did not lower the VM process's
footprint. That reading holds for the moment it stopped at. A second test shows what
happens after that moment.

### What the second test measured

Posted on #38 on 2026-11-29
([comment](https://github.com/rejifald/faber/issues/38#issuecomment-7253760817)). The
harness was ADR-0065's: a 4 GiB, 2-vCPU VM with the launcher's balloon device, booting the
pinned Debian image, on macOS 27. In each run the guest read about 3 GiB of incompressible
data into its page cache, the case was applied, and a helper process made the Mac page the
VM out. The VM's share of the compressor was read as the drop in
`vm.compressor_bytes_used` when the VM stopped, since system-wide figures move by more than
a 4 GiB VM on a busy Mac. All values are rounded medians of two or three runs.

**What the balloon releases.**

| | balloon left alone | balloon target 1 GiB |
|---|---|---|
| compressor bytes the VM held | about 3 GiB | about 0.75 GiB |
| what that was | the page cache | the page cache the guest kept, about 0.7 GiB |

The balloon's own 3 GiB cost the compressor nothing in any run. Swap in use did not move at
any stop.

**In which order.** What the footprint does depends on whether the balloon fills before or
after the Mac has paged the VM out.

| the balloon filled | paged back in as it filled | compressor bytes released | footprint afterwards |
|---|---|---|---|
| while the VM was still resident | nothing | none (nothing was compressed yet) | the full 4 GiB until macOS reclaims, then about 1.6 GiB |
| after the Mac had paged the VM out | up to about 3 GiB | up to about 2.5 GiB | the full 4 GiB, and it stays |
| after paging out, guest with `init_on_alloc=0` | nothing | about 2.5 GiB | about 1 GiB, at once |

- **Resident pages are dropped at reclaim.** As the balloon fills, the kernel's count of
  reusable pages (`vm.page_reusable_count`) rises by the balloon's size. The footprint stays
  until macOS reclaims those pages, then falls, with no rise in compressor bytes. ADR-0065's
  harness never made the Mac reclaim, which is why its table showed a flat footprint.
- **Paged-out memory comes back first.** Debian's kernel zeroes each page as it allocates
  it (`init_on_alloc`, on by default), and the balloon driver allocates every page it gives
  the host. Filling the balloon over paged-out memory therefore pages all of it back in, to
  overwrite it with zeros. The old contents leave the compressor then, which is where the
  relief comes from, and the zero pages go back as zero pages: no compressor bytes, but the
  footprint stays full.
- **`init_on_alloc=0` removes the page-in.** The guest then hands pages over without
  touching them. The balloon filled in the same two to four seconds, nothing was paged in,
  and the footprint fell from about 3.4 to about 1 GiB with no reclaim needed. In one of the
  two runs the Mac's pressure level fell from `warn` to `normal` as the balloon filled. The
  price is a hardening default: kernel allocations are no longer zeroed (pages given to user
  space still are).
- **The page-size mismatch cost little.** Nearly all of the balloon was marked reusable as
  whole 16 KiB host pages, though the guest hands over 4 KiB pages.
- **`init_on_free=1` alone is not a substitute.** Freed pages went in as zero pages, and the
  whole VM took about 0.1 GiB of compressor bytes. But the footprint was the full VM from
  boot, because the guest zeroes all of its free memory at startup, and it never fell. A
  zero page also still counts in `vm.compressor_segment_pages_compressed`, which has its own
  limit.

**Limits of that test.** One Mac, one macOS version, a 4 GiB VM, two or three runs a case.
The data was incompressible on purpose, the worst case per GiB of cache. The balloon was
never deflated, and nothing ran in the guest but the fill. The *Validation* table lists
what is still unmeasured.

### What an inflated balloon looks like to faber's gates

A traditional balloon takes pages from the guest without shrinking it. ADR-0065 saw that
`MemTotal` does not fall as the balloon fills (the device offers `DEFLATE_ON_OOM` and no
free-page reporting), so the balloon's pages read as used memory. Three of faber's figures
read that memory:

- **Gate 2** admits only while the VM's `MemAvailable` covers the next job plus headroom
  (`guide/autolimiter.md`, *Gate 2*; read by a probe container, `src/docker.rs`). An
  inflated balloon parks every claim as `vm-memory` until it is deflated.
- **The co-tenant reserve** is `MemTotal − MemAvailable` less faber's own containers,
  kept as a 24-hour peak (ADR-0021 §3, `src/cotenant.rs`). An inflated balloon would read
  as co-tenant memory and hold Gate 1's reserve at the balloon's size for a day.
- **The memory freeze** under `reserve = "p75"` freezes the newest running job when
  `MemAvailable` falls below half of `headroom_mib` (ADR-0033 §3, `src/freeze.rs`). A
  balloon filled beside a running job could trip it.

Two figures do not read it:

- **The macOS VMs' charge** adds the Linux VM's held memory, which the engine reports as
  its configured `memory_mib` whenever a VM runs (`src/vm/engine.rs`, `Engine::say`;
  `src/vm/admit.rs`).
- **ADR-0021's encroachment check** reads the guest's `MemTotal` from `docker info`
  (`src/limiter.rs`, `machine_warnings`), which the balloon does not shrink.

## Decision

### 1. The balloon follows the jobs out, and is empty while any job runs

The daemon drives the Linux VM's balloon through the supervisor. Its target is one of two
sizes:

- **Empty** (the VM's full `memory_mib`) while any Docker job runs, and from the moment a
  claim is about to be admitted.
- **Inflated** (the guest left a floor, *Decision B*) once the VM has had no busy Docker
  runner for a short wait, a named constant tuned before any default is chosen.

When it inflates:

- **After the last job leaves, promptly.** The test shows the order matters: a balloon that
  fills while the jobs' pages are still resident returns them at the Mac's next reclaim; one
  that fills after the Mac has paged them out pages them all back in first (unless the guest
  runs `init_on_alloc=0`, *Decision A*). So the wait is short, of the order of a minute, and
  the inflate does not wait for pressure.
- **Never under a running job.** No inflate while a Docker runner is busy. A job is never
  squeezed by the balloon mid-run, so Gate 2, the memory freeze and the job's own cap see
  the VM they were planned on.
- **Idle means ADR-0061's idle moment.** No Docker runner is busy. JIT runners are not
  pinned to a job, and GitHub can hand an idle registered runner a job at any moment
  ([ADR-0061](0061-the-linux-vm-disk-grows-within-a-ceiling.md) §3), so a runner that turns
  busy while the balloon is inflated deflates it at once (below).

When it deflates:

- **On admission.** Before the limiter admits a Docker claim, it sets the balloon empty and
  waits for the guest's `MemAvailable` to show it, then runs Gate 2 as today. The claim
  waits, with the detail "giving the Linux VM its memory back (ADR-0069)", for at most a
  named bound. Past the bound, it parks as any Gate 2 claim does.
- **When a runner turns busy** while the balloon is inflated. faber sets it empty at once.
  The guest's `DEFLATE_ON_OOM` is the backstop until it has: under memory pressure the
  guest takes pages back from the balloon instead of killing a process (ADR-0065,
  *Context*).
- **Before anything that needs the whole VM:** a runner-image variant build (ADR-0008) or a
  mirror or service start, by the same rule as admission.
- **When in doubt.** A daemon that boots and cannot read the balloon's target, a supervisor
  that loses the child, a failed set: faber sets it empty. An empty balloon is today's
  behaviour, so every failure falls back to it.

A VM that faber stops or restarts (revival, ADR-0061's grow, ADR-0065's memory restart)
is treated as having an empty balloon once it is back in service: faber reads the target
back (§4), and the rule starts again from there. Both tests booted with the balloon empty.

### 2. What the gates count while the balloon is inflated

- **Gate 2 runs after the deflate**, never against an inflated balloon (§1). It does not
  credit the balloon back to `MemAvailable`, since the guest has not yet freed those pages.
- **The co-tenant reserve subtracts the balloon.** Each sample reads the balloon's size from
  the guest in the same probe as `MemAvailable` (`balloon_inflate` less `balloon_deflate`
  in `/proc/vmstat`, in pages; ADR-0065 read the first) and subtracts it. A sample where that
  cannot be read is dropped, as `src/cotenant.rs` already drops a sample it cannot trust.
- **The memory freeze is untouched.** No inflate happens beside a running job, so its line
  sees the VM it saw before.
- **The engine's charge stays `memory_mib`.** Neither the macOS VMs' arithmetic nor
  ADR-0021's encroachment check moves with the balloon (*Context*), and this ADR keeps it
  so: an empty balloon is one admission away at any moment, so the VM is still planned at
  its full size. Whether `memory_mib`
  should become a ceiling rather than a reservation (#38's last question) is left until
  the *Validation* rows have numbers.

### 3. The machine's holds and the one-job floor

The pressure gate (ADR-0021 §2c, with its 2026-10-17 floor and its 2026-11-27 and
2026-11-28 amendments) is unchanged: it still admits one job while nothing runs, and light
extras beside it where the key is on. What changes is what that job costs the Mac:

- **Today** the floor's job starts in a VM whose whole size the Mac already holds,
  compressed or swapped, and pages back in as the guest reuses it.
- **With the balloon** the idle VM has given most of that back, and the floor's job takes
  back what the deflate returns. How much that is depends on the deflate target (*Decision
  B*): the whole VM, or about the job's own reservation.

Inflating is not a reaction to pressure. It happens at every idle moment, pressure or not,
because the cheapest moment to give memory back is right after the jobs leave (§1), and an
idle VM's memory is what the first comment on #38 found the Mac holding.

### 4. The protocols

The VM's balloon lives in the launcher child that runs it, so setting it crosses both
protocols:

- **The next free supervisor protocol version** adds a `balloon` request,
  `{"slot": 14, "target_mib": 4096}`, answered with the VM's record, and the VM record gains
  `balloon_target_mib`, so a daemon that adopts a running VM reads the target back instead
  of remembering it (ADR-0026's adoption). As with protocol 4 (ADR-0061 §4) there is no
  negotiation: faber and the supervisor update in lockstep, and while their versions differ
  faber starts no new VMs. If ADR-0065 §5's `usage` request is accepted too, both can ship
  in one bump.
- **Child protocol 3** adds the same operation between the supervisor and the child, which
  sets `targetVirtualMachineMemorySize` on the VM's one balloon device. A supervisor keeps
  speaking child protocols 1 and 2 to older children and never sends them `balloon`, as it
  never sends a version-1 child `verify`.
- `balloon` is accepted for `linux` VMs only, and only with a target between the guest's
  floor bound and the VM's configured size. The wall's device check is unchanged.

**A hostile guest gains nothing.** Job code is ADR-0025's adversary. A guest that refuses to
inflate, or unloads `virtio_balloon`, leaves the Mac where it is today. A guest can take
balloon pages back, but never more memory than the VM's configured size.

### 5. Visibility

- `/api/state` shows the balloon's target and the guest's reported balloon size beside the
  Linux VM's floor and size, and the dashboard says when the VM is giving memory back.
- The audit log gets one `balloon` line per inflate and per deflate, with the target, the
  reason (idle, admission, runner busy, failure) and the time the deflate took. That time
  is what the admission bound in §1 is tuned from.
- `guide/autolimiter.md` (*The machine's share*) and `guide/operating.md` ("a VM never gives
  memory back") gain the balloon, in the change that implements this.

### 6. With and without ADR-0065

Both are proposed, and they do different things:

- **ADR-0065 moves the VM's size** by restarting it, and its step back drains running jobs
  when the machine needs memory now.
- **This ADR returns an idle VM's memory** without a restart and without parking anything.
  It is the rule ADR-0065 §3 names and leaves out ("Returning idle memory is a separate
  rule").

If both are accepted, the balloon works inside whatever size ADR-0065 last chose, and
ADR-0065's footprint reading (§5, `usage`) sees what the balloon returned without any
change to its arithmetic. ADR-0065 §3's floor case, a VM already at `memory_mib` under
pressure, is where this ADR adds the most: there ADR-0065 does nothing, and an idle VM
here still gives back all but its floor. ADR-0065's *Alternatives* line rejecting the
balloon would then gain a status note pointing here.

If only this ADR is accepted, the VM keeps its declared size (ADR-0021), and the balloon
is the only way an idle VM's memory comes back short of the idle stop
([rejifald/faber#39](https://github.com/rejifald/faber/issues/39)).

## Decisions for the owner

None of these is decided. Each lists its options and what each costs.

### A. Does the guest kernel run `init_on_alloc=0`?

This is a security trade-off.

1. **Keep Debian's default (`init_on_alloc` on).** Nothing about the guest changes.
   The balloon helps only if it fills while the jobs' pages are still resident, and the
   footprint then falls at the Mac's next reclaim, not at once. A VM that idles long enough
   to be paged out before the inflate pays a page-in of everything the balloon takes. §1's
   short wait is load-bearing.
2. **`init_on_alloc=0` on the guest's kernel command line.** The footprint falls at once,
   with no page-in, whenever the balloon fills. The cost:
   - The guest's kernel stops zeroing its own allocations. That default exists so a kernel
     bug that hands out uninitialised memory leaks zeros instead of earlier contents. The
     Linux VM is one kernel shared by every Docker job of every repository it serves
     (ADR-0026), so such a leak could carry one job's data, a token for example, to
     another job. Pages given to user space are still zeroed.
   - It changes the guest image (`launcher/linux/`, part of `PROVISION_DIGEST` in
     `src/setup/linux_image.rs`), so setup shows the image out of date. The engine's bundle
     is never recreated by faber (AGENTS.md), so a host already running gets the new
     command line only by an operator step that moves it to a new bundle.
3. **`init_on_alloc=0` with `init_on_free=1`.** Freed pages are zeroed instead, which keeps
   most of the protection against stale contents. Not measured together. Alone,
   `init_on_free=1` held the footprint at the full VM from boot, and whether the pair still
   lets the balloon lower the footprint is unknown. It would need its own validation row.

### B. Inflate and deflate targets

1. **A fixed guest floor**, for example 1 GiB as in the test, or a named constant. Simple
   and predictable. Too low for a VM whose co-tenants (shared services, ADR-0046; mirrors,
   ADR-0035 and ADR-0047) need more while idle, which `DEFLATE_ON_OOM` then corrects by
   taking pages back under the guest's own pressure.
2. **A learned floor**: the co-tenant reserve in force (ADR-0021 §3) plus Docker's own
   overhead and a margin. It follows the host, but it inherits the reserve's 24-hour peak,
   so it returns less on a host whose co-tenants were busy once that day.
3. **Deflate fully on admission** (the design above). Every admitted job sees the VM it was
   planned on. Under a machine hold, the floor's job takes back the whole VM's worth of the
   Mac's memory over the job's life, as the guest reuses its pages.
4. **Deflate by about what the job needs**: Gate 1's debit for its class plus Gate 2's
   headroom, deflating further for each job admitted after it. The floor's job costs the
   Mac about its own reservation. More moving parts: Gate 2 then plans against a partly
   inflated VM, and a job that outgrows its debit leans on `DEFLATE_ON_OOM`.

Smaller VMs, a cold page cache after every idle spell (image layers, checkouts read again
from disk), and more deflates per hour are the cost of a lower floor. The *Validation* rows
say how large each is.

### C. Does it ship off, behind a key?

AGENTS.md: a new behaviour ships off, and an absent key keeps today's behaviour.

1. **Off behind a key, absent meaning off.** For example `[linux_vm] balloon = "off"`
   (absent), `"observe"` or `"on"`. A host turns it on by choice, and flipping the default
   is a later, release-noted change. The cost is a host that never turns it on gains
   nothing, and the builder host has to be turned on by hand.
2. **Off behind a key, with an `"observe"` value** that computes §1's decisions and logs
   them ("would inflate to 1 GiB: no busy runner for 60 s") without touching the balloon.
   It measures how often idle moments come and how long they last on a host. It cannot
   measure what the balloon returns, which only acting shows.
3. **On by default.** Every host gains at once, unattended, through the release channel
   (ADR-0006). It goes against the AGENTS.md rule, and a defect in deflate timing would
   park jobs on hosts nobody is watching. Listed for completeness.

Whatever is chosen, `faber check-config` and the settings save reject a value they do not
know, and a daemon that boots with one warns and keeps the balloon empty.

## Consequences

**Positive.** An idle Linux VM stops costing the Mac its full size. The compressor holds
the page cache the guest keeps, not the balloon, so the memory pressure that holds CI at
the one-job floor on a busy host falls between bursts of jobs. With `init_on_alloc=0` the
footprint falls at once; without it, at the Mac's next reclaim, if the inflate came while
the pages were still resident.

**Cost: admission can wait for a deflate.** How long is not measured (*Validation*). The
fill took seconds in the test; a deflate gives the guest its pages back, and the guest
touching them again costs the Mac fresh pages, which is the point.

**Cost: a colder VM after each idle spell.** The guest drops page cache to fill the
balloon, so the first jobs after an idle spell read image layers and checkouts from disk
again.

**A protocol bump** for faber, the supervisor and the child, in lockstep.

**`[linux_vm] memory_mib` keeps its meaning** for now: the size the VM boots at, planned at
in full. The balloon changes what an idle VM costs, not what a busy one does, so ADR-0021's
encroachment warning and AGENTS.md's "a bigger VM is not spare capacity" still hold for a
busy VM.

**What changes elsewhere, once accepted, in the change that implements it:** the two docs in
§5, `docs/vm-supervisor-protocol.md` (the new protocol version), AGENTS.md (*faber owns the
Docker host*: "a Linux VM never gives memory back" gains the idle balloon), and status notes
on ADR-0021 and, if accepted, ADR-0065.

## Alternatives considered

**Inflate under pressure only.** Wait for `warn` before giving anything back. By then the
Mac has usually paged the idle VM out, and filling the balloon then pages it all back in
first (*Context*), unless the guest runs `init_on_alloc=0`. Inflating at every idle moment
returns the pages at their cheapest.

**Inflate beside a running job, under pressure.** It would return more memory sooner on a
busy host. Rejected: the job was admitted against a VM of a given size, Gate 2 and the
memory freeze would react to a squeeze faber made itself, and the guest's `DEFLATE_ON_OOM`
gives pages back only after it has reclaimed page cache, which slows the job.

**Stop the Linux VM while no Docker job needs it**
([rejifald/faber#39](https://github.com/rejifald/faber/issues/39)). Returns all of the VM's
memory, with no guest kernel trade-off. It costs a boot before the next job, a cold page
cache, and the shared services' restart (ADR-0046), and it needs the VM to be fully idle,
co-tenants included. It complements this ADR: a long quiet spell may stop the VM, and a
short one inflates the balloon.

**`init_on_free=1` instead of a balloon.** Measured: it keeps freed pages out of the
compressor, but the footprint is the full VM from boot and never falls, it does nothing
for page cache, and its zero pages still count against the compressor's segment limit.

**Free-page reporting.** Apple's balloon does not offer it (ADR-0065, *Context*). A VMM
that does would return freed pages without a driver loop in faber, at the cost of leaving
the Virtualization framework. Out of scope, as #38 already records.

## Validation

Rows to measure before the key is turned on anywhere, each on the real engine VM unless it
says otherwise:

| what | how | what decides |
|---|---|---|
| deflate under load | inflate to the floor, then admit a job that allocates fast; time from the `balloon` request to `MemAvailable` restored, and the job's duration against one admitted with an empty balloon | the admission bound in §1, and Decision B between options 3 and 4 |
| a warm inflate with `init_on_alloc=0` | the harness's resident-first case, run with the flag off; footprint and compressor share at the stop | whether Decision A option 2 also changes the warm case, or only the cold one |
| `init_on_alloc=0` with `init_on_free=1` | the harness's cold case with both flags | whether Decision A option 3 is viable |
| the real VM with Docker in it | the engine at its production size, after a real burst of jobs: inflate at the idle moment, then read the footprint, and the compressor share at the next idle restart (ADR-0061) | the effect on a real host, not a 4 GiB harness |
| the first job after an idle spell | duration of the first jobs after an inflate, against the same classes with no inflate | the cold-cache cost of a low floor |
| how fast an idle VM is paged out | on the builder host, the engine's resident size over the minutes after its last job leaves | the wait before inflating in §1 |
| reading the balloon from a probe | `/proc/vmstat`'s `balloon_inflate` and `balloon_deflate` from a probe container, against the target set | §2's co-tenant correction |
| repeated cycles | many inflates and deflates over a day: footprint and compressor share after each | that nothing creeps |
| a runner that turns busy while inflated | a job handed to an idle registered runner with the balloon full | that §1's deflate and `DEFLATE_ON_OOM` keep the job whole |
