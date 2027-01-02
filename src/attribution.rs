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
//!
//! The answer is one value, [`RanJob`]. Every run asks for it the same way, when it
//! ends ([`ran_job`]): a fresh one, one adopted after a restart, a container or a
//! macOS VM. Everything that names the job of a finished run reads it, from the run
//! itself or off its `outcome` line ([`RanJob::from_line`]).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::audit::now_ms;
use crate::docker::RunReport;
use crate::github::{Github, GithubError, Job, WorkflowRun, ACTIVE_STATUSES};
use crate::limiter::class_key;
use crate::reconcile::WIDE_SEARCH_WINDOW;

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

/// `(repo, runner name)` → the job GitHub says that runner was handed. Read with
/// [`taken_by`]. The repo is part of the key because a runner is registered on one
/// repo, and only that repo's jobs can say what it ran: a runner of the same name
/// on another repo is another runner.
pub(crate) type Harvest = HashMap<(String, String), ExecutedJob>;

/// The job `runner`, registered on `repo`, was handed, when the harvest names one.
pub(crate) fn taken_by<'a>(map: &'a Harvest, repo: &str, runner: &str) -> Option<&'a ExecutedJob> {
    map.get(&(repo.to_string(), runner.to_string()))
}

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
pub struct Class {
    /// The autolimiter's key ([`class_key`]).
    pub key: String,
    /// `repo · workflow · job` ([`job_label`]).
    pub label: String,
}

/// Which job ran on a runner, as far as faber knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RanJob {
    /// The job the runner was minted for.
    minted_for: u64,
    ran: Ran,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ran {
    /// The job it was minted for: GitHub names the runner on it.
    Minted(Class),
    /// Another job, by id. Its class is `None` only when read off an audit line,
    /// which carries the class and the label in fields of their own.
    Other(u64, Option<Class>),
    /// Taken to be the job it was minted for, with nothing from GitHub to say so:
    /// not asked, no answer, or no job names the runner. The outcome names that
    /// job, and nothing may be learned from the run.
    Assumed,
    /// faber stopped the runner at job start and never found the job GitHub had
    /// handed it (#103). The job it was minted for ran elsewhere, so the outcome
    /// is the runner's alone.
    Unknown,
}

impl RanJob {
    /// The job `minted_for`, on faber's word alone: what a run is until GitHub was
    /// asked about it.
    pub fn assumed(minted_for: u64) -> Self {
        Self {
            minted_for,
            ran: Ran::Assumed,
        }
    }

    /// The job it was minted for, with GitHub's word that it ran.
    #[cfg(test)]
    pub(crate) fn confirmed(minted_for: u64, class: Class) -> Self {
        Self {
            minted_for,
            ran: Ran::Minted(class),
        }
    }

    /// The answer an `outcome` line carries, from its `job_id`, `executed_job_id`
    /// and `job_unknown`: the one place those three fields are read. A line does
    /// not say whether GitHub confirmed the minted job, so that one reads back as
    /// assumed; the line's `class` is what says the run was learned from.
    pub fn from_line(job_id: u64, executed_job_id: Option<u64>, job_unknown: Option<bool>) -> Self {
        let ran = match executed_job_id {
            _ if job_unknown == Some(true) => Ran::Unknown,
            Some(ran) if ran != job_id => Ran::Other(ran, None),
            _ => Ran::Assumed,
        };
        Self {
            minted_for: job_id,
            ran,
        }
    }

    /// The job the runner was minted for: the `job_id` of the outcome line, and
    /// the claim's key. Not the job to show; that is [`Self::job_id`].
    pub fn minted_for(&self) -> u64 {
        self.minted_for
    }

    /// The job to show as the one that ran, or `None` when faber cannot name one.
    pub fn job_id(&self) -> Option<u64> {
        match self.ran {
            Ran::Minted(_) | Ran::Assumed => Some(self.minted_for),
            Ran::Other(job, _) => Some(job),
            Ran::Unknown => None,
        }
    }

    /// The job that ran when it is not the one the runner was minted for: the
    /// line's `executed_job_id`.
    pub fn other(&self) -> Option<u64> {
        match self.ran {
            Ran::Other(job, _) => Some(job),
            _ => None,
        }
    }

    /// Whether faber cannot say which job ran: the line's `job_unknown`.
    pub fn is_unknown(&self) -> bool {
        self.ran == Ran::Unknown
    }

    /// Whether the outcome is the minted job's, so that what the claim knows about
    /// that job describes the run.
    pub fn is_minted(&self) -> bool {
        matches!(self.ran, Ran::Minted(_) | Ran::Assumed)
    }

