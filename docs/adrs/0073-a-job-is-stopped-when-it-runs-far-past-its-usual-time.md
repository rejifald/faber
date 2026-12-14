---
title: A job is stopped when it runs far past its usual time
type: adr
status: proposed
date: 2026-12-15
owner: rejifald
---

# ADR-0073: A job is stopped when it runs far past its usual time

## Status

proposed (2026-12-15), for [rejifald/faber#202](https://github.com/rejifald/faber/issues/202).
The owner chooses among the options in *Decisions for the owner*; the rest of this ADR is
the design those choices plug into.

Every statement below about faber's code was checked against `main` at
`66dcb19eb5d815ab0da6b605c0b1addfebf3ca55`.

It adds a per-job run limit beside the runner lifetime cap that
[ADR-0011](0011-adopt-in-flight-work-across-restarts.md) carries across restarts, and the
cap stays as the last backstop. It learns from the job times
[ADR-0056](0056-a-run-records-where-its-time-and-resources-went.md) records. It amends
[ADR-0003](0003-auto-retry-faber-caused-failures.md): a job stopped by this limit has
failed by itself, and faber does not retry it. Under options 1 and 2 of decision B it would
also amend [ADR-0001](0001-runner-image-dependency-drift-detection.md).

## Context

### A hang holds its slot for three hours, then runs again

A pull request to faber once took the same mutex twice inside one struct literal, so every
test that read the state view with a claim in flight waited on itself. `cargo test` hung on
two hosts at once. The macOS test job, whose test step normally takes a few minutes, held a
host's only macOS VM slot for three hours while macOS jobs queued behind it. The hang was
obvious after ten minutes. That workflow set no `timeout-minutes`; faber's own CI has set it
on every job since.

Nothing stopped it sooner because the only limit on a running job is the runner lifetime
cap:

- **One number for every job.** `runner_timeout_secs` (`src/config.rs:958`) is three hours
  when absent (`DEFAULT_RUNNER_TIMEOUT`, `src/docker.rs:140`; the same for macOS
  profiles, `src/backend.rs:62`), and `0` turns it off. It has to be longer than the
  slowest legitimate job on the host, so for a job that takes two minutes it is about
  ninety times too long.
- **It does not measure the job.** For a container, the clock starts when faber starts
  watching the container it launched (`watch_to_completion`, `src/docker.rs:2331`). For a
  macOS VM, it starts once the runner is in service (`src/vm/job.rs:1272`). Neither waits
  for the job: a runner that sat idle before GitHub gave it work has already used part of
  its cap.
- **A cap kill is retried.** When the cap fires, the run's end becomes
  `EndKind::LifetimeCap` (`end_of`, `src/reconcile.rs:9665`). `is_faber_act`
  (`src/retry.rs:124`) counts every ending except `Clean` and `Other` as faber's own act,
  so with `[retry]` on, a deterministic hang runs a second time for another three hours.

### faber already knows how long a job usually takes

ADR-0056 writes GitHub's `started_at` and `completed_at` for the job onto `outcome` audit
lines, as `job_started_ms` and `job_completed_ms` (`src/footprint.rs:321`), whenever faber
could read the job: `footprint_of` skips the read when the rate budget is low or the job is
unknown (`src/reconcile.rs:4180`). A Docker job's line also carries its class,
`repo::workflow_id::job_name` (`class_key`, `src/limiter.rs:94`), when faber could
attribute the job its runner executed. The jobs view computes a median and p90 per class
with `nearest_rank` (`Spread::of`, `src/jobs_view.rs:224`), and calls a class profiled once
it has `PROFILING_RUNS` (20) runs in its window (`src/jobs_view.rs:21`).

Two things keep that from serving as a limit as it is:

- **The jobs view keeps every run.** Its window is a number of days (`src/jobs_view.rs:14`),
  and it filters on time alone (`read_runs`, `src/jobs_view.rs:136`), so failed and killed
  runs count. A limit learned from that would learn from the hangs it is meant to stop.
- **A macOS VM job's outcome carries no class.** Its line is written with `class: None`,
  because "nothing about a VM job feeds the learner" (`src/reconcile.rs:3335`, and the VM
  branch from `src/reconcile.rs:7436`). Its label names no workflow id, so the class cannot
  be rebuilt from the audit log either. As things stand, a macOS job could never learn a
  limit, though the hang above was one.

### How often a learned limit would have been wrong

The rule in §2 was replayed over one builder host's outcome records from late October to
mid-December: about 11,000 Docker runs with job times, in about 160 classes, about 60 of
them profiled. macOS runs are not in it, for the reason above. About 9,000 runs fell in profiled classes. The table counts runs that ended by
themselves but took longer than the limit the rule would have set at that moment: jobs it
would have stopped wrongly. The figures are rounded, and they are one host's history, an
example rather than a benchmark.

| Multiplier × p90, floor | Wrongly stopped (of about 9,000) |
|---|---|
| 2×, 15 min | about 35 |
| 3×, 10 min | about 20 |
| 3×, 15 min | about 12 (1 in 750) |
| 3×, 20 min | about 7 |
| 4×, 15 min | about 7 |
| 4×, 20 min | about 4 (1 in 2,300) |
| 3×, 30 min | about 4 |
| 5×, 20 min | about 2 |

Every run the replay would have stopped wrongly took six to ten times its class's median.
Those runs were real outliers, not borderline ones. Half of them ran during one afternoon,
when most jobs running beside them were slow too, and faber recorded no CPU throttling for
any of them: the host was slow in a way the limit cannot see.

The same replay at the level of a single step (§ *Alternatives considered*) was wrong about
as often: about 13 jobs at 3× and 15 minutes, and about 6 at 4× and 20 minutes.

## Decision

### 1. A run limit per job, apart from the runner's lifetime

Each job gets a **run limit**. When the job runs past its limit, faber stops the runner
that runs it.

- **The clock** starts at the job's `started_at` as GitHub reports it. Time spent parked,
  booting or waiting for GitHub to hand the runner a job is not the job's, so it does not
  count.
- **Frozen time does not count.** A frozen docker job is `docker pause`d with its dind
  (`src/docker.rs:6153`), but neither GitHub's clock nor the cap's stops while it is
  frozen. The run limit subtracts the time between the `frozen` and `thawed` records faber
  already writes for that runner (`kind: "freeze"`, `src/audit.rs:508`). macOS VMs are
  never frozen.
- **The limit belongs to the job the runner actually runs.** A runner is pinned to neither
  its job nor its run (`src/docker.rs:1495`), and ADR-0070, which would pin it to a run, is
  proposed and not built. The class and `started_at` therefore come from the executed job:
  the job whose `runner_name` is this runner, which `harvest_executed`
  (`src/reconcile.rs:8032`) already maps each discovery cycle. Its `ExecutedJob` record
  gains the job's `started_at`, which the jobs GitHub returns already carry
  (`src/github.rs:409`).
- **While discovery is skipped** (a paused or draining host, `src/reconcile.rs:5283`),
  `harvest_executed` does not run. A mapping made before keeps its `started_at` for
  `EXECUTED_TTL`, four hours (`src/reconcile.rs:223`), which is longer than the cap. A job
  a runner took after discovery stopped is checked through the claim's own job read, which
  `reconcile_claims` makes every cycle (`src/reconcile.rs:8574`), when the runner runs the
  job it was minted for. Otherwise only the cap holds that job until discovery resumes. A
  drain is when the operator waits for every claim to finish, so it is when a hang costs
  most.

The lifetime cap is unchanged and still applies to every runner. The run limit can only
stop a job earlier, never let it run longer.

### 2. The default is learned from the job's own history

For a class with at least `min_runs` (default 20, the same bar as `PROFILING_RUNS`) runs
that ended by themselves, the limit is:

```text
limit = clamp(multiplier × p90(job time of the last 100 runs that ended by themselves),
              floor, runner lifetime cap)
```

with the multiplier and floor of decision A.

- **A run that ended by itself** is an `outcome` whose end is `exited` (`EndKind::Clean`)
  and that has both job times. A job whose tests failed counts: its time is real. A run
  stopped by this limit, by the cap or by a reclaim does not, so a hang never teaches faber
  that hanging is normal.
- **The history is the limiter's own.** It is read from the audit log at boot, as the
  retry ledger reads its endings (`src/retry.rs:347`), and grows with each outcome. It is
  not the jobs view's window. The p90 is the limiter's existing `p90` over a window
  (`src/limiter.rs:4491`), the same nearest rank the jobs view uses.
- **macOS VM outcomes gain their class.** The VM branch writes the executed job's
  `class_key` on its `outcome` line, for the run limit only. The memory and CPU learner
  still ignores VM runs, as it does today.
- **A class with too little history has no run limit**, only the lifetime cap. Any fixed
  fallback is either too long to matter for short jobs or short enough to stop a long job
  that has not been profiled yet. Waiting for history costs a class only its first 20 runs.
- **Each host learns from its own runs.** A class profiled on one host may be unprofiled
  on a peer ([ADR-0004](0004-demand-based-provisioning.md)), and it then has only the cap
  there.

### 3. Overrides, most specific first

1. **The operator, per class.** A pinned limit, stored in `overrides.json` beside the
   memory and CPU pins (`pinned_caps`, `src/config.rs:4743`) and set live through
   `POST /api/pin` (`src/web.rs:141`), which gains a run-limit field. `0` means no run
   limit for that class, only the cap.
2. **The repo, per job name**, in its `.faber/config.toml`, only if decision B allows it:

   ```toml
   [run_limit]
   "e2e" = 120           # minutes; matches "e2e" and its matrix legs "e2e (1)" …
   "release" = 60
   ```

   That file is read at the job's head ref (`src/config.rs:3272`), so a pull request can
   change it. It may therefore never widen what the operator bounds: a value above the
   lifetime cap is clamped to the cap, and a warning names the repo.
3. **The operator, host-wide**, in `config.toml`:

   ```toml
   [run_limit]
   mode = "enforce"      # "off" | "enforce" | "observe"; absent: "observe" (§5)
   multiplier = 4
   floor_mins = 20
   min_runs = 20
   ```

A workflow's own `timeout-minutes` is not read. GitHub enforces it itself, and it can only
stop a job earlier than faber would. Reading it would also need the workflow file and a
mapping from GitHub's job names back to workflow job keys across matrix legs, which the
jobs API does not give.

### 4. Stopping a job, and saying so

When the reconciler finds a job past its limit, still `in_progress` and on a runner this
host minted, it stops that runner the way the cap does. That means `docker kill` for a
container (`src/docker.rs:2481`) and the supervisor's `stop` for a macOS VM
(`src/vm/job.rs:1433`). It does not go through the reclaim path. ADR-0017's clearance
(`reclaim_clearance`, `src/docker.rs:1653`) refuses to stop a runner while a job runs in
it, and stopping a running job is the point here. The identity check stays: the stop names
the runner that GitHub's `runner_name` gives for the job.

- **A new ending, `EndKind::RunLimit`** (`end: "run_limit"`, `result: "timeout"`). Its
  `cause` gives the limit, where it came from (`learned`, `pinned`, `repo`) and the p90 it
  was derived from. `is_faber_act` lists the endings it excludes, so a new variant counts as
  faber's act unless it is added there. `RunLimit` is added, so ADR-0003 never retries it.
  `from_word` (`src/retry.rs:112`) maps `run_limit` back to it, so a restart does not
  reread the ending as `Other`.
- **Loud where people look.** A `WARN` log line, the `outcome` line above, and the limit on
  each running job in the dashboard, so "stops at 20 min (learned)" is visible before it
  happens. Today the in-flight row's `elapsed_s` counts from the claim
  (`src/reconcile.rs:1655`). The row gains the job's own elapsed time and its limit.
- **Not a fault.** Nothing on the host is wrong when a job hangs, so it raises no
  `FaultEvent`.
- **On GitHub the job still fails as "The self-hosted runner lost communication with the
  server",** as a cap kill does today. Open question 1 asks whether faber can make it read
  as a timeout.

### 5. Rollout: observe first, because narrowing a default is a behaviour change

AGENTS.md's rule that a release must not withdraw a capability a host relies on settles
this, and the shape is the one `disk_admission_floor_gib` (ADR-0024), `dind` (ADR-0013)
and `[gate]` (ADR-0014) already use:

- **An absent `[run_limit]` means `observe`.** faber computes every limit and shows it. For
  each job that passes its limit, it logs "would have stopped job N at M min (limit L,
  learned)" and writes an audit record (`kind: "run_limit"`, `action: "would_stop"`), but
  it stops nothing. A host that did not ask behaves as before, and its operator sees what
  enforcement would do on their own jobs.
