//! The mirrors that carry faber's GitHub token stay off beside dind: the
//! interim until the token leaves every VM (guide/git-mirror.md, "Not beside
//! dind").
//!
//! Both put the token on the Docker engine that runs jobs. A git mirror's
//! refresh mounts it into a container there (ADR-0035 §1), and `[mirror.lfs]`
//! keeps it in the `faber-mirror-auth` volume for as long as the mirror runs
//! (ADR-0047 §4). It is faber's one token, so it carries Administration: write on
//! every watched repo (ADR-0027). A job given dind is root on that engine
//! (ADR-0026), and root reads any volume and any container there. The owner
//! decided that no GitHub credential may enter a VM; a broker on the host, in an
//! ADR of its own, will keep it out. Until then:
//!
//! 1. **Refused where a human is looking.** `faber check-config` and the
//!    settings save refuse `git_mirror` and `[mirror.lfs]` while any docker
//!    profile grants dind: `dind = true`, or no `dind` key ([`config_error`]).
//! 2. **Off, and said so, at boot.** The daemon never refuses to start over a
//!    config (AGENTS.md). It leaves both off, warns at every boot and puts a
//!    notice on the dashboard ([`Verdict`]).
//! 3. **The engine is remembered.** Once this host's engine has granted dind, a
//!    job may have left something on it that reads the token later, so the
//!    mirrors stay off on it after every profile denies dind. The marker is a
//!    file in faber's state directory ([`MARKER_FILE`]), out of every job's
//!    reach: one kept on the engine is exactly what such a job could delete.
//!    faber has written it only since it began refusing these mirrors, so a
//!    grant made before then left none, and the operator creates it by hand
//!    ([`marked`]).
//! 4. **What the token touched goes.** While the mirrors are off, faber deletes
//!    the volumes that held the token or could steer a fetch holding it: git
//!    mirrors, their refresh credentials and `faber-mirror-auth`, selected by
//!    faber's labels, never by name ([`clean`]).
//! 5. **No dind job starts beside the token.** What the config asks for now says
//!    nothing about what an earlier config left on the engine. So from boot until
//!    the engine is known to hold no copy of the token, a claim that gets dind
//!    waits, parked and saying why ([`Hold`]). Jobs without dind never wait for it.
//!
//! The npm half of `[mirror]` carries no token and is untouched.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::backend::{Backend, Profile};
use crate::config::{BackendKind, FileConfig};
use crate::docker::{
    self, CredentialFill, CredentialVolume, KIND_GIT_AUTH, KIND_GIT_MIRROR, KIND_GIT_MIRROR_WORK,
    KIND_MIRROR_AUTH, LABEL_KIND, LABEL_OWNED,
};
use crate::mirror::MirrorPolicy;
use crate::untrusted;

/// The marker that this host's Docker engine has granted dind, in faber's state
/// directory ([`marker_path`]).
pub const MARKER_FILE: &str = "engine-dind.json";

/// The dashboard notice's `kind` while a mirror the config asks for is off here.
pub const NOTICE_KIND: &str = "mirrors_beside_dind";

/// The dashboard notice's `kind` while a copy of the token is still on the
/// engine ([`Hold::notice`]).
pub const HELD_NOTICE_KIND: &str = "token_beside_dind";

/// The volumes that held the token itself. Deleted first while the mirrors are
/// off, and what a claim with dind waits for ([`Hold`]).
pub const CREDENTIAL_KINDS: [&str; 2] = [KIND_GIT_AUTH, KIND_MIRROR_AUTH];

/// The containers of faber's that mount a credential volume and that nothing in
/// this process started: a refresh, or the fill that writes the file. While the
/// mirrors are off neither runs, so one that is there is a leftover. The mirror
/// container is not among them: [`crate::mirror`] removes it.
const HOLDER_KINDS: [&str; 3] = [KIND_GIT_MIRROR_WORK, KIND_GIT_AUTH, KIND_MIRROR_AUTH];

/// How long a cleanup waits before trying again what it could not delete: a
/// volume a container still mounts.
const RETRY: Duration = Duration::from_secs(60);

/// The same while claims with dind may be waiting for it ([`Hold`]).
const HELD_RETRY: Duration = Duration::from_secs(5);

/// How long `run --once` waits for its one cleanup pass ([`prepare`]). A few
/// Docker calls on an engine that answers.
const ONCE_LIMIT: Duration = Duration::from_secs(120);

/// Where the docs explain all of this, for the operator-facing sentences.
const DOCS: &str = "guide/git-mirror.md, \"Not beside dind\"";

// --- the decision (pure) ---------------------------------------------------------

/// What a config asks of the two mirrors that carry faber's token.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenMirrors {
    /// A profile sets `git_mirror = true`.
    pub git: bool,
    /// `[mirror.lfs]` is written.
    pub lfs: bool,
}

impl TokenMirrors {
    /// What `cfg` asks for.
    pub fn of(cfg: &FileConfig) -> Self {
        Self {
            git: cfg.profiles.iter().any(|p| p.git_mirror),
            lfs: cfg.mirror.as_ref().is_some_and(|m| m.lfs.is_some()),
        }
    }

    /// Whether either is asked for.
    pub fn any(self) -> bool {
        self.git || self.lfs
    }

    /// The keys asked for, as a sentence names them.
    fn names(self) -> &'static str {
        match (self.git, self.lfs) {
            (true, true) => "git_mirror and [mirror.lfs]",
            (true, false) => "git_mirror",
            _ => "[mirror.lfs]",
        }
    }

    /// [`Self::names`], then the verb that agrees with them.
    fn subject_is(self) -> String {
        let verb = if self.git && self.lfs { "are" } else { "is" };
        format!("{} {verb}", self.names())
    }

    /// The pronoun and verb that start the next sentence about them.
    fn they_stay(self) -> &'static str {
        if self.git && self.lfs {
            "They stay"
        } else {
            "It stays"
        }
    }
}

/// The docker profiles that grant dind: `dind = true`, or no `dind` key, which
/// still grants (ADR-0013).
pub fn granting_profiles(cfg: &FileConfig) -> Vec<String> {
    cfg.profiles
        .iter()
        .filter(|p| p.backend == BackendKind::Docker && p.dind != Some(false))
        .map(|p| p.name.clone())
        .collect()
}

/// `profile 'a' grants`, `profiles 'a' and 'b' grant`, `profiles 'a', 'b' and
/// 'c' grant`.
fn profiles_grant(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("'{n}'")).collect();
    match quoted.as_slice() {
        [] => "no profile grants".to_string(),
        [one] => format!("profile {one} grants"),
        [rest @ .., last] => format!("profiles {} and {last} grant", rest.join(", ")),
    }
}

