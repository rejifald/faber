//! Which job ran on this runner?
//!
//! A JIT runner is *not* job-pinned: faber mints it for a specific job, but GitHub
//! dispatches whichever queued job it likes to the freshly-registered runner. The
//! names come apart routinely — observed live, consecutive runs executed a job
//! other than the one their runner was named for. The autolimiter used to feed
//! each run's measured memory into the class of the job the runner was *minted*
//! for, so a lint class absorbed an E2E job's footprint and learned caps drifted far
//! above anything those jobs really use (a small job learned a runner peak of many
//! GiB). Inflated caps then trip the escalation guard and exhaust the
//! budget, which is what parks every other claim. Attribution therefore keys on
//! GitHub's own `job.runner_name`, harvested each discovery cycle.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::sync::Mutex;
use tracing::warn;

use crate::audit::now_ms;
use crate::github::{Github, GithubError, Job, WorkflowRun, ACTIVE_STATUSES};
use crate::limiter::class_key;

/// The job GitHub actually dispatched to one of faber's runners — enough to build
/// the autolimiter's class key and human label for it, and the identity an
/// in-flight row shows for the slot it occupies (see `reconcile::Occupant`).
#[derive(Debug, Clone, Default)]
pub(crate) struct ExecutedJob {
    pub(crate) job_id: u64,
    pub(crate) workflow_id: u64,
    pub(crate) workflow_name: Option<String>,
    pub(crate) job_name: String,
    /// The run's same-repo PR, head branch and triggering event, read off the
    /// run the job was harvested with, in `reconcile::Claim`'s shapes.
    pub(crate) pr: Option<u64>,
    pub(crate) branch: Option<String>,
    pub(crate) event: String,
    /// When this mapping was harvested, so the map can be bounded by age.
    pub(crate) seen_ms: u64,
}

/// Runner name → the job GitHub says it was handed.
pub(crate) type Harvest = HashMap<String, ExecutedJob>;

/// How long a runner→job mapping is kept. Only needs to outlive one job (a runner
/// takes exactly one), with slack for a long job plus its teardown.
pub(crate) const EXECUTED_TTL: Duration = Duration::from_secs(4 * 60 * 60);

/// How many recently changed runs a direct runner→job lookup reads the jobs of,
/// so a busy repo bounds what one miss costs in API calls.
const EXECUTED_LOOKUP_RUNS: usize = 10;

/// Clock slack on a direct lookup's "changed since admission" bound: GitHub's
/// `updated_at` and this host's clock need not agree to the second.
const EXECUTED_LOOKUP_SLACK: Duration = Duration::from_secs(60);

/// The learner class of a job GitHub named, and its human label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Class {
    /// The autolimiter's key ([`class_key`]).
    pub(crate) key: String,
    /// `repo · workflow · job` ([`job_label`]).
    pub(crate) label: String,
}

/// The human label for a job: `repo · workflow · job`. One shape, one function,
/// because a decision line and its outcome line are meant to be greppable by the
/// same string — two independently-formatted "labels" that differ by a token are
/// exactly the sort of thing that makes a log searchable only by accident.
pub(crate) fn job_label(repo: &str, workflow: Option<&str>, job_name: &str) -> String {
    format!("{repo} · {} · {job_name}", workflow.unwrap_or("workflow"))
}

/// Fold this cycle's scan into the runner→executed-job map, then drop mappings past
/// [`EXECUTED_TTL`] so it tracks the live working set instead of growing forever.
///
/// A job carries its `runner_name` from the moment GitHub dispatches it, so a run
/// lasting longer than one poll interval is always captured before its runner tears
/// down. Only faber's own runners are recorded — a peer's or a human's runner is not
/// ours to learn from.
pub(crate) fn harvest_executed(map: &mut Harvest, runs: &[(WorkflowRun, Vec<Job>)], now: u64) {
    for (run, jobs) in runs {
        for job in jobs {
            let Some(runner) = job.runner_name.as_deref() else {
                continue; // still queued — no runner assigned yet
            };
            if !runner.starts_with("faber-") {
                continue;
            }
            map.insert(
                runner.to_string(),
                ExecutedJob {
                    job_id: job.id,
                    workflow_id: run.workflow_id,
                    workflow_name: run.name.clone(),
                    job_name: job.name.clone(),
                    pr: run.pull_requests.first().map(|p| p.number),
                    branch: run.head_branch.clone(),
                    event: run.event.clone(),
                    seen_ms: now,
                },
            );
        }
    }
    let ttl = EXECUTED_TTL.as_millis() as u64;
    map.retain(|_, e| now.saturating_sub(e.seen_ms) <= ttl);
}