    /// The class of the job that ran, when GitHub named the job: the only class a
    /// run's measurements may be learned into.
    pub fn class(&self) -> Option<&Class> {
        match &self.ran {
            Ran::Minted(class) => Some(class),
            Ran::Other(_, class) => class.as_ref(),
            Ran::Assumed | Ran::Unknown => None,
        }
    }

    /// The label of the job to show, given the claim's label for the minted job.
    pub fn label(&self, minted: Option<&str>) -> Option<String> {
        match self.class() {
            Some(class) => Some(class.label.clone()),
            None if self.is_minted() => minted.map(str::to_string),
            None => None,
        }
    }
}

/// How a run ended, for what may be asked about it and learned from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunEnd {
    /// faber stopped the runner at job start (ADR-0059 §6). It took a job, which
    /// need not be the one it was minted for, and ran none of it.
    StoppedAtStart,
    /// Reclaimed idle: it ran no job, so there is none to ask about.
    Reclaimed,
    /// It hit the lifetime cap, or its running container was lost: it may well have
    /// taken a job, but whatever it ran is not representative of its class.
    CutShort,
    /// The backend failed, and not by losing a running container: as far as faber
    /// knows, before a job could run.
    FailedToStart,
    /// It ran its job to an end.
    Finished,
}

impl RunEnd {
    pub(crate) fn of(report: &RunReport, stopped_at_start: bool) -> Self {
        if stopped_at_start {
            Self::StoppedAtStart
        } else if report.reclaimed {
            Self::Reclaimed
        } else if report.timed_out || (report.infra_error && report.lost) {
            Self::CutShort
        } else if report.infra_error {
            Self::FailedToStart
        } else {
            Self::Finished
        }
    }
}

/// A runner whose run has ended, as [`ran_job`] asks about it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EndedRunner<'a> {
    pub(crate) repo: &'a str,
    /// The name GitHub knows it by.
    pub(crate) name: &'a str,
    /// The job it was minted for.
    pub(crate) minted_for: u64,
    /// When it could first have taken a job: its admission, or its container's or
    /// VM's own start for one adopted after a restart.
    pub(crate) since_ms: u64,
}

/// Which job ran on `runner`, asked once its run has ended in `end`: the same
/// question for every run, whoever started it. Never asked while adopting, which
/// sends GitHub nothing (ADR-0011).
///
/// A run cut short teaches nothing, so its answer only names the job: with
/// GitHub's rate budget low it is read from the harvest alone. So is the answer
/// for a failed start, always: there is most likely no job to find, and a storm of
/// them must not multiply requests.
///
/// No answer leaves the job the runner was minted for, unlearned. Except for a
/// runner stopped at job start: one refused because faber found no job at all took
/// a job that is not the one it was minted for, which ran elsewhere, and naming
/// that one would show it failed (#103).
pub(crate) async fn ran_job(
    gh: &Github,
    harvest: &Mutex<Harvest>,
    runner: EndedRunner<'_>,
    end: RunEnd,
) -> RanJob {
    let EndedRunner {
        repo,
        name,
        minted_for,
        since_ms,
    } = runner;
    let found = match end {
        RunEnd::Reclaimed => return RanJob::assumed(minted_for),
        RunEnd::FailedToStart => executed_class(&*harvest.lock().await, repo, name),
        RunEnd::CutShort if gh.rate_budget_low() => {
            executed_class(&*harvest.lock().await, repo, name)
        }
        RunEnd::StoppedAtStart | RunEnd::CutShort | RunEnd::Finished => {
            look_up(gh, harvest, repo, name, since_ms).await
        }
    };
    let ran = match found {
        Some((job, class)) if job == minted_for => Ran::Minted(class),
        Some((job, class)) => {
            info!(
                "runner {name} ran job {job} ({}), not the job it was minted for ({minted_for})",
                class.label
            );
            Ran::Other(job, Some(class))
        }
        None if end == RunEnd::StoppedAtStart => {
            info!(
                "runner {name} was stopped at job start and no GitHub job records it as \
                 its runner: its outcome is recorded as job unknown, not as job {minted_for}"
            );
            Ran::Unknown
        }
        None => {
            info!(
                "runner {name}: no job is known to have run on it — its outcome names \
                 job {minted_for}, which it was minted for, and nothing is learned from it"
            );
            Ran::Assumed
        }
    };
    RanJob { minted_for, ran }
}