/// What `faber check-config` and the settings save refuse: a mirror that carries
/// faber's token on a host with a profile that grants dind. Policy, not
/// structure, so an unattended update is never held back over it.
pub fn config_error(cfg: &FileConfig) -> Option<String> {
    let asked = TokenMirrors::of(cfg);
    let granting = granting_profiles(cfg);
    if !asked.any() || granting.is_empty() {
        return None;
    }
    Some(format!(
        "{} would put faber's GitHub token, which carries Administration: write on every \
         watched repo (ADR-0027), on the Docker engine where a dind job is root: {} dind \
         (`dind = true`, or no `dind` key). Turn {} off, or set dind = false on every docker \
         profile, which is enough only on an engine that has never granted dind. A grant made \
         before faber began refusing this left no engine marker: if this host made one, create \
         the marker before the daemon restarts ({DOCS})",
        asked.names(),
        profiles_grant(&granting),
        asked.names()
    ))
}

/// Why the mirrors are off on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// These docker profiles grant dind now.
    Granted(Vec<String>),
    /// None does now, but this host's engine has: the marker is there.
    Marked,
}

/// What boot does about the mirrors that carry faber's token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// What the config asks for.
    pub asked: TokenMirrors,
    /// Why they are off, or `None`: they run as the config says.
    pub cause: Option<Cause>,
    /// This boot is the first to see the engine grant dind, so the marker is
    /// written now.
    pub mark: bool,
}

/// Decide from the config and whether the marker is there.
pub fn decide(cfg: &FileConfig, marked: bool) -> Verdict {
    let granting = granting_profiles(cfg);
    let granted = !granting.is_empty();
    let cause = if granted {
        Some(Cause::Granted(granting))
    } else if marked {
        Some(Cause::Marked)
    } else {
        None
    };
    Verdict {
        asked: TokenMirrors::of(cfg),
        cause,
        mark: granted && !marked,
    }
}

impl Verdict {
    /// Whether the mirrors are off here.
    pub fn refused(&self) -> bool {
        self.cause.is_some()
    }

    /// Leave both off in what this process runs: no profile mounts a git mirror,
    /// so the git mirror is never configured, and the pull-through mirror runs
    /// without LFS, which takes its credential away at its next pass. The file
    /// itself is left as written.
    pub fn apply(&self, profiles: &mut [Profile], mirror: &mut Option<MirrorPolicy>) {
        if !self.refused() {
            return;
        }
        for p in profiles {
            if let Backend::Docker(d) = &mut p.backend {
                d.git_mirror = false;
            }
        }
        if let Some(m) = mirror {
            m.lfs = None;
        }
    }

    /// The boot warning, also the dashboard notice: only while a mirror the
    /// config asks for is off. `marker` is where the marker is kept.
    pub fn warning(&self, marker: Option<&Path>) -> Option<String> {
        if !self.asked.any() {
            return None;
        }
        let subject = self.asked.subject_is();
        let they_stay = self.asked.they_stay();
        match self.cause.as_ref()? {
            Cause::Granted(names) => Some(format!(
                "{subject} off: {} dind (`dind = true`, or no `dind` key), and a dind job is root \
                 on the Docker engine that would hold faber's GitHub token, which carries \
                 Administration: write on every watched repo. {they_stay} off on this engine from \
                 now on, even once every profile says dind = false ({DOCS})",
                profiles_grant(names)
            )),
            Cause::Marked => Some(format!(
                "{subject} off: this host's Docker engine has granted dind before, and a job that \
                 was root on it may have left something behind that would read faber's GitHub \
                 token. {they_stay} off on this engine; {DOCS} says how to start from a fresh \
                 one. Marker: {}",
                marker.map_or_else(|| MARKER_FILE.to_string(), |p| p.display().to_string())
            )),
        }
    }
}

// --- the marker ------------------------------------------------------------------

/// What faber writes in the marker file: when it first saw this engine grant
/// dind. faber goes by the file's presence alone ([`marked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    pub since_ms: u64,
}

/// The marker's place: faber's state directory, which job code cannot reach.
/// `None` without one.
pub fn marker_path() -> Option<PathBuf> {
    crate::platform::state_dir().map(|dir| dir.join(MARKER_FILE))
}

/// Whether the marker is at `path`. Fails closed: anything there counts, read
/// or not, and so does a path that cannot be looked at. So an empty file an
/// operator creates to record a grant from before the marker counts too.
pub fn marked(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            warn!(
                "{}: {e} — treating this host's Docker engine as one that has granted dind",
                path.display()
            );
            true
        }
    }
}

/// Write the marker at `path`, through a temporary file so a crash leaves
/// either none or a whole one.
pub fn write_marker(path: &Path, since_ms: u64) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&Marker { since_ms })?)?;
    std::fs::rename(&tmp, path)
}

/// Boot's half: read the marker at `marker`, decide from `cfg`, and write the
/// marker the first time this engine is seen granting dind.
pub fn at_boot(cfg: &FileConfig, marker: Option<&Path>, now_ms: u64) -> Verdict {
    let verdict = decide(cfg, marker.is_some_and(marked));
    if !verdict.mark {
        return verdict;
    }
    match marker.map(|path| (path, write_marker(path, now_ms))) {
        Some((path, Ok(()))) => info!(
            "this host's Docker engine grants dind: git_mirror and [mirror.lfs] stay off on it \
             from now on (marker {}; {DOCS})",
            path.display()
        ),
        Some((path, Err(e))) => warn!(
            "could not record at {} that this host's Docker engine grants dind ({e}): \
             git_mirror and [mirror.lfs] are off while a profile grants it, but would come \
             back once none does",
            path.display()
        ),
        None => warn!(
            "no state directory to record that this host's Docker engine grants dind in: \
             git_mirror and [mirror.lfs] are off while a profile grants it, but would come back \
             once none does"
        ),
    }
    verdict
}

// --- the hold --------------------------------------------------------------------

/// Why no job with dind starts yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    /// Docker has not said yet whether the engine holds a copy of the token.
    Unchecked,
    /// These containers and volumes hold one.
    Left(Vec<String>),
    /// `run --once` looked, and could not make sure that none is left. Nothing
    /// looks again, so a claim with dind is released rather than parked.
    GaveUp(String),
}

impl Held {
    /// The reason a parked claim shows.
    pub fn why(&self) -> String {
        match self {
            Held::Unchecked => "checking that the Docker engine holds no copy of faber's GitHub \
                                token before a job with dind starts on it"
                .to_string(),
            Held::Left(names) => format!(
                "a copy of faber's GitHub token is still on the Docker engine ({}): faber is \
                 removing it, and starts no job with dind until it is gone",
                untrusted::for_log(&names.join(", "), 300)
            ),
            Held::GaveUp(why) => why.clone(),
        }
    }
}

