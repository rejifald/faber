//! Warning before GitHub retires the runner a profile's image bakes (#64).
//!
//! A Docker profile runs the operator's image, and that image bakes one fixed
//! `actions/runner` release. GitHub retires old releases on a date it announces,
//! and from that date a runner on one can no longer take a job: it registers,
//! never connects, and is swept, for every job, until the image is rebuilt. On
//! one watched host that took every Docker job down at once.
//!
//! GitHub's only warning was an annotation on each job such a runner ran — "Runner
//! Version X will no longer be able to run jobs on <date>, please update your
//! runner version." — weeks ahead, on jobs that otherwise passed. faber read none
//! of them. Now it reads them on jobs its own runners ran, and turns them into a
//! per-profile warning on the dashboard, the tray, `/api/state` and the log.
//!
//! **A warning, never a stop.** Nothing here touches admission, health or the
//! image. A host whose runners are current sees no change at all, and one whose
//! runners are not keeps running jobs exactly as before until GitHub itself stops
//! them; the warning is only how the operator hears of it in time to rebuild.
//!
//! **Sampled, cheaply.** At most one finished job per profile per
//! [`SAMPLE_EVERY`], two API calls each. (The retry sweep used to hand failed
//! jobs' annotations here for free; since ADR-0003's amendment of 2026-10-18 it
//! reads none, so sampling is the only source.)
//!
//! **The text is GitHub's, so it is untrusted.** The parser is strict and pure: a
//! bounded message, an exact sentence shape, a validated version and a real
//! calendar date. Nothing of the raw annotation reaches a log or a page; only the
//! fields this parses out of it, each already checked.
//!
//! **It is a job's report, and shown as one.** A job's own steps can write an
//! annotation too, and GitHub does not say which of the two it was. So the warning
//! names the job and repo it came from, a date already past is not believed (that
//! job just ran), and on a profile that several repos use it turns urgent only once
//! jobs of two of them agree. Until then it says "may", and it stands, past its date
//! too, until a job that ran without the notice clears it. A repo whose annotations
//! faber may not read can neither agree nor clear, so it is not counted.
//!
//! This module is the pure state; the fetches live in [`crate::reconcile`].

use std::collections::BTreeMap;
use std::time::Duration;

use crate::retry::parse_rfc3339_to_ms;

/// The longest annotation message the parser reads. GitHub's sentence is about a
/// hundred characters; anything far past that is not it, and is not read.
pub const MAX_ANNOTATION_LEN: usize = 512;

/// How often a profile's finished jobs are sampled for the annotation, when no
/// failed job has brought one in for free. GitHub announces a retirement weeks
/// ahead, so an hour is prompt and costs at most two calls per profile per hour.
pub const SAMPLE_EVERY: Duration = Duration::from_secs(60 * 60);

/// At or below this many days before the cutoff the warning escalates.
pub const URGENT_DAYS: i64 = 3;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// A calendar date, as GitHub's annotation names one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Date {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

impl Date {
    /// `2026-09-24`.
    pub fn iso(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// The first instant of this day, UTC, in epoch ms.
    fn start_ms(&self) -> Option<u64> {
        parse_rfc3339_to_ms(&format!("{}T00:00:00Z", self.iso()))
    }
}

/// What GitHub's deprecation annotation says: which runner release, and from
/// when it stops running jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deprecation {
    /// The runner release, `major.minor.patch`.
    pub version: String,
    pub cutoff: Date,
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// A runner release as GitHub names one: three dot-separated numbers of at most
/// six digits each. Shared with the tools-disk cache ([`crate::vm::tools_disk`]),
/// which builds a disk for the version a job pins.
pub(crate) fn runner_version(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 6 && p.bytes().all(|b| b.is_ascii_digit()))
}

fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        2 if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Parse GitHub's runner-deprecation annotation:
///
/// `Runner Version 2.335.1 will no longer be able to run jobs on September 24,
/// 2026, please update your runner version.`
///
/// Strict: the message must start with that sentence, word for word, with a
/// `major.minor.patch` version and a real date in a plausible year. Whatever
/// follows the year is ignored, so a reworded closing clause still parses. Any
/// other shape is `None`, which reads as "no warning" — the direction that
/// changes nothing on the host.
pub fn parse_deprecation(msg: &str) -> Option<Deprecation> {
    if msg.len() > MAX_ANNOTATION_LEN {
        return None;
    }
    let rest = msg.trim_start().strip_prefix("Runner Version ")?;
    let (version, rest) = rest.split_once(' ')?;
    let version = version.strip_prefix('v').unwrap_or(version);
    if !runner_version(version) {
        return None;
    }
    let rest = rest.strip_prefix("will no longer be able to run jobs on ")?;
    let (month, rest) = rest.split_once(' ')?;
    let month = MONTHS.iter().position(|m| *m == month)? as u8 + 1;
    let (day, rest) = rest.split_once(", ")?;
    if day.is_empty() || day.len() > 2 || !day.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: u8 = day.parse().ok()?;
    let year = rest.get(..4)?;
    if !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // The year must end there: `20261` is not a year followed by text.
    if rest[4..].starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let year: u16 = year.parse().ok()?;
    if !(2000..=2999).contains(&year) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    Some(Deprecation {
        version: version.to_string(),
        cutoff: Date { year, month, day },
    })
}

/// Every deprecation among a job's annotation messages. All are kept: a job can
/// write a note of its own beside GitHub's, so which one counts is for
/// [`Retirements::observed`] to say. One already past is left out: the job that
/// carries it just ran on that runner.
pub fn find_deprecation(messages: &[&str], now_ms: u64) -> Vec<Deprecation> {
    messages
        .iter()
        .filter_map(|m| parse_deprecation(m))
        .filter(|d| days_remaining(d.cutoff, now_ms) >= 0)
        .collect()
}

/// Whole days from today (UTC) to the cutoff: `0` on the cutoff day itself,
/// negative once it has passed.
pub fn days_remaining(cutoff: Date, now_ms: u64) -> i64 {
    let Some(cutoff_ms) = cutoff.start_ms() else {
        return 0;
    };
    let today = (now_ms / DAY_MS) as i64;
    (cutoff_ms / DAY_MS) as i64 - today
}

/// The warning for one profile, in the words the log and the dashboard both use.
/// From [`URGENT_DAYS`] out it stops being advice and says what will break.
pub fn warning_text(profile: &str, image: Option<&str>, w: &Warning, now_ms: u64) -> String {
    let d = &w.deprecation;
    let days = days_remaining(d.cutoff, now_ms);
    let date = d.cutoff.iso();
    let image = image.map(|i| format!(" (image {i})")).unwrap_or_default();
    let v = &d.version;
    let fix = "rebuild the image with a newer RUNNER_VERSION, point the profile at the new \
               tag, then drain and restart faber";
    let plural = |n: i64| if n == 1 { "" } else { "s" };
    let from = format!("reported on job {} of {}", w.job_id, w.repo);
    if w.unconfirmed {
        return format!(
            "profile {profile}{image} may run an actions/runner that GitHub retires on {date}: \
             {v}, {from}, and on no other repo's job. If the image has that release, {fix}"
        );
    }
    let text = match days {
        n if n > URGENT_DAYS => format!(
            "profile {profile}{image} runs actions/runner {v}, which GitHub retires on {date} \
             ({n} days from now) — {fix}"
        ),
        n if n > 0 => format!(
            "URGENT: profile {profile}{image} runs actions/runner {v}, which stops running jobs \
             on {date}, in {n} day{} — every job on this profile fails from then until you {fix}",
            plural(n)
        ),
        0 => format!(
            "URGENT: profile {profile}{image} runs actions/runner {v}, which GitHub retires \
             today ({date}) — every job on this profile fails until you {fix}"
        ),
        n => format!(
            "URGENT: profile {profile}{image} runs actions/runner {v}, which GitHub retired on \
             {date} ({} day{} ago) — its jobs cannot run until you {fix}",
            -n,
            plural(-n)
        ),
    };
    format!("{text} ({from})")
}

/// A finished job worth sampling: one of this host's runners ran it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub repo: String,
    pub job_id: u64,
    /// The runner faber minted, which the job must name for the sample to count.
    pub runner: String,
}

/// A profile's standing warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub deprecation: Deprecation,
    /// The job whose annotation it came from, its repo, and when faber read it.
    pub job_id: u64,
    pub repo: String,
    pub seen_ms: u64,
    /// Several repos use the profile, and only one's jobs have said so.
    pub unconfirmed: bool,
}

impl Warning {
    /// At most [`URGENT_DAYS`] remain, and it is not one repo's word alone.
    pub fn urgent(&self, now_ms: u64) -> bool {
        !self.unconfirmed && days_remaining(self.deprecation.cutoff, now_ms) <= URGENT_DAYS
    }
}

