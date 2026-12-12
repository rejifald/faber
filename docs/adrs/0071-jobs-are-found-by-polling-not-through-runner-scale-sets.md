---
title: Jobs are found by polling, not through runner scale sets
type: adr
status: proposed
date: 2026-12-12
owner: rejifald
---

# ADR-0071: Jobs are found by polling, not through runner scale sets

## Status

proposed (2026-12-12). The owner asked whether GitHub should be asked for a push
channel for queued jobs, chose not to file that request, and asked instead for an
evaluation of the one GitHub already ships: runner scale sets and their message API.
This ADR is that evaluation and its answer.

Every statement below about faber's code was checked against `main` at
`05e4ec0a71a5be6eb3d6c0a90b934d286d0a6ca8`. Every statement about the scale set client
was checked against [`actions/scaleset`](https://github.com/actions/scaleset) at tag
`v0.5.0` (`af394d86c0d5024225238b0209043c70193bcfe6`, 2026-10-23). A citation of the form
`scaleset:path:line` is that tag.

It changes no code. It records why discovery stays where
[ADR-0004](0004-demand-based-provisioning.md) put it, and what would reopen the question.

## Context

### How faber learns about a queued job today

There is no webhook: a host has no public endpoint
([ADR-0035](0035-jobs-borrow-git-objects-from-a-mirror-only-faber-writes.md) §1, "When it
refreshes"). Every `poll_interval` (20 s by default, `src/config.rs:337`) one cycle,
`reconcile_once` (`src/reconcile.rs:5236`), does this for each repo carrying the topic:

1. Lists the repo's runs at `queued` and `in_progress` (`src/reconcile.rs:5348-5350`,
   `src/github.rs:1884-1909`). There is no repo-wide queued-jobs endpoint, so it then
   reads every active run's jobs (`src/github.rs:1977-1978`, `src/reconcile.rs:5361-5364`).
2. From that one scan it takes:
   - **the queued jobs** whose labels a profile matches (`src/backend.rs:215-224`), with
     their run's `event`, `actor`, `triggering_actor`, `head_repository` and
     `pull_requests` (`src/github.rs:236-269`), which the gate needs
     ([ADR-0029](0029-repository-dispatch-is-opt-in-and-refusals-are-visible.md),
     [ADR-0030](0030-the-gate-is-defense-in-depth-and-a-bypass-is-detected.md),
     [ADR-0059](0059-the-gate-runs-again-when-a-job-starts.md)). The gate reads the
     authors of those runs, from both actors (`src/authorship.rs:360`) and from the run's
     pull requests, a fork's found by its head repository and branch
     (`src/authorship.rs:283-300`, `src/reconcile.rs:5375`, `src/reconcile.rs:9768`);
   - **which runner ran which job**: `harvest_executed` records, for each of faber's
     runners, the job it was given with the run's `workflow_id`, PR number, branch and
     event (`src/reconcile.rs:7886-7917`). The class a finished runner's measurements are
     filed under is keyed by `workflow_id` and job name (`src/limiter.rs:94`);
   - **claim liveness**: which jobs are still queued or running, and which have started
     on some runner ([ADR-0002](0002-reconcile-inflight-claims.md),
     `src/reconcile.rs:5371-5373`, `src/reconcile.rs:8331`);
   - **the git mirror's refresh event**: a new `push` or `pull_request` run
     (`src/reconcile.rs:5356`, `src/git_mirror.rs:1054-1070`).
3. Lists the repo's registered runners (`src/reconcile.rs:5421-5438`): the supply that
   demand provisioning weighs and that lets several hosts share one pool (ADR-0004), and
   the peers' runners (`src/reconcile.rs:5444`).
4. Mints one JIT runner per admitted claim, with the profile's labels plus any
   [ADR-0010](0010-jobs-declare-their-runner-needs.md) need labels or
   [ADR-0046](0046-jobs-declare-services-and-faber-runs-them-without-dind.md) service
   labels the job asked for (`src/github.rs:2455-2470`, `src/needs.rs:63-65`).

Separately, [ADR-0063](0063-a-claim-that-is-likely-wasted-ranks-last.md)'s waste check
reads the pull request's head SHA, state and mergeability (`src/waste.rs:122-132`), and
ADR-0059's job-start check looks at each watched runner every 2 s
(`src/reconcile.rs:5214`), searching runs and jobs over REST
(`src/reconcile.rs:10652-10675`).

The cost is bounded: GETs are ETag-conditional, a `304` does not count against the
primary rate limit (`src/github.rs:16-18`), and optional reads stop below a floor of 500
(`src/github.rs:1252`, `src/github.rs:1434-1438`). The price paid is latency: a job waits
up to one poll interval before faber sees it.

### What runner scale sets are

A runner scale set is a group of self-hosted runners that a client autoscales. The client
creates the set with a name and labels, opens a message session, and long-polls for
messages; the service holds a poll about 50 s and answers at once when there is news
(`scaleset:README.md:13-20`, `scaleset:README.md:93-97`). A message carries
`statistics` (`TotalAssignedJobs`, `TotalRunningJobs`, registered, busy and idle runners,
`scaleset:types.go:133-141`) and up to 50 job messages (`scaleset:README.md:46`) of four
types (`scaleset:types.go:15-19`):

- `JobAvailable`, with an `acquireJobUrl`. The client must acquire each one it wants,
  "or the job stays unassigned" (`scaleset:listener/listener.go:111-112`,
  `scaleset:session_client.go:258-313`).
- `JobAssigned`, `JobStarted` (adds `runnerId`, `runnerName`) and `JobCompleted` (adds
  `result`, `runnerId`, `runnerName`) (`scaleset:types.go:21-41`).

Every job message carries `runnerRequestId`, `repositoryName`, `ownerName`, `jobId` (a
string), `jobWorkflowRef`, `jobDisplayName`, `workflowRunId`, `eventName`,
`requestLabels` and four timestamps (`scaleset:types.go:47-62`).

A message is redelivered until the client deletes it (`scaleset:README.md:105-108`). The
client reports its capacity on every poll in `X-ScaleSetMaxCapacity`
(`scaleset:README.md:49`, `scaleset:session_client.go:163`). GitHub then "assigns a
pending job to any idle runner in the scale set" (`scaleset:README.md:20`). An assigned
job that no runner acquires in time is cancelled and requeued, "up to 3 times with
incremental delays" (`scaleset:README.md:116`).

The README calls the client **Public Preview** (`scaleset:README.md:3`). Its calls do not
go to the documented REST API. The client takes a registration token from
`POST /repos/{owner}/{repo}/actions/runners/registration-token`
(`scaleset:client.go:883-934`, `scaleset:client.go:1042-1060`), exchanges it at
`/actions/runner-registration` for an Actions-service admin token
(`scaleset:client.go:977-1011`), and sends everything else to that service's
`_apis/runtime/runnerscalesets` at `api-version=6.0-preview` (`scaleset:client.go:23-24`,
`scaleset:client.go:394-395`, `scaleset:session_client.go:160`). GitHub's docs describe
scale sets as a concept and through Actions Runner Controller; no page read for this ADR
documents these endpoints, their stability, or how labels match (see Validation).

## Decision

### 1. faber does not adopt runner scale sets for job discovery

Discovery stays the REST poll of ADR-0004. No config key is added. The reasons follow,
one per question the owner asked.

### 2. Labels: faber's runners cannot be expressed as a fixed set of scale sets

A JIT runner of a scale set is minted with a name and a work folder only
(`scaleset:types.go:93-96`, `scaleset:client.go:765-795`). It carries the set's labels,
fixed when the set is created (`scaleset:client.go:576-606`). faber's labels are not
fixed:

- **Need and service labels are per job.** A runner for a job that asks for
  `faber.<tool>-<v>` or a service carries that label in addition to its profile's, so
  that the job's labels are a subset of the runner's (`src/needs.rs:63-65`). Under scale
  sets every distinct combination a job declares needs a set of its own, created when the
  first such job appears. The only report on changing a set's labels says
  `UpdateRunnerScaleSet` answers 200 and changes nothing
  ([actions/scaleset#140](https://github.com/actions/scaleset/issues/140), open, no
  maintainer reply), so a new combination means a new set.
- **[ADR-0070](0070-a-repo-orders-its-own-jobs-and-a-run-s-runner-serves-only-that-run.md)'s
  run pin is per run.** `faber.run-<run id>` makes a set per run, created and deleted
  every few minutes.
- **The matching rule is not documented.** faber relies on GitHub's rule for ordinary
  self-hosted runners: a job goes to a runner whose labels include all of the job's.
  Whether a scale set matches a job by that rule, by equality, or by its name is not
  stated in the docs read; the same issue reports that jobs whose `runs-on` uses labels
  the set lacks "are never offered to the scale set and stay queued".
- **Scale sets here are per repository.** faber serves the repos of one personal account
  (`src/github.rs:2445-2448`), which has no organisation-level runners. A host would hold
  one set per served repo for each profile (the Docker profiles and the macOS VM profile
  of [ADR-0051](0051-macos-vms-start-inside-a-login-session.md)) and per need, service or
  run combination in use, each with its own long-poll session.

Multiple labels per set are supported on github.com (`scaleset:README.md:15`; on GHES
only behind a flag, `scaleset:README.md:191`), so `[faber, docker]` alone fits. The
labels faber added since ADR-0010 do not.

### 3. Messages replace little of the poll

What a cycle takes from the scan, against what a message carries:

| faber needs | In a message? | Without REST |
|---|---|---|
| A queued job and its labels | Yes: `JobAvailable`, `requestLabels`, `workflowRunId` | — |
| The run's event | Yes: `eventName` | — |
| The run's actor and triggering actor (gate) | No | Gate cannot judge |
| Head repository, head branch, pull requests (gate, fork PRs) | No; `jobWorkflowRef` gives the ref only | Gate cannot judge |
| The pull request's author, head SHA, state (gate, waste) | No | Already a separate read |
| Which runner ran which job (attribution) | Yes: `JobStarted.runnerName` | — |
| `workflow_id` and job name (class key) | No `workflow_id`; `jobDisplayName` only | Class keys change |
| REST job id (claims are keyed by it) | `jobId` is a string; that it is the REST id is unverified | Unknown |
| Supply across hosts (ADR-0004) | Per set only: `statistics` | Unknown for shared pools |
| Mirror refresh on a new push or PR run | Yes, for jobs routed to faber's sets: `eventName`, `workflowRunId` | — |

So the gate still reads the run over REST before it can mint, as it does today, and the
waste check and ADR-0059's job-start judgement still read the pull request and the run.
What a message would save is the run and job listing, which ETags already make cheap. A
partial adoption, such as taking only `JobStarted` as ADR-0059's job-start signal, is not
available: messages exist only for runners that belong to a scale set.

### 4. Admission: scale sets assign by count, faber admits by fit and by rank

faber decides which claim gets a runner: the memory and CPU gates, the per-class caps,
[ADR-0036](0036-an-operator-can-put-repos-ahead-in-the-admission-queue.md)'s priority
repos, [ADR-0057](0057-an-operator-ranks-claims-by-rules-a-pull-request-cannot-meet.md)'s
ranks, ADR-0063's waste tier and the gate. Claims can wait in admission for minutes.

- **`maxCapacity` is a count.** The listener sends one number per poll
  (`scaleset:listener/listener.go:160-163`). A heavy class and a light class cost the
  same there. A number set high gets jobs assigned that faber then holds; a number set
  low leaves jobs faber could run with no assignment.
- **An assignment times out.** A job assigned and not taken in time is requeued, up to
  three times (`scaleset:README.md:116`); what happens after the third is not stated. A
  claim parked in admission past that window would churn, or worse. So faber could only
  acquire a job at the moment it admits and mints. That makes `AcquireJobs` the admission
  step, which is possible in principle: faber would pick which `JobAvailable` to acquire.
  But whether an unacquired `JobAvailable` is offered again later is an open question on
  the client's own tracker
  ([actions/scaleset#107](https://github.com/actions/scaleset/issues/107), open, no
  maintainer reply), so a claim faber declines now might never come back.
- **Runners are still not pinned to jobs.** An acquired job goes to any idle runner of the
  set (`scaleset:README.md:20`), as with today's JIT runners. ADR-0002, ADR-0017 and
  ADR-0030's not-pinned machinery stays, and ADR-0070's run pin, the one pin GitHub
  allows, is lost (§2).
- **Several hosts (ADR-0004).** Today hosts share a repo's pool through GitHub's runner
  list. Under scale sets they share one set (two sessions on one set) or keep one set
  each with the same labels. The client maps a `409` to `ConflictError`
  (`scaleset:errors.go:262-263`); whether a second session is refused is not documented,
  and #107 reports two sessions on same-labelled sets where "the other received nothing".
- **Restarts ([ADR-0011](0011-adopt-in-flight-work-across-restarts.md)).** Redelivery of
  unacknowledged messages suits a restart. But the sets themselves become state faber
  owns on GitHub: created at first use, found again after a restart, and never deleted
  while a runner of theirs runs. The example deletes its set on shutdown
  (`scaleset:examples/dockerscaleset/main.go:98`), which faber's adopt-across-restarts
  model cannot copy.
- **The preview status under a self-updating fleet.** The endpoints are an internal
  service at a preview API version (§Context). If GitHub changes them, every host breaks
  at once, whatever faber release it runs, and no release faber ships reaches a follower
  sooner than its maturity wait (AGENTS.md, "Shipping a fix reaches more than this
  machine"). So the REST poll would have to stay as the fallback on every host, and an
  adoption would delete nothing.

### 5. Auth: the grant already covers it, but adds a credential faber does not hold today

For repository runners a fine-grained token needs Administration: read and write
([GitHub docs](https://docs.github.com/en/actions/tutorials/use-actions-runner-controller/authenticate-to-the-api)),
which every host's token already carries (ADR-0027's *Always* row,
`src/credential.rs:1151-1158`; `Permission::Administration` is read and write,
`src/credential.rs:1017-1020`). No new permission is needed.

Two things change all the same. faber would mint registration tokens, which it never does
today (it mints JIT configs, `src/github.rs:2455-2470`). And it would hold a third
credential, the Actions-service admin token the client exchanges a registration token for
(`scaleset:client.go:977-1011`, `scaleset:client.go:1083-1128`), outside the token store
and the audited write path of `src/credential.rs` and `src/github.rs`. And there is no
Rust client: faber would carry its own implementation of an undocumented protocol whose
only reference is the Go client.

### 6. What would reopen this

Any one of these makes a fresh evaluation worth doing:

1. GitHub documents the scale set endpoints as part of its REST API, or drops the
   preview label from them.
2. GitHub documents how a scale set matches `runs-on`, and lets a JIT runner of a set
   carry labels of its own, so need, service and run labels can be expressed.
3. GitHub ships a documented push or long-poll channel for queued jobs of ordinary
   self-hosted runners, carrying the run's actor, head repository and pull requests.
4. The 20 s poll is shown to cost real time: ADR-0056's `pickup` phase shows jobs
   waiting on discovery for long enough to matter, and a shorter `poll_interval` cannot
   fix it within the rate budget.

## Consequences

- Nothing changes on any host. faber keeps polling, and every ADR built on the scan
  (ADR-0002, ADR-0004, ADR-0030, ADR-0035, ADR-0059, ADR-0063, ADR-0070) stands as is.
- faber keeps the latency of one poll interval. An operator who wants less sets a shorter
  `poll_interval`, which ETags make cheap while nothing changes.
- faber carries no dependency on a preview service, no second credential, and no
  per-repo state on GitHub that it must create and clean up.
- No GitHub feature request is filed (the owner's choice). §6 is the record of what such
  a request would need to ask for.

## Alternatives considered

- **Adopt scale sets for Docker jobs without need labels, behind an off-by-default key.**
  Rejected. It covers only jobs that declare nothing, still needs the REST poll for the
  gate and for every other job, runs two discovery paths side by side, and puts every host
  that turns it on behind a preview API that can change without a faber release.
- **A spike first: run the example scaler against a sandbox repo (`owner/demo`) and
  measure.** Not chosen now, because the answers to §2 and §4 do not depend on it: per-job
  labels, per-run pins and gate facts are missing from the protocol as written. Worth
  doing once a trigger in §6 fires. What it would measure is under Validation.
- **Use the message API only as a wake-up for the REST poll.** Rejected for the same
  reason as a partial adoption (§3): messages flow only for runners inside a scale set,
  so faber's own JIT runners produce none.
- **File the feature request.** The owner chose not to.

## Validation

None of these were verified for this ADR. A spike after a §6 trigger answers them:

- How a scale set matches a job's `runs-on`: subset, equality, or name. Whether
  `self-hosted` is added implicitly.
- Whether a job is offered to both a scale set and ordinary self-hosted runners that
  carry the same labels, and which wins.
- What happens to a `JobAvailable` that is not acquired: offered again, or stranded (#107).
- What happens after the third requeue of an assignment no runner took.
- Whether a second session on one set is refused with `409`, and how two sets with the
  same labels share jobs.
- Whether `jobId` in a message is the REST job id.
- Whether message polls count against the REST rate limit.
- Whether scale set runners appear in `GET /repos/{owner}/{repo}/actions/runners`, which
  the stale-runner sweep and peer counting read.
