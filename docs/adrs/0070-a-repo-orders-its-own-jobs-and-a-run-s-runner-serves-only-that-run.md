---
title: A repo orders its own jobs, and a run's runner serves only that run
type: adr
status: accepted
date: 2026-12-04
owner: rejifald
---

# ADR-0070: A repo orders its own jobs, and a run's runner serves only that run

## Status

accepted (2026-12-25). Proposed on 2026-12-04, after the owner chose the direction: a repo
declares the order of its own jobs, and faber follows it. The rest of this ADR is the design
that direction needs. The owner accepted it as written. The run label of decision 1 is built;
[rejifald/faber#232](https://github.com/rejifald/faber/issues/232) holds the breakdown.

Every statement below about faber's code was checked against `main` at
`6c6eaa361175bc062ff7b88f1d3ee1fb6c2b9cdd`.

It amends three points of
[ADR-0057](0057-an-operator-ranks-claims-by-rules-a-pull-request-cannot-meet.md), which
is still proposed:

- Its last alternative, "Pinning runners to their job … Not available". A runner can be
  pinned to its *run*, and that is enough (decision 1).
- Its first alternative and §6, which reject an order declared in the repo as
  PR-reachable. An order read only from the default branch is not (decision 2).
- Where the order of one repo's jobs lives. It moves from the host config to the repo.
  The order *between* repos stays the operator's
  ([ADR-0036](0036-an-operator-can-put-repos-ahead-in-the-admission-queue.md), and
  ADR-0057's `repo` rules).

It builds on [ADR-0010](0010-jobs-declare-their-runner-needs.md) (need labels),
ADR-0036 (the priority tier), ADR-0059 §3 (the gate reads the pull request) and
[ADR-0063](0063-a-claim-that-is-likely-wasted-ranks-last.md) (the waste tier).

## Context

### Within one repo, admission does not decide which job runs

faber mints a JIT runner per queued job, and GitHub hands that runner any queued job of
the repo whose labels it carries (ADR-0057, Context §2; the `executed_job_id` field,
`src/audit.rs:65-70`). ADR-0057 drew the consequence: within one repo a rank "does not
reorder jobs that share labels".

Measured on one host over the seven days to 2026-12-04, from its
`/Library/Logs/faber/audit.jsonl`:

- One private repo wrote 949 of the host's 989 `outcome` records. The contest for that
  host's capacity is between one repo's own jobs: the case ADR-0036 and ADR-0057 cannot
  order.
- 481 of those 949 carry `executed_job_id`, which faber writes only when the job a runner
  ran differs from the one it was minted for.
- Twelve of the most recent such pairs, looked up through the API: in all twelve, the job
  that ran belonged to a different workflow run. A runner minted for one pull request's
  `verify` ran another pull request's visual shard.

So ranking that repo's claims changes *when* the repo gets a runner, not *which* of its
runs uses it. Sizing is not the problem here:
[#118](https://github.com/rejifald/faber/issues/118) measured about 70% of runs taking
another job than their runner was minted for, and found the jobs that swap to be siblings
of about the same size.

### Only the repo knows which of its runs matters most

What should run first changes every few minutes, and the repo's own tooling knows it, not
the host: a fix that turns the default branch green again, a release promotion, the few
pull requests a merge tool has reviewed and is about to merge. A merge tool that meters
CI, granting runs to a few pull requests at a time, nearest a merge first, loses its order
at the runner. Its runs queue behind every run that arrived before them.

ADR-0036 and ADR-0057 keep all ranking in the host config, because a pull request could
use anything it can write to promote itself. faber reads `.faber/config.toml` at the
run's own ref (`src/drift.rs:595-608`): for a pull request its merge commit, or its head
commit for a fork's or when the merge ref is gone (`src/github.rs:312-330`,
`src/drift.rs:647-657`). Either way it is the pull request's own code, so a rank kept there
would be the pull request's to set.

## Decision

### 1. A job can tie its runner to its run

A job may carry one label of the form `faber.run-<run id>`:

```yaml
runs-on: [faber, docker, "faber.run-${{ github.run_id }}"]
```

- GitHub evaluates `runs-on` with the `github` context (its context-availability table
  lists `github, needs, strategy, matrix, vars, inputs` for `jobs.<job_id>.runs-on`), and
  a re-run keeps the run's `github.run_id`.
- faber accepts the label when `<run id>` is the id of the run the job belongs to, and
  registers the runner with it, as it does a declared need
  (`src/reconcile.rs:6717-6721`). GitHub gives a job only to a runner that carries all of
  its labels, so no other run's labelled job can land on that runner. The runner still
  carries its profile's labels, so it can take any of the repo's jobs that carry no run
  label, whatever run they belong to. The pin holds only once every job of the repo on
  that profile carries the label.
- A `faber.run-*` label that names another run is refused, with the reason, like any
  need faber cannot honour.
- Today the label parses as a need for a tool called `run` at version `<run id>`
  (`src/needs.rs:78-100`), which no image serves, so the job is refused. The change is in
  `needs.rs`: this one shape is recognised before the tool lookup, asks nothing of the
  image, and never counts as a tool.
- No key turns it on. A job without the label is unchanged.
- The job's own id cannot be used: `runs-on` has no `job` context. The run is the finest
  pin GitHub allows, and it is enough, because only jobs of the same run can still swap.

### 2. A repo declares the order of its own jobs, on its default branch

`.faber/order.toml`, read from the tip of the repo's default branch and nowhere else:

```toml
[[order]]                  # first: a fix that turns the default branch green
label = ["ci:fix"]

[[order]]                  # second: a release promotion
event    = ["workflow_dispatch"]
workflow = [".github/workflows/promote.yml"]

[[order]]                  # third: what the repo's merge tool is spending CI on
label = ["ci:next"]
```

- **A rule's position is its rank,** as in ADR-0057 §1. The first rule is the highest, a
  claim takes the rank of the first rule it matches, and a claim that matches none ranks
  below every rule. A rule must state at least one field, and it matches when every
  field it states matches.
- **Fields:**
  - `label`: label names on the pull request a `pull_request` run belongs to: the pull
    requests the gate already reads for that run (decision 4). It never matches a run of
    any other event. Adding a label needs triage access to the base repo, which a fork's
    author does not have.
  - `event`: the run's event, matched exactly.
  - `workflow`: the path of the run's workflow file. faber's `WorkflowRun` does not keep
    it yet; the API returns it as `path`.
  - `branch`: the run's `head_branch`.

  `branch` never matches a run whose event starts with `pull_request` or is
  `workflow_run`, for ADR-0057 §1's reason: the pull request's author chose that name, and
  a `workflow_run` run inherits it. `workflow` never matches a run whose event starts with
  `pull_request`, because for those the workflow file comes from the pull request's head
  (ADR-0057, Context §1). A `workflow_run` run's file comes from the default branch, so
  `workflow` may match it. A rule that names either field together with an event it can
  never match is refused when the file is read.
- **Never from a pull request.** faber reads the file at the default branch's tip, not at
  the run's ref, so a pull request that edits it changes nothing until it merges. It is a
  file of its own, not a section of `.faber/config.toml`: that file is read at the run's
  ref, and `RepoConfig` refuses unknown fields (`src/config.rs:3275`), so a section added
  there would make the whole file malformed on every host that has not upgraded, and the
  repo's drift override would fall back to the global policy (`src/drift.rs:595-599`).
- **Cached** per repo for ten minutes, read conditionally (ETag). A missing, unreadable or
  malformed file means no order: the repo's claims queue in arrival order, as today, and
  the operator is told once per change of state.
- **Off unless the operator follows the repo:** `[autolimit] follow_repo_order =
  ["owner/repo"]`, matched like `priority_repos`. Absent, nothing changes (AGENTS.md: a
  feature ships off).

### 3. A repo's order only reorders the places its own claims hold

Today the head is the oldest priority claim, else the oldest claim not demoted as likely
wasted, else the oldest demoted one (`src/limiter.rs:2894-2910`).

After this ADR the operator's tiers still pick the place: the head is found as today.
When its repo is followed, the claim at that place becomes that repo's best waiting claim
of the same tier: the lowest order rank, then the oldest ticket. When the claim that took
the place is admitted, it gives its ticket to the claim whose place it took. The place
used up is then the repo's oldest, and the repo's waiting claims keep its remaining
places, in its order. Without that exchange the oldest claim would keep the head, and its
repo would take it again and again ahead of another repo's older claim. The admitted claim
then carries the place's ticket. A claim demoted right after admission re-queues on the
ticket its admission carries (ADR-0063 section 5, `src/reconcile.rs:6991-6992`), so that
must be the place's ticket, which left the queue with the admission, and never the one it
gave away, which a waiting claim now holds.

- A repo cannot take a place from another repo's claim. Its order decides only which of
  its own claims holds each place its claims already hold.
- The waste tier keeps ticket order (ADR-0063 §5).
- Every gate still applies, and nothing is pre-empted (ADR-0057 §3). A head that does not
  fit still waits, and a smaller claim may still fit beside its set-aside.
- The Docker admission queue only. macOS VM jobs have no queue order today (ADR-0057,
  Context §3); they can follow a repo's order once ADR-0057 §4 gives them a queue.

Within the repo this is exact only for jobs that carry decision 1's label. A job without
it can still be handed to a runner minted for another of the repo's runs.

### 4. Labels come from the read the gate already makes

For every `pull_request` run the gate reads the run's pull requests
(`src/authorship.rs:253-266`), or, for a fork's run, which names none, the pull requests
found from its head (`src/authorship.rs:257-258`, `src/github.rs:2259-2280`). The single
read is ETag-cached (`src/github.rs:2241-2251`), so a changed pull request returns a fresh
body and an unchanged one costs a `304`. The labels are in both responses, but `Pull`
(`src/github.rs:614`) does not keep them. It gains `labels`,
and a claim takes its order rank when it queues, from that read.

- A label added after a run's jobs queued does not move them. A merge tool adds its label
  before the push or re-run that starts the run.
- A label removed while a run's jobs wait does not demote them either. The tool removes
  it once the run has its verdict.

### 5. It says why a claim waits

A claim held behind its own repo's order reads `queued behind <repo> order rule <n>`, the
shape of ADR-0057 §5, in the dashboard and the audit log, and `GET /api/state` shows each
waiting claim's order rank.

## Consequences

- **Rollout is faber first, the repo second.** A host without decision 1 refuses a job
  that carries `faber.run-*`, so every host serving a repo must run a release with it
  before a workflow adds the label. `.faber/order.toml` can land at any time: a host
  without decision 2 never reads it. A repo gets the pin only once every workflow whose
  jobs run on that profile adds the label. Until then its unlabelled jobs can still take
  a labelled run's runners.
- **A runner tied to a run that is cancelled before the runner starts a job can take only
  a job of the repo that carries no run label.** In a repo where every job on that
  profile carries one, it idles until faber reclaims it
  ([ADR-0017](0017-a-reclaim-asks-the-runner.md)). A cancelled run can cost one wasted
  container start per runner minted for it.
- **A stale label ranks only its own repo's runs.** A merge tool that stops while holding
  labels keeps those pull requests' later runs at the front of that repo's places until
  the tool or a person removes them.
- **It does not settle #118.** Jobs of one run can still swap, and #118 found the jobs
  that swap to be about the same size anyway.
- **API cost:** one conditional read of `.faber/order.toml` per followed repo every ten
  minutes. Labels cost no new read.
- **ADR-0057** keeps its tiers between repos and its event rules across the host. Within a
  followed repo, the repo's order takes the place of any per-job rule the operator would
  otherwise write.

## Alternatives considered

- **Operator rules only (ADR-0057 as proposed).** The operator cannot know which pull
  request is nearest a merge, and that changes every few minutes.
- **An order in `.faber/config.toml`, read at the run's ref.** PR-reachable: any pull
  request could put itself first (ADR-0036, ADR-0057).
- **An `[[order]]` section in `.faber/config.toml`, read at the default branch.** One file
  read at two refs, and a repo that added the section before its hosts upgraded would lose
  its drift override.
- **An operator key that ranks by label (`priority_labels`).** It puts one repo's policy in
  every host's config, restated on each.
- **A merge tool calling faber's control API.** It reaches one host, and a repo is served
  by several.
- **Ranking by label without the run label.** Measured above: on the host measured, half of
  that repo's runners ran another job than the one they were minted for, and every one
  looked up ran a job of another run.
- **Pinning per job.** `runs-on` has no `job` context.

## Validation

- Unit: `needs` accepts `faber.run-<id>` only for the job's own run, registers it on the
  runner, and refuses another run's id. The head swap reorders only within one repo and
  one tier, never across repos, and leaves the waste tier in ticket order. With repo X
  holding tickets 1, 3 and 4 and repo Y ticket 2, X's best claim is admitted first, then
  Y's, then X's other two in X's order. A claim admitted through the swap and then demoted
  re-queues on the place's ticket, and the claim it gave its own ticket to keeps its tier and
  its place. The order file's refusals: an empty rule,
  `workflow` or `branch` with a pull-request event.
- On a host: once a followed repo adds the run label to every job on the profile,
  `outcome` records whose `executed_job_id` belongs to another run fall to zero, and a run
  matched by the repo's first rule starts ahead of the repo's older unmatched runs.