/// How many repos' finished jobs a profile keeps for its next sample.
const MAX_PENDING: usize = 16;

/// What one observation changed, so the caller logs each edge once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// A warning appeared, or now names another version or date.
    Raised,
    /// A job ran without the annotation, so the profile's runner is current.
    Cleared,
    Unchanged,
}

#[derive(Debug, Default)]
struct Entry {
    last_sample_ms: Option<u64>,
    /// The latest finished job of each repo since the last sample, newest last.
    pending: Vec<Candidate>,
    warning: Option<Warning>,
    /// Up to two repos whose jobs ran here: whether the profile is shared.
    repos: Vec<String>,
    /// The repos GitHub last refused the annotations of, newest last: not in `repos`,
    /// and sampled only when no other has a job. At most [`MAX_PENDING`].
    unreadable: Vec<String>,
    /// Up to two repos whose jobs reported the standing warning.
    reporters: Vec<String>,
    /// The runner release GitHub last named for a job on this profile.
    runner_version: Option<String>,
    /// The UTC day the warning was last logged, for once-a-day logging.
    logged_day: Option<u64>,
}

/// Add `repo` to a list that only has to tell one repo from several.
fn note_repo(list: &mut Vec<String>, repo: &str) {
    if list.len() < 2 && !list.iter().any(|r| r == repo) {
        list.push(repo.to_string());
    }
}

impl Entry {
    fn unconfirmed(&self) -> bool {
        self.reporters.len() < 2 && self.repos.iter().any(|r| !self.reporters.contains(r))
    }

    /// The warning as it stands. Its date does not end it: once the release is
    /// retired no job runs to confirm it.
    fn standing(&self) -> Option<Warning> {
        let mut w = self.warning.clone()?;
        w.unconfirmed = self.unconfirmed();
        Some(w)
    }

    /// The job to sample next: the latest whose annotations can be read, or while a
    /// warning is unconfirmed the latest of those whose repo has not reported it.
    fn to_sample(&self) -> Option<&Candidate> {
        let settle = self.warning.is_some() && self.unconfirmed();
        let readable = |c: &&Candidate| !self.unreadable.contains(&c.repo);
        let newest = || self.pending.iter().rev().filter(readable);
        newest()
            .find(|c| settle && !self.reporters.contains(&c.repo))
            .or_else(|| newest().next())
            .or(self.pending.last())
    }
}

/// The per-profile state, keyed by profile name.
#[derive(Debug, Default)]
pub struct Retirements {
    profiles: BTreeMap<String, Entry>,
}

impl Retirements {
    /// A job one of this host's runners ran for `profile` has finished. Only each
    /// repo's latest is kept, for the [`MAX_PENDING`] repos seen last.
    pub fn finished(&mut self, profile: &str, c: Candidate) {
        let e = self.profiles.entry(profile.to_string()).or_default();
        if !e.unreadable.contains(&c.repo) {
            note_repo(&mut e.repos, &c.repo);
        }
        e.pending.retain(|p| p.repo != c.repo);
        e.pending.push(c);
        if e.pending.len() > MAX_PENDING {
            e.pending.remove(0);
        }
    }