/// Whether claims with dind wait for the token to leave the engine. Open unless
/// boot armed it ([`prepare`]), which it does only while the mirrors are off.
/// The cleanup alone opens it, and nothing in the process puts the token back on
/// the engine after that, so an open hold stays open.
///
/// A volume Docker keeps refusing to delete does not hold for good: it is
/// emptied instead, and an empty one holds nothing. What can still hold is an
/// engine that will not remove a running container, or will neither delete a
/// volume nor run a container that writes to it. The claims, the notice
/// ([`Hold::notice`]) and the log then say so, and every pass tries again.
#[derive(Debug)]
pub struct Hold(watch::Sender<Option<Held>>);

impl Default for Hold {
    fn default() -> Self {
        Self(watch::channel(None).0)
    }
}

impl Hold {
    /// Hold claims with dind until [`clean`] has looked. Called at boot, before
    /// anything can be claimed.
    pub fn arm(&self) {
        self.0.send_replace(Some(Held::Unchecked));
    }

    /// What a pass found. An open hold stays open, so a Docker that misses one
    /// listing later on holds nobody.
    fn settle(&self, held: Option<Held>) {
        self.0.send_if_modified(|now| {
            let changed = now.is_some() && *now != held;
            if changed {
                *now = held;
            }
            changed
        });
    }

    /// Nothing looks again after this: a hold that is still closed says why, in
    /// the log too, and turns claims with dind away.
    pub(crate) fn give_up(&self) {
        let held = self.0.borrow().clone();
        let why = match held {
            None | Some(Held::GaveUp(_)) => return,
            Some(Held::Unchecked) => {
                "Docker did not say whether the engine holds a copy of faber's GitHub token"
                    .to_string()
            }
            Some(Held::Left(names)) => format!(
                "a copy of faber's GitHub token is still on the Docker engine ({})",
                untrusted::for_log(&names.join(", "), 300)
            ),
        };
        let why = format!("{why}, so this cycle starts no job with dind ({DOCS})");
        warn!("{why}");
        self.settle(Some(Held::GaveUp(why)));
    }

    /// Armed, with `name` found on the engine.
    #[cfg(test)]
    pub(crate) fn find(&self, name: &str) {
        self.arm();
        self.settle(Some(Held::Left(vec![name.to_string()])));
    }

    /// Open it, as a pass that found nothing does.
    #[cfg(test)]
    pub(crate) fn open(&self) {
        self.settle(None);
    }

    /// The hold as it changes: `None` is open.
    pub fn watch(&self) -> watch::Receiver<Option<Held>> {
        self.0.subscribe()
    }

    /// The dashboard notice while a copy of the token was found and is not gone.
    /// Not while Docker has yet to answer: a claim that waits says that itself.
    pub fn notice(&self) -> Option<String> {
        let held = self.0.borrow().clone()?;
        matches!(held, Held::Left(_)).then(|| {
            format!(
                "{}. Jobs without dind run as usual. If this stays, the log says what Docker \
                 refused ({DOCS})",
                held.why()
            )
        })
    }
}

// --- the cleanup -----------------------------------------------------------------

/// The Docker calls of the cleanup: faber's Docker in production
/// ([`DockerVolumes`]), a fake in tests.
pub trait Volumes: Send + Sync {
    /// The names of every volume labelled faber's (`org.faber.owned=true`) and of
    /// `kind` (`org.faber.kind`).
    fn labelled(&self, kind: &str) -> impl Future<Output = anyhow::Result<Vec<String>>> + Send;

    /// Delete the volume `name`: `Ok(false)` when it was already gone.
    fn remove(&self, name: &str) -> impl Future<Output = anyhow::Result<bool>> + Send;

    /// The mirror containers that run with the token. The daemon's mirror loops
    /// ([`crate::mirror`]) remove them; its cleanup only waits for them.
    fn running_mirrors(&self) -> impl Future<Output = anyhow::Result<Vec<String>>> + Send;

    /// Remove those containers now, for `run --once`, which runs no mirror loop.
    fn withdraw_mirrors(&self) -> impl Future<Output = ()> + Send;