- **Every boot in `observe` says so once,** as `disk_admission_warnings`
  (`src/reconcile.rs:7889`) does for an unstated disk floor. The settings form writes
  `mode` explicitly the first time it is saved. A form saved with an optional enum still
  blank writes the last of its `options` (`src/settings.rs:86`), so `mode` lists them as
  `off`, `enforce`, `observe`. A blank save then writes `observe`, today's behaviour, and
  never `enforce`.
- **A host moves to `enforce` by its operator,** once its `would_stop` records show no stop
  they would not want.
- **Making `enforce` the default for an absent key** is a later change with its own release
  notes. It is not part of this ADR.

## Decisions for the owner

Neither of these is decided. Each lists its options and what each costs.

### A. The default multiplier and floor

The replay in *Context* sets the trade-off: a lower bar frees a hung slot sooner and stops
more jobs that would have finished. A job stopped wrongly fails and is not retried, so
someone has to re-run it by hand.

1. **3× p90, 15-minute floor (the draft in #202).** A hung two-minute job is stopped after
   15 minutes. On the replay, about 1 run in 750 that would have finished is stopped.
2. **4× p90, 20-minute floor (recommended).** A hung two-minute job is stopped after 20
   minutes, still about a ninth of the cap. On the replay, about 1 run in 2,300 is stopped
   wrongly, a third of option 1's rate.
3. **5× p90, 20-minute floor.** About 1 run in 4,500 on the replay. It frees a slot later
   only for classes whose p90 is above 4 minutes: a 10-minute job is stopped at 50 minutes,
   not 40.

All three are config values (`multiplier`, `floor_mins`), so the choice is a default, and
a host can change it in one line.

### B. May a repo set its own limit?

Options 1 and 2 share three costs:

- **They amend [ADR-0001](0001-runner-image-dependency-drift-detection.md).** It holds the
  repo file to drift settings alone, and so does `RepoConfig`'s own doc comment
  (`src/config.rs:3268`). A pull request could still never widen anything, but the file
  would start to steer something other than drift.
- **They add a GitHub read.** Today faber fetches the repo file only on the drift path, for
  an image that carries the drift label (`fetch_repo_config`, `src/drift.rs:603`). A limit
  from it needs the file for each job's head, or a cache of it.
- **Older hosts drop the file.** `RepoConfig` has `deny_unknown_fields`
  (`src/config.rs:3275`), so a host on an older faber that reads a file with `[run_limit]`
  rejects all of it. It falls back to the global policy and drops the repo's
  `[playwright]` settings with it (`src/drift.rs:610`). The table would have to ship a
  release before repos are told about it.

1. **Lower or higher, never above the cap.** A repo whose job got slower on purpose, such as
   a suite that doubled, stops being stopped without asking the operator. A repo can also
   lower its limit to fail fast. A higher value is no wider than today, where every job
   runs to the cap.
2. **Lower only.** A pull request can only make its jobs stop sooner, which no repo can use
   to hurt the host. A repo whose job legitimately got slower has to wait for the operator
   to pin it, or for its history to catch up.
3. **No repo key (recommended).** Only the operator's pin and the host settings. Nothing
   changes in `RepoConfig` or ADR-0001, and no read is added. A repo that wants a different
   limit asks the operator, and a sudden slowdown shows in `observe` before any host
   enforces. Option 1 or 2 can still follow later, if operators keep pinning limits for
   repos.

## Consequences

- A hung job frees its slot after minutes, not hours. That matters most where slots are
  scarce: a host's macOS VM slots, and memory-gated Docker admission.
- Hangs are no longer retried. Failures faber caused still are.
- A class that suddenly gets much slower can be stopped until its history catches up, or
  until its limit is raised by the operator (or by the repo, under decision B). Gradual growth raises the p90 itself, so
  only a sudden jump is at risk, and `observe` shows it before any host enforces.
- The limit needs job times, which only outcome lines written since ADR-0056 carry. A
  class whose older runs lack them stays unprofiled until 20 new runs land.
- Learning ignores runs the limit stopped, so a class whose every run hangs never gets a
  learned limit from those runs. Its earlier runs still set it.
- The retry classifier, the audit reader and the dashboard each handle one more ending.
- The discovery cycle sets how fast a stop follows its limit. While discovery runs, it
  already reads each job's `runner_name`, `status` and `started_at` (`src/reconcile.rs:5466`,
  `src/github.rs:383`), so the check adds no API calls. On a paused or draining host it
  relies on the reads §1 names.