/// The job `runner` was handed and the class its measurements belong to, when the
/// harvest names one.
fn executed_class(map: &Harvest, repo: &str, runner: &str) -> Option<(u64, Class)> {
    let e = map.get(runner)?;
    Some((
        e.job_id,
        Class {
            key: class_key(repo, e.workflow_id, &e.job_name),
            label: job_label(repo, e.workflow_name.as_deref(), &e.job_name),
        },
    ))
}

/// The job GitHub actually dispatched to `runner`, or `None` when that is
/// unknown.
///
/// The map is fed by the discovery scan, which a short job can beat: a runner
/// that took a job and exited between two scans is not in it yet, and a run
/// that went from queued to completed in that gap never reaches the scan at
/// all (it lists active runs only). So a miss asks GitHub itself, once, over
/// the runs that changed since `since_ms` (the runner's admission).
pub(crate) async fn look_up(
    gh: &Github,
    harvest: &Mutex<Harvest>,
    repo: &str,
    runner: &str,
    since_ms: u64,
) -> Option<(u64, Class)> {
    if let Some(found) = executed_class(&*harvest.lock().await, repo, runner) {
        return Some(found);
    }
    let runs = match runs_changed_since(gh, repo, since_ms).await {
        Ok(runs) => runs,
        Err(e) => {
            warn!("runner {runner}: cannot ask GitHub which job it ran: {e}");
            return None;
        }
    };
    let mut map = harvest.lock().await;
    harvest_executed(&mut map, &runs, now_ms());
    executed_class(&map, repo, runner)
}

