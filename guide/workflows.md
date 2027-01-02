# Workflows on faber

This page is for whoever writes a repository's GitHub Actions workflows, person or
agent. It lists what a workflow can ask of faber, what a job must not assume, and where
to read how long a job waited and ran. It is a map: each row names the page that owns
the detail, and that page is the one to follow.

A page describes the faber it was written for. Read this one at the version the host
runs (`faber --version`): a label an older faber does not know gets no runner at all.

Most rows need something turned on in the operator's `config.toml` first. Turning a
feature on is the operator's step, and where it widens trust it takes `sudo`
([operating.md](operating.md#configuring)).

Two experts for an AI coding agent work from this page:
[`agents/faber-adopter.md`](../agents/faber-adopter.md) moves a repository's workflows
onto faber, and [`agents/faber-workflow-reviewer.md`](../agents/faber-workflow-reviewer.md)
reviews workflows that already run there. [`agents/README.md`](../agents/README.md) says
how to install them.

## What a job must not assume

- **It is not GitHub's runner.** A job has the tools its runner image has, and nothing
  else. The image that ships with faber carries git, Node, the Docker CLI and
  passwordless `sudo`; the operator adds the rest
  ([operating.md](operating.md#the-runner-image)). A tool every job needs belongs in the
  image, not in an install step that every run repeats.
- **The architecture is the host's.** On a Mac with Apple silicon, Linux jobs run on
  arm64. A step that downloads an `x86_64` or `amd64` binary needs the arm64 one.
- **There is no Docker daemon unless the job was given one.** `container:`, `services:`
  and any `docker` command need one
  ([operating.md](operating.md#the-runner-container-is-not-a-boundary)).
- **A job reaches the public internet and nothing else:** not the Mac, not the LAN, not a
  VPN, unless root granted that address and port
  ([operating.md](operating.md#vm-jobs-and-the-lan)).
- **A runner can be given another job.** GitHub gives a runner faber started to any
  queued job of the repository whose labels it covers. Labels can require, never
  exclude.
- **Route only trusted code here.** Give every job the routing expression from
  [install.md](install.md#5-send-a-repositorys-jobs-to-faber): a job with bare faber
  labels leaves faber's gate as the only layer. `pull_request_target`,
  `issue_comment` and `workflow_run` never reach faber's labels
  ([operating.md](operating.md#the-trusted-code-boundary)).
- **A dispatch made with a job's own token is refused** unless the operator allowed it.
  The dispatched run gets no runner and stays queued, and whatever waits for it waits
  until it times out. Have a person start such a workflow.
- **Set `timeout-minutes`.** faber's own limit on a runner's life is hours long
  (`runner_timeout_secs`).
- **macOS jobs are in progress**
  ([README](../README.md#macos-jobs-in-their-own-vm--in-progress)). A host can carry a
  `macos-vm` profile before they are finished; ask the operator before you send one a
  job.

## What a workflow can ask for

| Feature | What the workflow writes | The operator turns on | Read |
|---|---|---|---|
| A database, a cache, a mail catcher, or a service of the operator's own, without a daemon | a label for each in `runs-on` (`faber.postgres-16`, `faber.redis`, `faber.mailpit`, `faber.<name>`), no `services:` block, and the addresses from the environment (`DATABASE_URL`, `REDIS_URL`, …) in place of `localhost` | `[services.<name>]` | [operating.md](operating.md#declared-services-instead-of-dind) |
| A Docker daemon, for a job that runs `docker` itself | `dind` in `runs-on`, where the host requires the label | `dind = true` on a profile; `[host] dind_requires_label`, `dind_repos` | [operating.md](operating.md#ask-for-the-daemon-by-label) |
| A run's runners for that run alone | `"faber.run-${{ github.run_id }}"` in `runs-on`, on every job of the repository on that profile | nothing; every host that serves the repository runs a release with the label | [operating.md](operating.md#tie-a-runner-to-its-run) |
| Checkouts that fetch only what is new | one step before `actions/checkout`, and `clean: false` on it | `git_mirror = true` on a Docker profile. It stays off while any profile grants dind, and afterwards on an engine that ever did | [git-mirror.md](git-mirror.md#add-the-step-to-the-workflow) |
| Git LFS and npm downloads answered from the Mac | nothing. A job that commits a lockfile, publishes a package or installs a private one opts out | `[mirror]`, and `mirror = true` on the profile | [mirrors.md](mirrors.md#what-a-job-sees) |
| A folder that survives from one job to the next | its cache under `$FABER_CACHE_DIR`, when that is set. All branches share it and jobs write to it at once: write to a temporary name, then rename | `cache_volume = true` on a Docker profile | [ADR-0005](../docs/adrs/0005-persistent-per-repo-build-cache-volume.md), [ADR-0055](../docs/adrs/0055-a-cache-volume-is-bounded-by-size-and-age.md) |
| A runner whose image has the tool version the branch pins | a setup job that works out the labels (`faber.playwright-<version>`), and `runs-on: ${{ fromJSON(needs.<job>.outputs.labels) }}` on the jobs that care | `[needs.<tool>]`; `[runner_image] build = "on-demand"` | [ADR-0010](../docs/adrs/0010-jobs-declare-their-runner-needs.md) |
| A warning when the lockfile's Playwright is not the image's | nothing. `.faber/config.toml` in the repository can turn healing off for it, and holds nothing else | a version label on the image | [ADR-0001](../docs/adrs/0001-runner-image-dependency-drift-detection.md), [ADR-0008](../docs/adrs/0008-on-demand-runner-image-variants.md) |
| A job that faber killed is run again, once | nothing, but the job must be safe to run twice | `[retry] enabled = true` | [ADR-0003](../docs/adrs/0003-auto-retry-faber-caused-failures.md) |
| Runs nobody will read wait behind the others, or are cancelled | nothing. It covers `pull_request` runs only | `[waste]` | [ADR-0063](../docs/adrs/0063-a-claim-that-is-likely-wasted-ranks-last.md) |
| A repository's jobs go first | nothing | `[autolimit] priority_repos` | [autolimiter.md](autolimiter.md#priority_repos-adr-0036) |
| A machine on the LAN | its address, never a host name | `sudo faber grant add` | [operating.md](operating.md#vm-jobs-and-the-lan) |

## How faber sizes a job

faber starts a job when there is room for it, and it learns how much room each kind of
job needs ([autolimiter.md](autolimiter.md)). A workflow author meets that in four
places:

- **A kind of job is its repository, workflow and job name,** and each matrix cell is a
  kind of its own. Rename a job and faber learns it again from the start, at a careful
  size.
- **A job that waits has a reason.** The dashboard and faber's record name the limit
  that held it longest: memory, CPU, disk, the machine's share, a hold
  ([autolimiter.md](autolimiter.md#why-a-claim-is-parked)).
- **More jobs at once is not more room.** The jobs of a run share one host. A matrix
  wider than what fits at once waits for itself.
- **Count CPUs the way the container does.** Node's `os.availableParallelism()` sees the
  job's CPU quota; `nproc` and `os.cpus()` report every core of the host, so a tool
  sized from them starts more workers than it has CPU for
  ([autolimiter.md](autolimiter.md#cpu-admission-adr-0019)).

## Where the time went

GitHub has each job's steps and their times:

```sh
gh api "repos/{owner}/{repo}/actions/runs/<run-id>/jobs" \
  --jq '.jobs[] | {name, runner_name, created_at, started_at, completed_at}'
```

faber has the rest: how long a job waited for room and what held it, the phases between
the job being queued and its first step, and what it used. It reads back without `sudo`
for a member of `_faber_operator`:

```sh
faber status --since 7d --repo owner/demo          # add --json for the same digest as JSON
curl -s --unix-socket "/Library/Application Support/faber/control.sock" \
  "http://faber/api/jobs?days=7"                   # per kind of job: median and p90
```

`faber dashboard` shows the same under Jobs. Every figure is in milliseconds. faber cuts
a run into phases
([ADR-0056](../docs/adrs/0056-a-run-records-where-its-time-and-resources-went.md)):

| Phase | From, to |
|---|---|
| `pickup` | GitHub queued the job; faber's poll first saw it |
| `prepare` | seen; the claim is ready to be admitted |
| `parked` | waiting for room. This is `wait_ms`, and `wait_gate` names the limit that held it longest ([autolimiter.md](autolimiter.md#why-a-claim-is-parked) lists the limits) |
| `sandbox` | admitted; the runner's container started |
| `register` | container started; GitHub gave it a job |
| `job` | the job itself, as GitHub timed it |
| `teardown` | the job ended; faber finished cleaning up |

Read them with three things in mind:

- **A record is one host's.** Where several hosts serve a repository, each knows only
  the jobs its own runners ran. GitHub's `runner_name` says which host ran a job.
- **A runner can run another job than the one it was started for.** faber's wait is the
  wait of the job it started the runner for. Take a job's own wait from GitHub,
  `created_at` to `started_at`, and use faber's record for what held the host.
- **A phase counts the runs it was measured on.** Each phase carries its own `runs`.
  When the `job` phase has far fewer than the kind of job has, most of those runners ran
  no job, and the kind's totals describe the runners, not your job.

The lines behind the digest are in the audit log, `/Library/Logs/faber/audit.jsonl`, one
JSON object per line; a finished run is a line whose `kind` is `outcome`
([operating.md](operating.md#the-audit-trail)). What faber refused is in `/api/state`:
`refused_queued`, `refused_at_start`, `dind_refused` and `service_refused`. ADR-0056
explains the fields this page does not.

The dashboard's Overview also says when a faster way to run jobs is off on this host,
with what checkout costs there today ([operating.md](operating.md#speed-up-hints)).

## Decided, not built

These have a decision record and no code yet. Don't write a workflow against them:

- checks that run before a push, `.faber/checks.toml`
  ([ADR-0067](../docs/adrs/0067-a-check-runs-before-the-push-and-faber-records-the-tree-it-passed.md));
- a repository's own job order, `.faber/order.toml`
  ([ADR-0070](../docs/adrs/0070-a-repo-orders-its-own-jobs-and-a-run-s-runner-serves-only-that-run.md);
  its run label, above, is built);
- stopping a job that runs far past its usual time
  ([ADR-0073](../docs/adrs/0073-a-job-is-stopped-when-it-runs-far-past-its-usual-time.md));
- ranking rules beyond `priority_repos`
  ([ADR-0057](../docs/adrs/0057-an-operator-ranks-claims-by-rules-a-pull-request-cannot-meet.md)).