## Alternatives considered

- **Lower `runner_timeout_secs`.** One number cannot fit a two-minute job and a
  ninety-minute one. Set below the slowest legitimate job, it kills that job every time.
- **`timeout-minutes` in every workflow.** It is GitHub-native and easy to override, but it
  only works where someone remembered to write it, and never in repos faber watches but
  does not own. faber's own CI already sets it on its jobs. That is no substitute for a
  host default.
- **A limit per step instead of per job.** Each outcome carries per-step timings
  (`StepRecord`, `src/footprint.rs:106`), and `reconcile_claims` already reads each admitted
  claim's live step every cycle (`src/reconcile.rs:8574`), so a hung step could be named and
  stopped at no extra cost. On the replay it was wrong about as often as the per-job limit,
  and it learns from a key, the step's name, that a workflow edit renames without notice.
  It stays an option if per-job proves too coarse.
- **Stop only a job that is also idle** (low CPU, no new log lines). That catches a
  deadlock but not a spin. faber samples a Docker job's containers every few seconds
  (`STATS_POLL`, `src/docker.rs:61`), but it keeps peaks and totals, not a recent-activity
  signal, and it samples nothing comparable for a macOS VM. Left for the graceful-stop
  work.
- **p95 or a multiple of the median.** The p90 already exists in the limiter, and the
  replay was run against it. Another percentile can become a setting later if the data
  asks for one.
- **A fixed limit for unprofiled classes.** Any value short enough to help a two-minute job
  stops long jobs that have not been profiled yet.

## Open questions

1. **A graceful stop.** Signalling the runner's worker may let it end the job as cancelled,
   with its log uploaded, instead of "lost communication" with the log cut off. Both
   backends need a spike before it replaces the kill.
2. Whether `observe` should also post a neutral check annotation on the job, so the
   would-be stop is visible on the pull request and not only on the host.
3. How the limit follows ADR-0070, if a runner is pinned to its run. Attribution by the
   executed job works either way. Only `harvest_executed`'s role might shrink.