/// The runs (with their jobs) GitHub last changed at or after `since_ms`, newest
/// first and at most [`EXECUTED_LOOKUP_RUNS`] of them, for a direct [`look_up`]. A
/// job starting or finishing updates its run, so a run untouched since the runner
/// was admitted cannot hold its job.
async fn runs_changed_since(
    gh: &Github,
    repo: &str,
    since_ms: u64,
) -> Result<Vec<(WorkflowRun, Vec<Job>)>, GithubError> {
    let floor = since_ms.saturating_sub(EXECUTED_LOOKUP_SLACK.as_millis() as u64);
    let mut runs: Vec<WorkflowRun> = Vec::new();
    for status in ACTIVE_STATUSES.iter().chain(&["completed"]) {
        runs.extend(gh.runs_with_status(repo, status).await?);
    }
    let mut ids = HashSet::new();
    runs.retain(|r| {
        ids.insert(r.id)
            && r.updated_at
                .as_deref()
                .and_then(crate::retry::parse_rfc3339_to_ms)
                .is_some_and(|at| at >= floor)
    });
    runs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    runs.truncate(EXECUTED_LOOKUP_RUNS);
    let mut out = Vec::with_capacity(runs.len());
    for run in runs {
        let jobs = gh.run_jobs(repo, run.id).await?;
        out.push((run, jobs));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reconcile::tests::{fanout_run, spawn_routed_api};

    #[test]
    fn attribution_keys_on_the_job_the_runner_actually_ran() {
        // Live-observed scrambling: the runner minted for job 2 was handed job 1.
        // Learning must land on job 1's class, not job 2's.
        let mut map = HashMap::new();
        let runs = vec![fanout_run(&[(1, "completed", Some("faber-2-100"))])];
        harvest_executed(&mut map, &runs, 1_000);
        let (ran, Class { key, label }) =
            executed_class(&map, "owner/demo", "faber-2-100").expect("mapping harvested");
        assert_eq!(key, class_key("owner/demo", 900, "job1"));
        assert_eq!(label, "owner/demo · workflow · job1");
        assert_eq!(ran, 1);
    }

    #[test]
    fn attribution_is_absent_for_an_unknown_or_foreign_runner() {
        let mut map = HashMap::new();
        // A queued job has no runner; a non-faber runner is not ours to learn from.
        let runs = vec![fanout_run(&[
            (1, "queued", None),
            (2, "completed", Some("gh-hosted-7")),
        ])];
        harvest_executed(&mut map, &runs, 1_000);
        assert!(map.is_empty());
        // An unmapped runner yields no attribution, so its run is kept out of the
        // learner rather than attributed to the job it was minted for.
        assert!(executed_class(&map, "owner/demo", "faber-9-100").is_none());
    }

    /// The October 2026 miss: a runner minted for one job took an older job of its
    /// run, ran it in seconds, and exited before the next scan, so the scan-fed map
    /// had nothing and the run went down as the minted-for job's. A miss asks GitHub
    /// over the runs changed since admission, and only those.
    #[tokio::test]
    async fn attribution_asks_github_when_the_runner_beat_the_scan() {
        let (base, seen) = spawn_routed_api(|req| match req {
            r if r.contains("/actions/runs?status=completed") => (
                "200 OK",
                r#"{"workflow_runs":[
                    {"id":41,"event":"release","workflow_id":900,"name":"Release",
                     "repository":{"full_name":"owner/demo","private":true},
                     "updated_at":"2026-03-02T10:01:30Z"},
                    {"id":7,"event":"push","workflow_id":901,"name":"CI",
                     "repository":{"full_name":"owner/demo","private":true},
                     "updated_at":"2026-03-02T04:00:00Z"}]}"#,
            ),
            r if r.contains("/actions/runs?status=") => ("200 OK", r#"{"workflow_runs":[]}"#),
            r if r.contains("/actions/runs/41/jobs") => (
                "200 OK",
                r#"{"jobs":[
                    {"id":671,"name":"build","status":"completed",
                     "runner_name":"faber-904-100"},
                    {"id":904,"name":"test","status":"queued"}]}"#,
            ),
            _ => ("404 Not Found", r#"{"message":"Not Found"}"#),
        })
        .await;
        let (gh, map) = (Github::at(base), Mutex::new(Harvest::new()));
        let admitted = crate::retry::parse_rfc3339_to_ms("2026-03-02T10:00:00Z").unwrap();

        let (ran, Class { key, label }) =
            look_up(&gh, &map, "owner/demo", "faber-904-100", admitted)
                .await
                .expect("found by asking GitHub");
        assert_eq!(ran, 671);
        assert_eq!(key, class_key("owner/demo", 900, "build"));
        assert_eq!(label, "owner/demo · Release · build");
        let asked = seen.lock().unwrap().clone();
        assert!(
            !asked.iter().any(|r| r.contains("/runs/7/jobs")),
            "a run untouched since admission is not read: {asked:?}"
        );

        // The answer is kept, so asking again costs nothing.
        let before = seen.lock().unwrap().len();
        assert!(look_up(&gh, &map, "owner/demo", "faber-904-100", admitted)
            .await
            .is_some());
        assert_eq!(seen.lock().unwrap().len(), before);
    }

    /// A runner no job names stays unattributed after the lookup, rather than
    /// falling back to the job it was minted for.
    #[tokio::test]
    async fn attribution_stays_absent_when_github_names_no_job() {
        let (base, _seen) = spawn_routed_api(|_| ("200 OK", r#"{"workflow_runs":[]}"#)).await;
        let (gh, map) = (Github::at(base), Mutex::new(Harvest::new()));
        assert!(look_up(&gh, &map, "owner/demo", "faber-9-100", 0)
            .await
            .is_none());
    }

    #[test]
    fn attribution_map_is_bounded_by_ttl() {
        let mut map = HashMap::new();
        let runs = vec![fanout_run(&[(1, "completed", Some("faber-1-100"))])];
        harvest_executed(&mut map, &runs, 1_000);
        assert_eq!(map.len(), 1);
        // A later cycle with nothing new ages the stale mapping out.
        let ttl = EXECUTED_TTL.as_millis() as u64;
        harvest_executed(&mut map, &[], 1_000 + ttl);
        assert_eq!(map.len(), 1, "still inside the TTL");
        harvest_executed(&mut map, &[], 1_001 + ttl);
        assert!(map.is_empty(), "past the TTL");
    }
}