/// The human label for a job: `repo · workflow · job`. One shape, one function,
/// because a decision line and its outcome line are meant to be greppable by the
/// same string — two independently-formatted "labels" that differ by a token are
/// exactly the sort of thing that makes a log searchable only by accident.
pub(crate) fn job_label(repo: &str, workflow: Option<&str>, job_name: &str) -> String {
    format!("{repo} · {} · {job_name}", workflow.unwrap_or("workflow"))
}

/// The workflow and the job a [`job_label`] names, or `None` for text of another
/// shape. A workflow's name may itself hold the separator: `job`, when the caller
/// knows it, says where the workflow ends. Without it the first separator does, and
/// the two parts still join back into the same label.
pub(crate) fn names_in(label: &str, job: Option<&str>) -> Option<(String, String)> {
    const SEP: &str = " · ";
    let (_, names) = label.split_once(SEP)?;
    let known = job.and_then(|job| Some((names.strip_suffix(job)?.strip_suffix(SEP)?, job)));
    let (workflow, job) = known.or_else(|| names.split_once(SEP))?;
    Some((workflow.to_string(), job.to_string()))
}

/// Fold this cycle's scan of `repo` into the runner→executed-job map, then drop mappings past
/// [`EXECUTED_TTL`] so it tracks the live working set instead of growing forever.
///
/// A job carries its `runner_name` from the moment GitHub dispatches it, so a run
/// lasting longer than one poll interval is always captured before its runner tears
/// down. Only faber's own runners are recorded — a peer's or a human's runner is not
/// ours to learn from.
pub(crate) fn harvest_executed(
    map: &mut Harvest,
    repo: &str,
    runs: &[(WorkflowRun, Vec<Job>)],
    now: u64,
) {
    for (run, jobs) in runs {
        for job in jobs {
            let Some(runner) = job.runner_name.as_deref() else {
                continue; // still queued — no runner assigned yet
            };
            if !runner.starts_with("faber-") {
                continue;
            }
            map.insert(
                (repo.to_string(), runner.to_string()),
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
    let e = taken_by(map, repo, runner)?;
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
async fn look_up(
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
    harvest_executed(&mut map, repo, &runs, now_ms());
    executed_class(&map, repo, runner)
}

/// The runs (with their jobs) GitHub last changed at or after `since_ms`, newest
/// first and at most [`EXECUTED_LOOKUP_RUNS`] of them, for a direct [`look_up`].
/// GitHub normally updates a run when one of its jobs starts or finishes, so older
/// ones are left out to bound the job reads. A run whose record froze at creation is
/// missed here; the scan and the job-start search do find it.
///
/// The listings by status can leave a run out, so the unfiltered one is read as
/// well, back to [`WIDE_SEARCH_WINDOW`] before the floor: it goes by
/// creation, and a job may have waited that long for its runner. Its failure is
/// logged and costs only the runs it alone would have shown.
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
    let created_since = floor.saturating_sub(WIDE_SEARCH_WINDOW.as_millis() as u64);
    match gh.runs_since(repo, created_since).await {
        Ok(listed) => runs.extend(listed),
        Err(e) => warn!(
            "{repo}: the unfiltered run listing failed ({e}); looking for the job in the \
             status listings only"
        ),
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
        harvest_executed(&mut map, "owner/demo", &runs, 1_000);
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
        harvest_executed(&mut map, "owner/demo", &runs, 1_000);
        assert!(map.is_empty());
        // An unmapped runner yields no attribution, so its run is kept out of the
        // learner rather than attributed to the job it was minted for.
        assert!(executed_class(&map, "owner/demo", "faber-9-100").is_none());
    }

    /// A runner is registered on one repo, so one of the same name on another repo
    /// neither answers for it nor displaces its answer.
    #[test]
    fn a_runner_of_the_same_name_in_another_repo_is_another_runner() {
        let mut map = HashMap::new();
        let ours = vec![fanout_run(&[(1, "completed", Some("faber-2-100"))])];
        let theirs = vec![fanout_run(&[(5, "completed", Some("faber-2-100"))])];
        let ran = |map: &Harvest, repo| executed_class(map, repo, "faber-2-100").map(|(j, _)| j);

        harvest_executed(&mut map, "owner/other", &theirs, 1_000);
        assert_eq!(ran(&map, "owner/demo"), None);
        harvest_executed(&mut map, "owner/demo", &ours, 1_000);
        harvest_executed(&mut map, "owner/other", &theirs, 1_001);
        assert_eq!(ran(&map, "owner/demo"), Some(1));
        assert_eq!(ran(&map, "owner/other"), Some(5));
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

    /// GitHub's status listings can leave a run out: the lookup finds the
    /// runner's job in a run only the unfiltered listing shows, though the run was
    /// created hours before the runner was admitted.
    #[tokio::test]
    async fn attribution_finds_a_run_only_the_unfiltered_listing_shows() {
        let (base, seen) = spawn_routed_api(|req| match req {
            r if r.contains("/actions/runs?per_page=") => (
                "200 OK",
                r#"{"workflow_runs":[
                    {"id":41,"event":"push","workflow_id":900,"name":"CI",
                     "status":"in_progress",
                     "repository":{"full_name":"owner/demo","private":true},
                     "created_at":"2026-03-02T04:00:00Z",
                     "updated_at":"2026-03-02T10:01:30Z"},
                    {"id":7,"event":"push","workflow_id":901,"name":"CI",
                     "status":"completed",
                     "repository":{"full_name":"owner/demo","private":true},
                     "created_at":"2026-03-02T03:00:00Z",
                     "updated_at":"2026-03-02T03:30:00Z"}]}"#,
            ),
            r if r.contains("/actions/runs?") => ("200 OK", r#"{"workflow_runs":[]}"#),
            r if r.contains("/actions/runs/41/jobs") => (
                "200 OK",
                r#"{"jobs":[{"id":671,"name":"build","status":"in_progress",
                             "runner_name":"faber-904-100"}]}"#,
            ),
            _ => ("404 Not Found", r#"{"message":"Not Found"}"#),
        })
        .await;
        let (gh, map) = (Github::at(base), Mutex::new(Harvest::new()));
        let admitted = crate::retry::parse_rfc3339_to_ms("2026-03-02T10:00:00Z").unwrap();

        let (ran, _) = look_up(&gh, &map, "owner/demo", "faber-904-100", admitted)
            .await
            .expect("found through the unfiltered listing");
        assert_eq!(ran, 671);
        let asked = seen.lock().unwrap().clone();
        assert!(
            !asked.iter().any(|r| r.contains("/runs/7/jobs")),
            "a run untouched since admission is not read: {asked:?}"
        );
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
        harvest_executed(&mut map, "owner/demo", &runs, 1_000);
        assert_eq!(map.len(), 1);
        // A later cycle with nothing new ages the stale mapping out.
        let ttl = EXECUTED_TTL.as_millis() as u64;
        harvest_executed(&mut map, "owner/demo", &[], 1_000 + ttl);
        assert_eq!(map.len(), 1, "still inside the TTL");
        harvest_executed(&mut map, "owner/demo", &[], 1_001 + ttl);
        assert!(map.is_empty(), "past the TTL");
    }

    /// The fields an `outcome` line carries, read back.
    #[test]
    fn a_line_reads_back_as_the_job_it_names() {
        let read = |executed, unknown| {
            let ran = RanJob::from_line(7, executed, unknown);
            assert_eq!(ran.minted_for(), 7);
            (
                ran.job_id(),
                ran.other(),
                ran.is_minted(),
                ran.is_unknown(),
                ran.label(Some("claim's")),
            )
        };
        let claims = Some("claim's".to_string());
        assert_eq!(
            read(None, None),
            (Some(7), None, true, false, claims.clone())
        );
        // An executed id equal to the minted one is the same job.
        assert_eq!(read(Some(7), None), (Some(7), None, true, false, claims));
        assert_eq!(read(Some(9), None), (Some(9), Some(9), false, false, None));
        assert_eq!(read(None, Some(true)), (None, None, false, true, None));
        assert_eq!(read(Some(9), Some(true)), (None, None, false, true, None));
    }

    #[test]
    fn a_label_gives_back_the_names_it_was_made_from() {
        let named = |w: &str, j: &str| Some((w.to_string(), j.to_string()));
        for (workflow, job) in [("ci", "build"), ("ci · nightly", "e2e::web · 2")] {
            let label = job_label("owner/demo", Some(workflow), job);
            assert_eq!(names_in(&label, Some(job)), named(workflow, job));
            // Without the job, the two parts still join into the same label.
            let (w, j) = names_in(&label, None).unwrap();
            assert_eq!(job_label("owner/demo", Some(&w), &j), label);
        }
        // A job the label does not end in says nothing about it.
        let label = "owner/demo · ci · build";
        assert_eq!(names_in(label, Some("lint")), named("ci", "build"));
        assert_eq!(names_in("owner/demo", None), None);
        assert_eq!(names_in("owner/demo · build", None), None);
    }
}