    /// Remove faber's own leftover containers ([`HOLDER_KINDS`]) that mount the
    /// volume `name`.
    fn release(&self, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Overwrite the credential in the volume `name` of `kind` with nothing.
    fn empty(&self, kind: &str, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// faber's own Docker.
pub struct DockerVolumes {
    /// The docker profiles' images, one of which runs the container that empties
    /// a volume. Never pulled.
    pub images: Vec<String>,
}

impl Volumes for DockerVolumes {
    async fn labelled(&self, kind: &str) -> anyhow::Result<Vec<String>> {
        docker::docker_lines(&ls_args(kind), docker::CLI_TIMEOUT).await
    }

    async fn remove(&self, name: &str) -> anyhow::Result<bool> {
        docker::docker_rm(&["volume", "rm", name]).await
    }

    async fn running_mirrors(&self) -> anyhow::Result<Vec<String>> {
        crate::mirror::running_with_credential().await
    }

    async fn withdraw_mirrors(&self) {
        crate::mirror::remove_with_credential().await;
    }

    async fn release(&self, name: &str) -> anyhow::Result<()> {
        let lines = docker::docker_lines(&holders_args(name), docker::CLI_TIMEOUT).await?;
        for container in lines.iter().filter_map(|l| holder(l)) {
            if docker::docker_rm(&["rm", "-f", container]).await? {
                info!("mirrors beside dind: removed {container}, left mounting {name}");
            }
        }
        Ok(())
    }

    async fn empty(&self, kind: &str, name: &str) -> anyhow::Result<()> {
        let labels: Vec<String> = [
            format!("{LABEL_OWNED}=true"),
            format!("{LABEL_KIND}={kind}"),
        ]
        .into_iter()
        .flat_map(|kv| ["--label".to_string(), kv])
        .collect();
        let container = format!("{name}-empty");
        let mut last = anyhow::anyhow!("no docker profile's image to empty it with");
        for image in &self.images {
            let fill = CredentialFill {
                volume: name,
                labels: &labels,
                container: &container,
                image,
                dir: faber_mirror::CREDENTIAL_DIR,
                file: credential_file_name(kind),
                owner: None,
            };
            match CredentialVolume::fill(&fill, b"").await {
                Ok(volume) => {
                    volume.keep();
                    return Ok(());
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}

/// The file the token is in, inside a volume of `kind`.
fn credential_file_name(kind: &str) -> &'static str {
    if kind == KIND_GIT_AUTH {
        crate::git_mirror::CREDENTIAL_FILE
    } else {
        faber_mirror::CREDENTIAL_FILE
    }
}

/// `docker volume ls` of every volume carrying both of faber's labels for
/// `kind`. Labels, never names (AGENTS.md).
fn ls_args(kind: &str) -> Vec<String> {
    vec![
        "volume".into(),
        "ls".into(),
        "-q".into(),
        "--filter".into(),
        format!("label={LABEL_OWNED}=true"),
        "--filter".into(),
        format!("label={LABEL_KIND}={kind}"),
    ]
}

/// `docker ps` of faber's containers, running or not, that mount `volume`: each
/// one's kind, then its name ([`holder`]).
fn holders_args(volume: &str) -> Vec<String> {
    vec![
        "ps".into(),
        "-a".into(),
        "--filter".into(),
        format!("label={LABEL_OWNED}=true"),
        "--filter".into(),
        format!("volume={volume}"),
        "--format".into(),
        format!(r#"{{{{.Label "{LABEL_KIND}"}}}} {{{{.Names}}}}"#),
    ]
}

/// The container in a line of [`holders_args`], if its kind is one of
/// [`HOLDER_KINDS`].
fn holder(line: &str) -> Option<&str> {
    let (kind, name) = line.trim().split_once(' ')?;
    (HOLDER_KINDS.contains(&kind) && untrusted::object_name(name)).then_some(name)
}

/// The volumes of `kind`, or `None` when Docker did not say.
async fn list(volumes: &impl Volumes, kind: &str) -> Option<Vec<String>> {
    let names = match volumes.labelled(kind).await {
        Ok(names) => names,
        Err(e) => {
            debug!("mirrors beside dind: listing {kind} volumes: {e}");
            return None;
        }
    };
    let (good, bad): (Vec<_>, Vec<_>) = names
        .into_iter()
        .partition(|name| untrusted::object_name(name));
    if !bad.is_empty() {
        warn!("mirrors beside dind: a {kind} volume's name is outside Docker's alphabet");
    }
    Some(good)
}

/// Delete one volume. `false` when it is still there.
async fn delete(volumes: &impl Volumes, kind: &str, name: &str) -> bool {
    match volumes.remove(name).await {
        Ok(true) if kind == KIND_GIT_MIRROR => info!(
            "mirrors beside dind: deleted {name} ({kind}), which steered a fetch with faber's \
             GitHub token"
        ),
        // Nothing on this host may ask for it any more, so this line can be the
        // only sign that the token was here.
        Ok(true) => warn!(
            "mirrors beside dind: deleted {name} ({kind}), a copy of faber's GitHub token left on \
             the Docker engine. If a job with dind ran while it was there, regenerate the token \
             (guide/git-mirror.md, \"If a mirror ran beside dind\")"
        ),
        Ok(false) => {}
        Err(e) => {
            let why = e.to_string();
            if why.to_lowercase().contains("in use") {
                debug!("mirrors beside dind: {name} is in use — deleting it later");
            } else {
                warn_once("delete", name, format!("deleting {name}: {why}"));
            }
            return false;
        }
    }
    true
}

/// Warn that `step` keeps failing for `name` when what is said changes, and hourly
/// while it stands: a pass can come every [`HELD_RETRY`].
fn warn_once(step: &str, name: &str, what: String) {
    let key = format!("beside-dind:{step}:{name}");
    if crate::logline::repeats().fresh(&key, &what, std::time::Instant::now()) {
        warn!("mirrors beside dind: {what}");
    }
}

/// One pass: every labelled volume of [`CREDENTIAL_KINDS`], then the git mirrors,
/// deleted. Returns how many things are still there, or could not be listed; `0`
/// means done. `hold` is settled as soon as the credentials are, before the git
/// mirrors: those hold no token, and a running job may mount one for hours.
///
/// A volume a container still mounts is refused `in use` by the daemon. A git
/// mirror is then left for the next pass, so nothing a running job holds is
/// pulled from under it. A credential volume is mounted by no job of faber's: the
/// leftover containers that mount it go first ([`Volumes::release`]), and one
/// that still cannot be deleted is emptied, but only once those containers and
/// every mirror are gone, since a process may have read the token already.
/// `emptied` remembers those, so each is emptied once.
pub async fn clean_once(
    volumes: &impl Volumes,
    hold: &Hold,
    emptied: &mut HashSet<String>,
) -> usize {
    let mut unknown = 0;
    let mut holding = match volumes.running_mirrors().await {
        Ok(names) => names,
        Err(e) => {
            debug!("mirrors beside dind: listing mirror containers: {e}");
            unknown += 1;
            Vec::new()
        }
    };
    let mirrors_gone = unknown == 0 && holding.is_empty();
    let mut left = holding.len();
    for kind in CREDENTIAL_KINDS {
        let Some(names) = list(volumes, kind).await else {
            unknown += 1;
            continue;
        };
        for name in names {
            let released = match volumes.release(&name).await {
                Ok(()) => true,
                Err(e) => {
                    let what = format!("removing the containers that mount {name}: {e}");
                    warn_once("release", &name, what);
                    false
                }
            };
            if delete(volumes, kind, &name).await {
                emptied.remove(&name);
                continue;
            }
            left += 1;
            if emptied.contains(&name) {
                continue;
            }
            if mirrors_gone && released {
                match volumes.empty(kind, &name).await {
                    Ok(()) => {
                        warn!(
                            "mirrors beside dind: {name} ({kind}) could not be deleted, so faber \
                             emptied it: it no longer holds faber's GitHub token. faber keeps \
                             trying to delete it"
                        );
                        emptied.insert(name);
                        continue;
                    }
                    Err(e) => warn_once(
                        "empty",
                        &name,
                        format!(
                            "{name} still holds faber's GitHub token: it can be neither deleted \
                             nor emptied ({e}). No job with dind starts until it is gone"
                        ),
                    ),
                }
            }
            holding.push(name);
        }
    }
    hold.settle(if !holding.is_empty() {
        Some(Held::Left(holding))
    } else if unknown > 0 {
        Some(Held::Unchecked)
    } else {
        None
    });

    match list(volumes, KIND_GIT_MIRROR).await {
        Some(names) => {
            for name in names {
                if !delete(volumes, KIND_GIT_MIRROR, &name).await {
                    left += 1;
                }
            }
        }
        None => unknown += 1,
    }
    left + unknown
}

/// Boot's step before anything is claimed, while the mirrors are off: close
/// `hold`, then clean. The daemon cleans in the background until nothing is left
/// ([`clean`]), and claims with dind park meanwhile. `run --once` has no
/// background: it waits for one pass, at most [`ONCE_LIMIT`], and if that leaves
/// the hold closed, claims with dind are turned away for its one cycle rather
/// than parked for good.
pub async fn prepare(volumes: impl Volumes + 'static, hold: &Arc<Hold>, once: bool) {
    hold.arm();
    if !once {
        tokio::spawn(clean(volumes, hold.clone()));
        return;
    }
    let mut emptied = HashSet::new();
    let pass = async {
        volumes.withdraw_mirrors().await;
        clean_once(&volumes, hold, &mut emptied).await
    };
    if tokio::time::timeout(ONCE_LIMIT, pass).await.is_err() {
        warn!("mirrors beside dind: the cleanup did not finish within {ONCE_LIMIT:?}");
    }
    hold.give_up();
}

/// Delete what the token touched, pass after pass until one leaves nothing, and
/// open `hold` once no copy of the token is left. On a host that never ran a
/// mirror, a single pass of four listings.
async fn clean(volumes: impl Volumes, hold: Arc<Hold>) {
    let mut emptied = HashSet::new();
    while clean_once(&volumes, &hold, &mut emptied).await > 0 {
        let held = hold.0.borrow().is_some();
        tokio::time::sleep(if held { HELD_RETRY } else { RETRY }).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// The docker profile every case starts from, with `dind` and `extra` as given.
    fn config(dind: &str, extra: &str, tail: &str) -> FileConfig {
        FileConfig::load_from_str(
            &format!(
                r#"
                [[profile]]
                name = "linux-docker"
                labels = ["faber", "docker"]
                backend = "docker"
                image = "ghcr.io/owner/my-runner:latest"
                {dind}
                {extra}

                {tail}
                "#
            ),
            "test",
        )
        .unwrap()
    }

    const BOTH: &str = "[mirror]\n[mirror.lfs]\n[mirror.npm]\n";

    fn scratch(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "faber-beside-dind-{what}-{}-{}",
            std::process::id(),
            crate::audit::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // --- refused where a human is looking --------------------------------------

    #[test]
    fn validate_refuses_either_mirror_beside_an_unstated_or_granted_dind() {
        for dind in ["", "dind = true"] {
            for (extra, tail, named) in [
                ("git_mirror = true", "", "git_mirror would put"),
                ("mirror = true", BOTH, "[mirror.lfs] would put"),
                (
                    "git_mirror = true\nmirror = true",
                    BOTH,
                    "git_mirror and [mirror.lfs]",
                ),
            ] {
                let cfg = config(dind, extra, tail);
                let errs = cfg.validate();
                assert!(
                    errs.iter().any(|e| e.contains(named)
                        && e.contains("profile 'linux-docker' grants dind")
                        && e.contains("set dind = false on every docker profile")
                        && e.contains("create the marker before the daemon restarts")),
                    "{dind:?} {extra:?}: {errs:?}"
                );
            }
        }
    }

    #[test]
    fn validate_lets_them_be_beside_a_denied_dind_and_npm_beside_any() {
        let cfg = config("dind = false", "git_mirror = true\nmirror = true", BOTH);
        assert_eq!(config_error(&cfg), None);
        assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());
        let npm_only = config("", "mirror = true", "[mirror]\n[mirror.npm]\n");
        assert_eq!(config_error(&npm_only), None);
    }

    #[test]
    fn every_granting_profile_is_named_and_a_macos_one_never_is() {
        let cfg = FileConfig::load_from_str(
            r#"
            [[profile]]
            name = "a"
            labels = ["faber", "a"]
            backend = "docker"
            image = "ghcr.io/owner/my-runner:latest"
            git_mirror = true

            [[profile]]
            name = "b"
            labels = ["faber", "b"]
            backend = "docker"
            image = "ghcr.io/owner/my-runner:latest"
            dind = true

            [[profile]]
            name = "c"
            labels = ["faber", "c"]
            backend = "docker"
            image = "ghcr.io/owner/my-runner:latest"
            dind = false

            [[profile]]
            name = "mac"
            labels = ["faber", "mac"]
            backend = "macos-vm"
            image = "macos-27"
            "#,
            "test",
        )
        .unwrap();
        assert_eq!(granting_profiles(&cfg), vec!["a", "b"]);
        assert!(config_error(&cfg)
            .unwrap()
            .contains("profiles 'a' and 'b' grant dind"));
        assert_eq!(
            profiles_grant(&["a".into(), "b".into(), "c".into()]),
            "profiles 'a', 'b' and 'c' grant"
        );
    }

    // --- off, and said so, at boot ---------------------------------------------

    #[test]
    fn boot_leaves_both_mirrors_off_with_a_warning_and_marks_the_engine() {
        let dir = scratch("boot");
        let marker = dir.join(MARKER_FILE);
        let cfg = config("", "git_mirror = true\nmirror = true", BOTH);

        let verdict = at_boot(&cfg, Some(&marker), 1_000);
        assert!(verdict.refused() && verdict.mark);
        assert_eq!(
            verdict.cause,
            Some(Cause::Granted(vec!["linux-docker".to_string()]))
        );
        let written: Marker = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(written, Marker { since_ms: 1_000 });

        let mut profiles = cfg.clone().into_profiles("2.330.0").unwrap();
        let mut mirror = cfg.mirror_policy();
        assert!(mirror.as_ref().unwrap().lfs.is_some());
        verdict.apply(&mut profiles, &mut mirror);
        for p in &profiles {
            if let Backend::Docker(d) = &p.backend {
                assert!(
                    !d.git_mirror,
                    "profile {} still mounts a git mirror",
                    p.name
                );
                assert!(d.mirror, "the npm half is untouched");
            }
        }
        let mirror = mirror.expect("the pull-through mirror still runs");
        assert_eq!(mirror.lfs, None);
        assert!(mirror.npm.is_some(), "npm carries no token and stays on");

        let warning = verdict.warning(Some(&marker)).unwrap();
        assert!(
            warning.starts_with(
                "git_mirror and [mirror.lfs] are off: profile 'linux-docker' grants dind"
            ),
            "{warning}"
        );
        assert!(warning.contains("Administration: write"), "{warning}");
        assert!(warning.contains("even once every profile says dind = false"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_marked_engine_keeps_them_off_after_dind_is_denied() {
        let dir = scratch("marked");
        let marker = dir.join(MARKER_FILE);
        write_marker(&marker, 5).unwrap();
        let cfg = config("dind = false", "git_mirror = true", "");
        assert!(cfg.validate().is_empty(), "the file itself is fine");

        let verdict = at_boot(&cfg, Some(&marker), 9);
        assert_eq!(verdict.cause, Some(Cause::Marked));
        assert!(!verdict.mark, "the marker is written once");
        let written: Marker = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(written.since_ms, 5, "and never moved");
        let mut profiles = cfg.clone().into_profiles("2.330.0").unwrap();
        verdict.apply(&mut profiles, &mut None);
        assert!(profiles.iter().all(|p| match &p.backend {
            Backend::Docker(d) => !d.git_mirror,
            _ => true,
        }));
        let warning = verdict.warning(Some(&marker)).unwrap();
        assert!(warning
            .starts_with("git_mirror is off: this host's Docker engine has granted dind before"));
        assert!(warning.contains(&marker.display().to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_engine_that_never_granted_dind_runs_them_as_written() {
        let dir = scratch("clean");
        let marker = dir.join(MARKER_FILE);
        let cfg = config("dind = false", "git_mirror = true\nmirror = true", BOTH);
        let verdict = at_boot(&cfg, Some(&marker), 1);
        assert!(!verdict.refused() && !verdict.mark);
        assert!(!marker.exists());
        let mut profiles = cfg.clone().into_profiles("2.330.0").unwrap();
        let mut mirror = cfg.mirror_policy();
        verdict.apply(&mut profiles, &mut mirror);
        assert!(profiles.iter().any(|p| match &p.backend {
            Backend::Docker(d) => d.git_mirror,
            _ => false,
        }));
        assert!(mirror.unwrap().lfs.is_some());
        assert_eq!(verdict.warning(Some(&marker)), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_host_that_asks_for_neither_is_marked_but_not_warned() {
        let dir = scratch("quiet");
        let marker = dir.join(MARKER_FILE);
        let verdict = at_boot(&config("", "", ""), Some(&marker), 1);
        assert!(verdict.refused() && verdict.mark && marker.exists());
        assert_eq!(verdict.warning(Some(&marker)), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_marker_path_counts_as_marked() {
        let dir = scratch("unreadable");
        // A path through a file fails with "not a directory", not "not found".
        let file = dir.join("file");
        std::fs::write(&file, "").unwrap();
        assert!(marked(&file.join(MARKER_FILE)));
        assert!(!marked(&dir.join(MARKER_FILE)));
        std::fs::write(dir.join(MARKER_FILE), "not json").unwrap();
        assert!(
            marked(&dir.join(MARKER_FILE)),
            "content is never needed to count"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- what the token touched goes -------------------------------------------

    /// Docker as the cleanup sees it: volumes by name, each with the kind label
    /// faber stamped, or none; some still mounted.
    #[derive(Default)]
    struct FakeVolumes {
        volumes: Mutex<BTreeMap<String, Option<&'static str>>>,
        in_use: Mutex<Vec<String>>,
        /// Volumes only a leftover container of faber's own mounts.
        held_by_leftover: Mutex<Vec<String>>,
        /// Mirror containers running with the token.
        mirrors: Mutex<Vec<String>>,
        listed: Mutex<Vec<String>>,
        removed: Mutex<Vec<String>>,
        emptied: Mutex<Vec<String>>,
        no_empty: Mutex<bool>,
        no_release: Mutex<bool>,
        /// A Docker that takes the call and never answers.
        hangs: Mutex<bool>,
        down: Mutex<bool>,
    }

    impl FakeVolumes {
        fn with(volumes: &[(&str, &'static str)]) -> Self {
            let docker = Self::default();
            for (name, kind) in volumes {
                docker
                    .volumes
                    .lock()
                    .unwrap()
                    .insert(name.to_string(), Some(*kind));
            }
            docker
        }
    }

    impl Volumes for FakeVolumes {
        async fn labelled(&self, kind: &str) -> anyhow::Result<Vec<String>> {
            anyhow::ensure!(
                !*self.down.lock().unwrap(),
                "Cannot connect to the Docker daemon"
            );
            self.listed.lock().unwrap().push(kind.to_string());
            Ok(self
                .volumes
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, k)| **k == Some(kind))
                .map(|(name, _)| name.clone())
                .collect())
        }

        async fn remove(&self, name: &str) -> anyhow::Result<bool> {
            let mounted = |by: &Mutex<Vec<String>>| by.lock().unwrap().iter().any(|n| n == name);
            if mounted(&self.in_use) || mounted(&self.held_by_leftover) {
                anyhow::bail!("Error response from daemon: remove {name}: volume is in use");
            }
            self.removed.lock().unwrap().push(name.to_string());
            Ok(self.volumes.lock().unwrap().remove(name).is_some())
        }

        async fn running_mirrors(&self) -> anyhow::Result<Vec<String>> {
            anyhow::ensure!(
                !*self.down.lock().unwrap(),
                "Cannot connect to the Docker daemon"
            );
            Ok(self.mirrors.lock().unwrap().clone())
        }

        async fn withdraw_mirrors(&self) {
            let hangs = *self.hangs.lock().unwrap();
            if hangs {
                std::future::pending::<()>().await;
            }
            if !*self.down.lock().unwrap() {
                self.mirrors.lock().unwrap().clear();
            }
        }

        async fn release(&self, name: &str) -> anyhow::Result<()> {
            anyhow::ensure!(!*self.no_release.lock().unwrap(), "docker exited 1");
            self.held_by_leftover.lock().unwrap().retain(|n| n != name);
            Ok(())
        }

        async fn empty(&self, _kind: &str, name: &str) -> anyhow::Result<()> {
            anyhow::ensure!(!*self.no_empty.lock().unwrap(), "docker exited 125");
            self.emptied.lock().unwrap().push(name.to_string());
            Ok(())
        }
    }

    /// Shared, so a test can change it while [`clean`] runs.
    impl Volumes for Arc<FakeVolumes> {
        async fn labelled(&self, kind: &str) -> anyhow::Result<Vec<String>> {
            (**self).labelled(kind).await
        }
        async fn remove(&self, name: &str) -> anyhow::Result<bool> {
            (**self).remove(name).await
        }
        async fn running_mirrors(&self) -> anyhow::Result<Vec<String>> {
            (**self).running_mirrors().await
        }
        async fn withdraw_mirrors(&self) {
            (**self).withdraw_mirrors().await
        }
        async fn release(&self, name: &str) -> anyhow::Result<()> {
            (**self).release(name).await
        }
        async fn empty(&self, kind: &str, name: &str) -> anyhow::Result<()> {
            (**self).empty(kind, name).await
        }
    }

    /// The hold as boot leaves it.
    fn armed() -> Hold {
        let hold = Hold::default();
        hold.arm();
        hold
    }

    fn held(hold: &Hold) -> Option<Held> {
        hold.watch().borrow().clone()
    }

    fn left(names: &[&str]) -> Option<Held> {
        Some(Held::Left(names.iter().map(|n| n.to_string()).collect()))
    }

    #[tokio::test]
    async fn the_cleanup_deletes_the_labelled_volumes_and_nothing_else() {
        let docker = FakeVolumes::default();
        {
            let mut v = docker.volumes.lock().unwrap();
            v.insert("faber-git-owner-demo".into(), Some(KIND_GIT_MIRROR));
            v.insert("faber-gitauth-refresh-1-0".into(), Some(KIND_GIT_AUTH));
            v.insert("faber-mirror-auth".into(), Some(KIND_MIRROR_AUTH));
            // The names, without the labels: not faber's to delete (AGENTS.md).
            v.insert("faber-git-owner-other".into(), None);
            v.insert("faber-mirror-auth-copy".into(), None);
            // faber's, but nothing the token touched.
            v.insert("faber-cache-owner-demo".into(), Some(docker::KIND_CACHE));
            v.insert("faber-mirror-cache".into(), Some(docker::KIND_MIRROR));
        }
        docker
            .in_use
            .lock()
            .unwrap()
            .push("faber-git-owner-demo".into());

        let (hold, mut emptied) = (armed(), HashSet::new());
        assert_eq!(
            clean_once(&docker, &hold, &mut emptied).await,
            1,
            "the mounted one is left"
        );
        assert_eq!(
            *docker.listed.lock().unwrap(),
            [KIND_GIT_AUTH, KIND_MIRROR_AUTH, KIND_GIT_MIRROR],
            "the token's own volumes first"
        );
        docker.in_use.lock().unwrap().clear();
        assert_eq!(clean_once(&docker, &hold, &mut emptied).await, 0);

        let mut removed = docker.removed.lock().unwrap().clone();
        removed.sort();
        assert_eq!(
            removed,
            vec![
                "faber-git-owner-demo",
                "faber-gitauth-refresh-1-0",
                "faber-mirror-auth"
            ]
        );
        let kept: Vec<String> = docker.volumes.lock().unwrap().keys().cloned().collect();
        assert_eq!(
            kept,
            vec![
                "faber-cache-owner-demo",
                "faber-git-owner-other",
                "faber-mirror-auth-copy",
                "faber-mirror-cache"
            ]
        );
    }

    #[tokio::test]
    async fn a_docker_that_does_not_answer_yet_is_tried_again() {
        let docker = FakeVolumes::default();
        let (hold, mut emptied) = (armed(), HashSet::new());
        *docker.down.lock().unwrap() = true;
        assert_eq!(clean_once(&docker, &hold, &mut emptied).await, 4);
        assert_eq!(
            held(&hold),
            Some(Held::Unchecked),
            "no answer is not \"none left\""
        );
        *docker.down.lock().unwrap() = false;
        assert_eq!(
            clean_once(&docker, &hold, &mut emptied).await,
            0,
            "nothing there: one pass, done"
        );
        assert_eq!(held(&hold), None);
    }

    // --- claims with dind wait for the token to go -------------------------------

    #[tokio::test]
    async fn a_git_mirror_still_mounted_holds_nobody() {
        // It holds no token, and an adopted job may mount it for hours.
        let docker = FakeVolumes::with(&[("faber-git-owner-demo", KIND_GIT_MIRROR)]);
        docker
            .in_use
            .lock()
            .unwrap()
            .push("faber-git-owner-demo".into());
        let hold = armed();
        assert_eq!(clean_once(&docker, &hold, &mut HashSet::new()).await, 1);
        assert_eq!(held(&hold), None);

        // And an open hold stays open: a listing missed later holds nobody.
        *docker.down.lock().unwrap() = true;
        clean_once(&docker, &hold, &mut HashSet::new()).await;
        assert_eq!(held(&hold), None);
    }

    #[tokio::test]
    async fn a_mirror_that_still_runs_with_the_token_holds_until_it_is_gone() {
        let docker = FakeVolumes::with(&[("faber-mirror-auth", KIND_MIRROR_AUTH)]);
        docker.mirrors.lock().unwrap().push("faber-mirror".into());
        docker
            .in_use
            .lock()
            .unwrap()
            .push("faber-mirror-auth".into());
        let (hold, mut emptied) = (armed(), HashSet::new());
        assert!(clean_once(&docker, &hold, &mut emptied).await > 0);
        assert_eq!(held(&hold), left(&["faber-mirror", "faber-mirror-auth"]));
        assert!(
            docker.emptied.lock().unwrap().is_empty(),
            "its process may hold the token, so emptying the volume would settle nothing"
        );
        let notice = hold.notice().expect("shown on the dashboard");
        assert!(notice.contains("faber-mirror-auth"), "{notice}");

        docker.mirrors.lock().unwrap().clear();
        docker.in_use.lock().unwrap().clear();
        assert_eq!(clean_once(&docker, &hold, &mut emptied).await, 0);
        assert_eq!(held(&hold), None);
        assert_eq!(hold.notice(), None);
    }

    #[tokio::test]
    async fn a_leftover_container_of_fabers_own_does_not_keep_the_credential() {
        let docker = FakeVolumes::with(&[("faber-gitauth-refresh-1-0", KIND_GIT_AUTH)]);
        docker
            .held_by_leftover
            .lock()
            .unwrap()
            .push("faber-gitauth-refresh-1-0".into());
        let hold = armed();
        assert_eq!(clean_once(&docker, &hold, &mut HashSet::new()).await, 0);
        assert_eq!(held(&hold), None);
        assert!(docker.emptied.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_credential_that_cannot_be_deleted_is_emptied_once_and_the_hold_ends() {
        let docker = FakeVolumes::with(&[("faber-mirror-auth", KIND_MIRROR_AUTH)]);
        docker
            .in_use
            .lock()
            .unwrap()
            .push("faber-mirror-auth".into());
        *docker.no_empty.lock().unwrap() = true;
        let (hold, mut emptied) = (armed(), HashSet::new());
        assert_eq!(clean_once(&docker, &hold, &mut emptied).await, 1);
        assert_eq!(held(&hold), left(&["faber-mirror-auth"]), "it still has it");

        *docker.no_empty.lock().unwrap() = false;
        for _ in 0..2 {
            assert_eq!(
                clean_once(&docker, &hold, &mut emptied).await,
                1,
                "the volume is still to be deleted"
            );
            assert_eq!(held(&hold), None, "but it holds nothing");
        }
        assert_eq!(*docker.emptied.lock().unwrap(), ["faber-mirror-auth"]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_hold_ends_by_itself_once_docker_answers() {
        let docker = FakeVolumes::default();
        *docker.down.lock().unwrap() = true;
        let docker = Arc::new(docker);
        let hold = Arc::new(armed());
        let mut watch = hold.watch();
        let cleaning = tokio::spawn(clean(docker.clone(), hold.clone()));
        tokio::time::sleep(HELD_RETRY * 3).await;
        assert_eq!(held(&hold), Some(Held::Unchecked));
        assert_eq!(hold.notice(), None, "nothing was found");

        *docker.down.lock().unwrap() = false;
        tokio::time::timeout(HELD_RETRY * 2, watch.wait_for(Option::is_none))
            .await
            .expect("soon after Docker answers")
            .unwrap();
        cleaning.await.unwrap();
    }

    #[tokio::test]
    async fn a_leftover_container_that_will_not_go_keeps_the_hold() {
        // It may run with the token in hand, so emptying the volume would open
        // the hold beside it.
        let docker = FakeVolumes::with(&[("faber-gitauth-refresh-1-0", KIND_GIT_AUTH)]);
        docker
            .held_by_leftover
            .lock()
            .unwrap()
            .push("faber-gitauth-refresh-1-0".into());
        *docker.no_release.lock().unwrap() = true;
        let (hold, mut emptied) = (armed(), HashSet::new());
        assert_eq!(clean_once(&docker, &hold, &mut emptied).await, 1);
        assert_eq!(held(&hold), left(&["faber-gitauth-refresh-1-0"]));
        assert!(docker.emptied.lock().unwrap().is_empty());

        *docker.no_release.lock().unwrap() = false;
        assert_eq!(clean_once(&docker, &hold, &mut emptied).await, 0);
        assert_eq!(held(&hold), None);
    }

    // --- the daemon parks, one cycle turns away ----------------------------------

    fn gave_up(hold: &Hold) -> bool {
        matches!(held(hold), Some(Held::GaveUp(_)))
    }

    #[tokio::test]
    async fn one_cycle_removes_the_mirror_itself_before_it_claims() {
        let docker = Arc::new(FakeVolumes::with(&[(
            "faber-mirror-auth",
            KIND_MIRROR_AUTH,
        )]));
        docker.mirrors.lock().unwrap().push("faber-mirror".into());
        let hold = Arc::new(Hold::default());
        prepare(docker.clone(), &hold, true).await;
        assert!(docker.mirrors.lock().unwrap().is_empty());
        assert!(docker.volumes.lock().unwrap().is_empty());
        assert_eq!(held(&hold), None, "settled before it returns");
    }

    #[tokio::test]
    async fn one_cycle_that_cannot_clear_the_token_turns_dind_away() {
        let docker = Arc::new(FakeVolumes::with(&[(
            "faber-mirror-auth",
            KIND_MIRROR_AUTH,
        )]));
        docker
            .in_use
            .lock()
            .unwrap()
            .push("faber-mirror-auth".into());
        *docker.no_empty.lock().unwrap() = true;
        let hold = Arc::new(Hold::default());
        prepare(docker.clone(), &hold, true).await;
        assert!(gave_up(&hold), "{:?}", held(&hold));
        assert!(held(&hold).unwrap().why().contains("faber-mirror-auth"));

        *docker.down.lock().unwrap() = true;
        let hold = Arc::new(Hold::default());
        prepare(docker, &hold, true).await;
        assert!(gave_up(&hold), "no answer is not \"none left\"");
    }

    #[tokio::test(start_paused = true)]
    async fn one_cycle_does_not_wait_for_a_docker_that_hangs() {
        let docker = Arc::new(FakeVolumes::default());
        *docker.hangs.lock().unwrap() = true;
        let hold = Arc::new(Hold::default());
        tokio::time::timeout(ONCE_LIMIT * 2, prepare(docker, &hold, true))
            .await
            .expect("bounded");
        assert!(gave_up(&hold));
    }

    #[tokio::test(start_paused = true)]
    async fn the_daemon_holds_at_once_and_cleans_behind_it() {
        let docker = Arc::new(FakeVolumes::default());
        *docker.down.lock().unwrap() = true;
        let hold = Arc::new(Hold::default());
        prepare(docker.clone(), &hold, false).await;
        assert_eq!(held(&hold), Some(Held::Unchecked), "closed, not given up");
        *docker.down.lock().unwrap() = false;
        let mut watch = hold.watch();
        tokio::time::timeout(HELD_RETRY * 2, watch.wait_for(Option::is_none))
            .await
            .expect("opened by itself")
            .unwrap();
    }

    #[test]
    fn a_hold_nobody_armed_is_open() {
        let hold = Hold::default();
        assert_eq!(held(&hold), None);
        hold.settle(left(&["faber-mirror"]));
        assert_eq!(held(&hold), None);
    }

    #[test]
    fn the_listings_read_labels_and_never_a_name() {
        for kind in [KIND_GIT_AUTH, KIND_MIRROR_AUTH, KIND_GIT_MIRROR] {
            let args = ls_args(kind);
            assert!(args.contains(&format!("label={LABEL_OWNED}=true")));
            assert!(args.contains(&format!("label={LABEL_KIND}={kind}")));
            assert!(!args.iter().any(|a| a.starts_with("name=")), "{args:?}");
        }
        let args = holders_args("faber-mirror-auth");
        assert!(args.contains(&format!("label={LABEL_OWNED}=true")));
        assert!(args.contains(&"volume=faber-mirror-auth".to_string()));
        assert_eq!(
            args.last().unwrap(),
            r#"{{.Label "org.faber.kind"}} {{.Names}}"#
        );
    }

    #[test]
    fn only_fabers_own_credential_containers_are_removed() {
        assert_eq!(
            holder("git-mirror-work faber-gitwork-refresh-1-0"),
            Some("faber-gitwork-refresh-1-0")
        );
        assert_eq!(holder("mirror-auth fill"), Some("fill"));
        assert_eq!(holder("git-auth fill"), Some("fill"));
        // The mirror itself, a job's container, one with no kind, a bad name.
        assert_eq!(holder("mirror faber-mirror"), None);
        assert_eq!(holder("runner faber-1-2"), None);
        assert_eq!(holder("faber-1-2"), None);
        assert_eq!(holder("git-auth a;b"), None);
    }

    #[test]
    fn the_file_that_is_emptied_is_the_one_the_token_is_in() {
        assert_eq!(
            credential_file_name(KIND_GIT_AUTH),
            crate::git_mirror::CREDENTIAL_FILE
        );
        assert_eq!(
            credential_file_name(KIND_MIRROR_AUTH),
            faber_mirror::CREDENTIAL_FILE
        );
    }
}