    /// The candidates to sample now: one per profile that has one and was not
    /// sampled within [`SAMPLE_EVERY`]. Taking one starts the profile's clock,
    /// whether or not the fetch that follows succeeds, so a failing API is
    /// asked no more often than a working one.
    pub fn due(&mut self, now_ms: u64) -> Vec<(String, Candidate)> {
        let every = SAMPLE_EVERY.as_millis() as u64;
        let mut out = Vec::new();
        for (profile, e) in &mut self.profiles {
            let due = e
                .last_sample_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= every);
            if !due {
                continue;
            }
            if let Some(c) = e.to_sample().cloned() {
                // The rest go too: by the next sample they would be old news.
                e.pending.clear();
                e.last_sample_ms = Some(now_ms);
                out.push((profile.clone(), c));
            }
        }
        out
    }

    /// GitHub refused faber the annotations of a job of `repo`. That repo can neither
    /// confirm nor clear a warning, so it does not make the profile a shared one.
    pub fn unreadable(&mut self, profile: &str, repo: &str) {
        let e = self.profiles.entry(profile.to_string()).or_default();
        let was_unconfirmed = e.unconfirmed();
        e.repos.retain(|r| r != repo);
        e.unreadable.retain(|r| r != repo);
        e.unreadable.push(repo.to_string());
        if e.unreadable.len() > MAX_PENDING {
            e.unreadable.remove(0);
        }
        if was_unconfirmed && !e.unconfirmed() {
            // As in `observed`: it may be urgent now.
            e.logged_day = None;
        }
    }

    /// Record what one job's annotations said about `profile`'s runner.
    ///
    /// `found` holds every deprecation the job carried. If one is the standing
    /// warning's, the job agrees with it, whatever else it says; otherwise the
    /// earliest cutoff counts.
    ///
    /// `ran` is whether the job reported any step. Only a job that ran can clear
    /// a warning: a runner that died before its first step leaves no annotations
    /// at all, and that silence says nothing about its version.
    pub fn observed(
        &mut self,
        profile: &str,
        repo: &str,
        job_id: u64,
        found: impl IntoIterator<Item = Deprecation>,
        ran: bool,
        now_ms: u64,
    ) -> Change {
        let e = self.profiles.entry(profile.to_string()).or_default();
        e.unreadable.retain(|r| r != repo);
        note_repo(&mut e.repos, repo);
        // An annotation read for free counts as this profile's sample.
        e.last_sample_ms = Some(now_ms);
        let standing = e.warning.as_ref().map(|w| &w.deprecation);
        let said = found
            .into_iter()
            .min_by_key(|d| (Some(d) != standing, d.cutoff));
        match said {
            Some(d) => {
                e.runner_version = Some(d.version.clone());
                let new = e.warning.as_ref().is_none_or(|w| w.deprecation != d);
                if new {
                    e.reporters.clear();
                }
                let was_unconfirmed = e.unconfirmed();
                note_repo(&mut e.reporters, repo);
                if was_unconfirmed && !e.unconfirmed() {
                    // It may be urgent now, which is not left for tomorrow's line.
                    e.logged_day = None;
                }
                e.warning = Some(Warning {
                    deprecation: d,
                    job_id,
                    repo: repo.to_string(),
                    seen_ms: now_ms,
                    unconfirmed: false, // filled in by `standing`
                });
                if new {
                    // A new or changed warning is logged at once, not tomorrow.
                    e.logged_day = None;
                    Change::Raised
                } else {
                    Change::Unchanged
                }
            }
            None if ran && e.warning.is_some() => {
                e.warning = None;
                e.reporters.clear();
                e.logged_day = None;
                Change::Cleared
            }
            None => Change::Unchanged,
        }
    }

    /// The profiles whose warning has not been logged yet today (UTC), marking
    /// each as logged.
    pub fn log_due(&mut self, now_ms: u64) -> Vec<(String, Warning)> {
        let today = now_ms / DAY_MS;
        let mut out = Vec::new();
        for (profile, e) in &mut self.profiles {
            let Some(w) = e.standing() else {
                continue;
            };
            if e.logged_day == Some(today) {
                continue;
            }
            e.logged_day = Some(today);
            out.push((profile.clone(), w));
        }
        out
    }

    /// Every standing warning, by profile name.
    pub fn warnings(&self) -> Vec<(String, Warning)> {
        self.profiles
            .iter()
            .filter_map(|(p, e)| e.standing().map(|w| (p.clone(), w)))
            .collect()
    }

    /// The runner release GitHub last named for a job on `profile`.
    pub fn runner_version(&self, profile: &str) -> Option<&str> {
        self.profiles
            .get(profile)
            .and_then(|e| e.runner_version.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GitHub's annotation, word for word, as it appeared on a watched repo's jobs.
    const ANN: &str = "Runner Version 2.335.1 will no longer be able to run jobs on \
                       September 24, 2026, please update your runner version.";
    const SEPT_24: Date = Date {
        year: 2026,
        month: 9,
        day: 24,
    };
    const REPO: &str = "owner/demo";
    const IMG: &str = "ghcr.io/owner/my-runner:2.335.1";

    fn at(date: &str) -> u64 {
        parse_rfc3339_to_ms(date).unwrap()
    }

    fn dep() -> Deprecation {
        parse_deprecation(ANN).unwrap()
    }

    fn warn() -> Warning {
        Warning {
            deprecation: dep(),
            job_id: 5,
            repo: REPO.into(),
            seen_ms: 0,
            unconfirmed: false,
        }
    }

    fn cand(job_id: u64) -> Candidate {
        Candidate {
            repo: REPO.into(),
            job_id,
            runner: format!("faber-{job_id}-1-abc"),
        }
    }

    // --- parser ----------------------------------------------------------------

    #[test]
    fn parses_githubs_annotation() {
        assert_eq!(
            parse_deprecation(ANN),
            Some(Deprecation {
                version: "2.335.1".into(),
                cutoff: SEPT_24,
            })
        );
    }

    #[test]
    fn tolerates_a_reworded_tail_and_a_v_prefix() {
        let d = parse_deprecation(
            "Runner Version v2.335.1 will no longer be able to run jobs on March 1, 2027.",
        )
        .unwrap();
        assert_eq!(d.version, "2.335.1");
        assert_eq!(d.cutoff.iso(), "2027-03-01");
    }

    #[test]
    fn rejects_every_other_shape() {
        for bad in [
            "",
            "Process completed with exit code 1.",
            "The self-hosted runner lost communication with the server.",
            // Not at the start of the message.
            "Note: Runner Version 2.335.1 will no longer be able to run jobs on September 24, 2026.",
            // Case and wording are GitHub's exact sentence.
            "runner version 2.335.1 will no longer be able to run jobs on September 24, 2026.",
            "Runner Version 2.335.1 will stop running jobs on September 24, 2026.",
            // Versions.
            "Runner Version 2.335 will no longer be able to run jobs on September 24, 2026.",
            "Runner Version 2.335.1.4 will no longer be able to run jobs on September 24, 2026.",
            "Runner Version 2.33x.1 will no longer be able to run jobs on September 24, 2026.",
            "Runner Version 2..1 will no longer be able to run jobs on September 24, 2026.",
            "Runner Version 1234567.0.0 will no longer be able to run jobs on September 24, 2026.",
            // Dates.
            "Runner Version 2.335.1 will no longer be able to run jobs on Sept 24, 2026.",
            "Runner Version 2.335.1 will no longer be able to run jobs on september 24, 2026.",
            "Runner Version 2.335.1 will no longer be able to run jobs on September 31, 2026.",
            "Runner Version 2.335.1 will no longer be able to run jobs on February 29, 2027.",
            "Runner Version 2.335.1 will no longer be able to run jobs on September 0, 2026.",
            "Runner Version 2.335.1 will no longer be able to run jobs on September 024, 2026.",
            "Runner Version 2.335.1 will no longer be able to run jobs on September 24 2026.",
            "Runner Version 2.335.1 will no longer be able to run jobs on September 24, 20261.",
            "Runner Version 2.335.1 will no longer be able to run jobs on September 24, 1999.",
            "Runner Version 2.335.1 will no longer be able to run jobs on September 24, 26.",
        ] {
            assert_eq!(parse_deprecation(bad), None, "{bad}");
        }
        // A year with nothing after it is still a year.
        assert!(parse_deprecation(
            "Runner Version 2.335.1 will no longer be able to run jobs on September 24, 2026"
        )
        .is_some());
    }

    #[test]
    fn a_leap_day_is_a_real_date() {
        let d = parse_deprecation(
            "Runner Version 2.400.0 will no longer be able to run jobs on February 29, 2028, \
             please update your runner version.",
        )
        .unwrap();
        assert_eq!(d.cutoff.iso(), "2028-02-29");
    }

    #[test]
    fn an_oversized_message_is_not_read() {
        let long = format!("{ANN}{}", " ".repeat(MAX_ANNOTATION_LEN));
        assert_eq!(parse_deprecation(&long), None);
    }

    #[test]
    fn the_earliest_cutoff_among_a_jobs_annotations_wins() {
        let later = "Runner Version 2.336.0 will no longer be able to run jobs on \
                     December 1, 2026, please update your runner version.";
        let found = find_deprecation(
            &["Process completed with exit code 1.", later, ANN],
            at("2026-09-01T00:00:00Z"),
        );
        assert_eq!(found.len(), 2);
        let mut r = Retirements::default();
        r.observed("docker", REPO, 1, found, true, 1_000);
        assert_eq!(r.warnings()[0].1.deprecation.cutoff, SEPT_24);
        assert!(find_deprecation(&["Process completed with exit code 1."], 0).is_empty());
        assert!(find_deprecation(&[], 0).is_empty());
    }

    // --- days and wording ------------------------------------------------------

    #[test]
    fn days_remaining_counts_utc_calendar_days() {
        assert_eq!(days_remaining(SEPT_24, at("2026-09-01T23:59:59Z")), 23);
        assert_eq!(days_remaining(SEPT_24, at("2026-09-21T00:00:00Z")), 3);
        assert_eq!(days_remaining(SEPT_24, at("2026-09-23T23:59:59Z")), 1);
        assert_eq!(days_remaining(SEPT_24, at("2026-09-24T12:00:00Z")), 0);
        assert_eq!(days_remaining(SEPT_24, at("2026-09-26T00:00:00Z")), -2);
    }

    #[test]
    fn the_warning_names_profile_image_version_date_and_days() {
        let t = warning_text("docker", Some(IMG), &warn(), at("2026-09-01T10:00:00Z"));
        for part in [
            "docker",
            IMG,
            "2.335.1",
            "2026-09-24",
            "23 days",
            "RUNNER_VERSION",
        ] {
            assert!(t.contains(part), "{part} missing from: {t}");
        }
        assert!(!t.contains("URGENT"), "{t}");
    }

    #[test]
    fn the_warning_escalates_from_three_days_out() {
        let d = warn();
        let four = warning_text("docker", Some(IMG), &d, at("2026-09-20T10:00:00Z"));
        assert!(!four.contains("URGENT"), "{four}");
        let three = warning_text("docker", Some(IMG), &d, at("2026-09-21T10:00:00Z"));
        assert!(three.starts_with("URGENT"), "{three}");
        assert!(three.contains("in 3 days"), "{three}");
        let one = warning_text("docker", None, &d, at("2026-09-23T10:00:00Z"));
        assert!(one.contains("in 1 day "), "{one}");
        let today = warning_text("docker", None, &d, at("2026-09-24T10:00:00Z"));
        assert!(today.contains("today (2026-09-24)"), "{today}");
        let past = warning_text("docker", None, &d, at("2026-09-25T10:00:00Z"));
        assert!(past.contains("retired on 2026-09-24 (1 day ago)"), "{past}");
    }

    #[test]
    fn the_warning_says_whose_job_reported_it() {
        let now = at("2026-09-22T10:00:00Z");
        let t = warning_text("docker", None, &warn(), now);
        assert!(t.ends_with("(reported on job 5 of owner/demo)"), "{t}");
        let one_repo = Warning {
            unconfirmed: true,
            ..warn()
        };
        assert!(warn().urgent(now) && !one_repo.urgent(now));
        let t = warning_text("docker", None, &one_repo, now);
        assert!(!t.contains("URGENT"), "{t}");
        assert!(
            t.contains("job 5 of owner/demo, and on no other repo's"),
            "{t}"
        );
    }

    #[test]
    fn a_cutoff_already_past_is_not_believed() {
        assert_eq!(
            find_deprecation(&[ANN], at("2026-09-24T23:00:00Z")),
            [dep()]
        );
        assert!(find_deprecation(&[ANN], at("2026-09-25T00:00:00Z")).is_empty());
    }

    /// On a profile two repos share, one repo's word is not enough to turn a
    /// warning urgent, and the other's next job is what is read to settle it.
    #[test]
    fn a_shared_profile_needs_two_repos_to_agree() {
        let every = SAMPLE_EVERY.as_millis() as u64;
        let now = at("2026-09-22T10:00:00Z");
        let other = |job_id| Candidate {
            repo: "owner/other".into(),
            ..cand(job_id)
        };
        let mut r = Retirements::default();
        r.finished("docker", other(1));
        r.finished("docker", cand(2));
        assert_eq!(r.due(now)[0].1, cand(2), "the latest");
        r.observed("docker", REPO, 2, Some(dep()), true, now);
        assert!(r.warnings()[0].1.unconfirmed);
        assert_eq!(r.log_due(now).len(), 1);
        // Saying it again does not confirm it.
        r.observed("docker", REPO, 3, Some(dep()), true, now);
        assert!(r.warnings()[0].1.unconfirmed);
        assert!(r.log_due(now).is_empty());

        r.finished("docker", other(4));
        r.finished("docker", cand(5));
        assert_eq!(r.due(now + every)[0].1, other(4), "the one to settle it");
        r.observed("docker", "owner/other", 4, Some(dep()), true, now + every);
        assert!(r.warnings()[0].1.urgent(now + every));
        assert_eq!(r.log_due(now + every).len(), 1, "urgent is logged at once");
        // Confirmed, it stands past its date.
        assert_eq!(r.warnings().len(), 1);
    }

    /// A note a job writes itself, dated earlier than GitHub's.
    fn earlier() -> Deprecation {
        parse_deprecation(
            "Runner Version 2.335.1 will no longer be able to run jobs on September 23, 2026.",
        )
        .unwrap()
    }

    #[test]
    fn an_extra_earlier_note_does_not_unconfirm_a_warning() {
        let now = at("2026-09-22T10:00:00Z");
        let mut r = Retirements::default();
        r.observed("docker", "owner/other", 1, Some(dep()), true, now);
        r.observed("docker", REPO, 2, Some(dep()), true, now);
        r.observed("docker", REPO, 3, [earlier(), dep()], true, now);
        let w = &r.warnings()[0].1;
        assert_eq!(w.deprecation, dep());
        assert!(w.urgent(now));
    }

    #[test]
    fn an_extra_earlier_note_does_not_stop_two_repos_agreeing() {
        let now = at("2026-09-22T10:00:00Z");
        let mut r = Retirements::default();
        r.finished("docker", cand(1));
        r.finished(
            "docker",
            Candidate {
                repo: "owner/other".into(),
                ..cand(2)
            },
        );
        r.observed("docker", REPO, 1, [earlier(), dep()], true, now);
        assert_eq!(r.warnings()[0].1.deprecation, earlier());
        r.observed("docker", "owner/other", 2, Some(dep()), true, now);
        assert!(r.warnings()[0].1.unconfirmed);
        r.observed("docker", REPO, 3, [earlier(), dep()], true, now);
        let w = &r.warnings()[0].1;
        assert_eq!(w.deprecation, dep());
        assert!(!w.unconfirmed);
    }

    #[test]
    fn an_unconfirmed_warning_outlives_its_date_until_a_clean_job() {
        let now = at("2026-09-24T10:00:00Z");
        let mut r = Retirements::default();
        r.observed("docker", "owner/other", 1, None, true, now);
        r.observed("docker", REPO, 2, Some(dep()), true, now);
        assert_eq!(r.warnings().len(), 1);
        let next_day = at("2026-09-25T10:00:00Z");
        let w = &r.warnings()[0].1;
        assert!(w.unconfirmed && !w.urgent(next_day));
        assert_eq!(r.log_due(next_day).len(), 1);
        let cleared = r.observed("docker", "owner/other", 3, None, true, next_day);
        assert_eq!(cleared, Change::Cleared);
        assert!(r.warnings().is_empty());
    }

    /// A repo whose annotations GitHub refuses can never agree, so it must not hold a
    /// warning back, nor take the samples of the repos that can be read.
    #[test]
    fn a_repo_that_cannot_be_read_does_not_count() {
        let every = SAMPLE_EVERY.as_millis() as u64;
        let now = at("2026-09-22T10:00:00Z");
        let private = |job_id| Candidate {
            repo: "owner/private".into(),
            ..cand(job_id)
        };
        let mut r = Retirements::default();
        r.finished("docker", private(1));
        r.observed("docker", REPO, 2, Some(dep()), true, now);
        assert!(!r.warnings()[0].1.urgent(now));
        assert_eq!(r.log_due(now).len(), 1);
        r.unreadable("docker", "owner/private");
        assert!(r.warnings()[0].1.urgent(now));
        assert_eq!(r.log_due(now).len(), 1, "urgent is logged at once");

        r.finished("docker", cand(3));
        r.finished("docker", private(4));
        assert!(
            r.warnings()[0].1.urgent(now),
            "its next job changes nothing"
        );
        assert_eq!(r.due(now + every)[0].1, cand(3));
        // Alone, it is still tried: the token may have gained the permission.
        r.finished("docker", private(5));
        assert_eq!(r.due(now + 2 * every)[0].1, private(5));
        r.observed("docker", "owner/private", 5, Some(dep()), true, now);
        assert!(r.profiles["docker"].unreadable.is_empty());
    }

    /// With one repo on the profile there is nobody to agree with, and nobody
    /// else to mislead.
    #[test]
    fn a_profile_of_one_repo_escalates_on_its_word() {
        let now = at("2026-09-22T10:00:00Z");
        let mut r = Retirements::default();
        r.observed("docker", REPO, 1, Some(dep()), true, now);
        assert!(r.warnings()[0].1.urgent(now));
    }

    #[test]
    fn the_jobs_kept_for_a_sample_are_bounded() {
        let mut r = Retirements::default();
        for i in 0..100 {
            let c = Candidate {
                repo: format!("owner/demo-{i}"),
                ..cand(i)
            };
            r.finished("docker", c);
        }
        assert_eq!(r.profiles["docker"].pending.len(), MAX_PENDING);
        assert_eq!(r.due(1_000)[0].1.job_id, 99);
    }

    // --- per-profile state -----------------------------------------------------

    #[test]
    fn a_profile_is_sampled_at_most_once_per_interval() {
        let every = SAMPLE_EVERY.as_millis() as u64;
        let mut r = Retirements::default();
        assert!(
            r.due(1_000).is_empty(),
            "nothing finished, nothing to sample"
        );
        r.finished("docker", cand(1));
        r.finished("docker", cand(2));
        assert_eq!(r.due(1_000), vec![("docker".to_string(), cand(2))]);
        r.finished("docker", cand(3));
        assert!(r.due(1_000 + every - 1).is_empty(), "inside the interval");
        assert_eq!(r.due(1_000 + every), vec![("docker".to_string(), cand(3))]);
        assert!(r.due(1_000 + 3 * every).is_empty(), "taken once");
    }

    #[test]
    fn an_annotation_read_for_free_counts_as_the_sample() {
        let mut r = Retirements::default();
        r.observed("docker", REPO, 7, None, true, 1_000);
        r.finished("docker", cand(8));
        assert!(r.due(2_000).is_empty());
    }

    #[test]
    fn a_warning_is_raised_once_and_cleared_by_a_job_that_ran_clean() {
        let mut r = Retirements::default();
        assert_eq!(
            r.observed("docker", REPO, 1, Some(dep()), true, 1_000),
            Change::Raised
        );
        assert_eq!(
            r.observed("docker", REPO, 2, Some(dep()), true, 2_000),
            Change::Unchanged
        );
        assert_eq!(r.runner_version("docker"), Some("2.335.1"));
        let w = r.warnings();
        assert_eq!(w.len(), 1);
        assert_eq!((w[0].1.job_id, w[0].1.seen_ms), (2, 2_000));
        // A runner that died before its first step says nothing either way.
        assert_eq!(
            r.observed("docker", REPO, 3, None, false, 3_000),
            Change::Unchanged
        );
        assert_eq!(r.warnings().len(), 1);
        assert_eq!(
            r.observed("docker", REPO, 4, None, true, 4_000),
            Change::Cleared
        );
        assert!(r.warnings().is_empty());
        assert_eq!(
            r.observed("docker", REPO, 5, None, true, 5_000),
            Change::Unchanged
        );
    }

    #[test]
    fn a_changed_deprecation_is_raised_again() {
        let mut r = Retirements::default();
        r.observed("docker", REPO, 1, Some(dep()), true, 1_000);
        let next = parse_deprecation(
            "Runner Version 2.337.0 will no longer be able to run jobs on March 1, 2027.",
        );
        assert_eq!(
            r.observed("docker", REPO, 2, next, true, 2_000),
            Change::Raised
        );
        assert_eq!(r.runner_version("docker"), Some("2.337.0"));
    }

    #[test]
    fn a_warning_is_logged_once_per_utc_day_and_at_once_when_new() {
        let mut r = Retirements::default();
        let day1 = at("2026-09-01T10:00:00Z");
        assert!(r.log_due(day1).is_empty());
        r.observed("docker", REPO, 1, Some(dep()), true, day1);
        assert_eq!(r.log_due(day1).len(), 1);
        assert!(r.log_due(day1 + 60_000).is_empty(), "same day");
        assert_eq!(r.log_due(at("2026-09-02T00:00:01Z")).len(), 1, "next day");
        // A changed deprecation does not wait for tomorrow.
        let next = parse_deprecation(
            "Runner Version 2.337.0 will no longer be able to run jobs on March 1, 2027.",
        );
        r.observed("docker", REPO, 2, next, true, at("2026-09-02T00:00:02Z"));
        assert_eq!(r.log_due(at("2026-09-02T00:00:03Z")).len(), 1);
    }

    #[test]
    fn profiles_are_independent() {
        let mut r = Retirements::default();
        r.observed("docker", REPO, 1, Some(dep()), true, 1_000);
        r.observed("other", REPO, 2, None, true, 1_000);
        assert_eq!(r.warnings().len(), 1);
        assert_eq!(r.warnings()[0].0, "docker");
        assert_eq!(r.runner_version("other"), None);
    }
}
