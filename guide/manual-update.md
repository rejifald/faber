---
title: Updating a host by hand, from source
type: runbook
date: 2026-10-11
---

# Updating a host by hand, from source

A host that follows releases updates itself from the release channel
(ADR-0006, ADR-0031). Use this runbook to put a build of `main` on a host
between releases, for example to validate it before it ships. Such a build must
carry the last release's version stamp (step 2), or the host's own updater
undoes it. The dashboard's update button only installs from the release channel.

This covers one macOS host, in either layout:
- per-user, with faber running as a LaunchAgent;
- set up, with faber running as `_faber` with its VMs after `sudo faber setup`.

Step 5 has a part for each. It takes about 10 minutes, plus however long the
running jobs need. On a set-up host, [one script](#a-set-up-host-in-one-run)
does it all.

The `curl` commands below speak to a pre-cut daemon, whose API is plain TCP on
`127.0.0.1:8787`. From v0.4.0 that port answers only a dashboard session
([ADR-0028](../docs/adrs/0028-the-control-api-knows-its-caller.md)): send the same
requests to the control socket instead, as the operator or with `sudo`, for
example `curl -s --unix-socket "/Library/Application Support/faber/control.sock"
http://faber/api/state`. `faber drain` and `faber status` pick the right one
themselves.

## A set-up host in one run

On a host that has been through `sudo faber setup`, run
`deploy/update-from-source.sh` from Terminal.app, as yourself, from any
checkout of this repository. It does steps 2 to 6 in one run and waits out the
drain, so you can start it and walk away:

```sh
deploy/update-from-source.sh               # build origin/main, check, drain, install, verify
deploy/update-from-source.sh --restart-vm  # the same, and restart the Linux VM
deploy/update-from-source.sh --check       # build and check only: stops before sudo
```

It asks for your sudo password once, after every check that needs none has
passed, and for nothing else. In order, it:

1. builds `origin/main` in a fresh worktree of its own, stamped with the last
   published release's version (step 2), into one directory, and stops if
   faber, the launcher, the agent and the app's `FaberBuild` disagree;
2. runs the new binary's `check-config` and `setup --dry-run`, prints the
   plan's "At a glance", and stops on a refused item, on a build setup would
   not install over the running daemon (an unstamped one), and on any change
   to accounts or directories (step 5's "the host drifted"). It stops as well
   when setup would set a password, which setup shows once and the script's log
   would keep. Once it has sudo, it copies the build into a directory only root
   can write, checks that nothing changed since step 1, and checks the plan again
   as root from there, since some probes need root;
3. drains (step 4), then waits until GitHub shows none of this host's runners
   busy, since a runner can run a different job from the one it was claimed
   for;
4. with `--restart-vm`, stops the daemon and then the Linux VM;
5. runs `sudo <root's copy>/faber setup --yes`, and restarts a daemon setup left in
   place, since only a restart ends a drain;
6. checks step 6 through `/api/state`, and re-runs setup once if the wall or
   the macOS session is not up. It also checks that the Linux VM runs at the
   configured size.

Pass `--restart-vm` when `[linux_vm] memory_mib` or `cpus` changed. A daemon
restart adopts the running VM at the size it booted with, and `/api/state`
reports the configured size either way. So the script reads the size the VM
actually runs at from its launcher's arguments (`--cpus`, `--memory-mib` in
`ps`), and stops before sudo when that differs from the configured size and
`--restart-vm` was not given.

If it fails, or you stop it, once the drain has begun, it leaves a daemon
claiming jobs on the build it had: it restarts a drained one and starts a
stopped one. A run that finds the daemon already stopped, by an earlier run,
goes on without a drain; one that finds it loaded but not answering stops
before sudo. After a failure or `--check`, the build stays in
`~/Library/Caches/faber-update/`, and `--from <dir>` installs it without
building again. Everything it prints also goes to
`~/Library/Logs/faber-update-<date>-<time>.log`.

When it stops, it says why. Fix that and run it again, or carry on by hand
from the step it stopped at. The steps below are that fallback, and the only
path for a host on the per-user layout, which the script refuses.

## 1. Pick a quiet window

Drain when few jobs are running: a drain lets admitted jobs finish but claims
nothing new, so queued jobs wait for the whole drain.

```sh
curl -s http://127.0.0.1:8787/api/state | jq '[.inflight[] | select(.admitted)] | length'
```

## 2. Build `main` in a worktree of its own

Never build from a checkout another session is working in, and never from the
primary checkout while CI runs out of it.

```sh
git -C <repo> fetch origin --tags
git -C <repo> worktree add /tmp/faber-build origin/main
cd /tmp/faber-build
```

### Stamp the version before you build

A local build reports the version committed in `Cargo.toml`, which releases no
longer bump, so it is older than the release the host already runs. Installed
as it is, one of two things goes wrong:

- **Setup keeps the old daemon.** Setup never replaces a daemon whose version
  marker says it is newer than the binary it runs from. The plan then changes
  little more than the CLI copy (and the Linux VM image, if its guest files
  changed), and the daemon, launcher, agent and app stay as they were. `--replace-daemon` forces the swap, but leads to the
  next problem.
- **The host downgrades itself.** A host with `[update] enabled = true` follows
  releases. A daemon that reports an older version than the last published
  release installs that release once it has matured, which throws away every
  change built since.

So stamp the worktree with **the last published release's version**, the way
`release.yml`'s "Stamp the version" step does for a release. Never stamp the
*next* version: a host reporting it already would not install that release
when it is published. The stamp edits five tracked files in this throwaway
worktree only, and never gets committed.

```sh
VERSION="$(git describe --tags --abbrev=0 --match 'v[0-9]*' HEAD | sed 's/^v//')"
export VERSION && echo "stamping $VERSION"   # e.g. 0.4.0
perl -0pi -e 's/^version = "[^"]*"/version = "$ENV{VERSION}"/m' Cargo.toml desktop/src-tauri/Cargo.toml
perl -0pi -e 's/(\nname = "faber"\nversion = ")[^"]*"/$1$ENV{VERSION}"/' Cargo.lock
perl -0pi -e 's/(\nname = "faber-menubar"\nversion = ")[^"]*"/$1$ENV{VERSION}"/' desktop/src-tauri/Cargo.lock
perl -0pi -e 's/^(  "version": ")[^"]*"/$1$ENV{VERSION}"/m' desktop/src-tauri/tauri.conf.json
git diff --stat   # five files, one line each
```

Then build:

```sh
( cd ui && npm ci && npm run build )   # the web UI the daemon embeds
FABER_REQUIRE_UI=1 cargo build --release --locked
./target/release/faber --version      # faber <the stamped version>+g<sha of origin/main>
```

Every piece reports the stamp: the daemon, the launcher and the agent (which
`launcher/build.sh` derives from `Cargo.toml`), and the app's `FaberBuild`.

## 3. Check the new binary accepts this host's config

```sh
./target/release/faber check-config
```

Fix anything it reports before going on. A daemon that rejects its config at
boot is a dead daemon.

## 4. Drain

```sh
curl -s -X POST http://127.0.0.1:8787/api/drain    # "draining N"
```

Wait until no claim is admitted. Don't pause and wait for `inflight` to reach 0:
since ADR-0023 a paused host keeps its parked claims, so that never empties while
jobs are queued.

```sh
while :; do
  n=$(curl -sf --max-time 5 http://127.0.0.1:8787/api/state | jq '[.inflight[] | select(.admitted)] | length')
  [ -z "$n" ] && { echo "faber stopped answering: investigate before installing"; break; }
  [ "$n" = 0 ] && { echo "drained"; break; }
  sleep 30
done
```

Install only after it prints `drained`. If faber stops answering mid-drain,
read its log (below) first.

`faber drain` does the same from the CLI. It waits up to 3 h 10 min by default,
just above the 3 h runner lifetime cap, and it treats a daemon that stops
answering as drained, so check the daemon is still up before you install.

## 5. Install

**Do not run `deploy/install.sh` on a host that has not been through the cut.**
Since ADR-0025 (#79) it hands off to `sudo faber setup`, which moves faber onto
its hidden accounts. That is the cut's step: under `_faber`, faber cannot use
Docker Desktop, and until ADR-0026's VMs exist the host would run no jobs.
Since #223, `deploy/install.sh` and `sudo faber setup` refuse on macOS unless
the binary leaves a runnable VM runtime (the launcher, and the Linux VM's image
it can build), and `install.sh` then prints the recipe below instead.
`faber setup --check-vm-runtime` (no sudo) asks the same question.

A host still on the per-user layout, with no `/etc/faber/setup.json`, swaps the
binary in place and restarts its LaunchAgent:

```sh
D="$HOME/Library/Application Support/faber"
cp -p "$D/bin/faber" "$D/bin/faber.bak-$(date +%Y%m%d)"
install -m 0755 ./target/release/faber "$D/bin/faber.new"
mv -f "$D/bin/faber.new" "$D/bin/faber"
launchctl kickstart -k "gui/$(id -u)/io.github.rejifald.faber"
```

A host that has been through `sudo faber setup` (it has `/etc/faber/setup.json`
and runs as `_faber` with its VMs) is updated by running setup again from the
new build. [`deploy/update-from-source.sh`](#a-set-up-host-in-one-run) does
this part with steps 2 to 4 and 6; what follows is what it runs. Never copy
binaries into `/Library/Application Support/faber/bin` or `/var/db/faber/bin`
by hand. Setup owns their ownership, modes and the order of
the swap. A re-run plans only what changed. If the daemon binary or the service
definition changes, setup drains the running daemon itself, swaps it, starts the
new one, and waits for its API. A failure, or Ctrl-C, puts the previous daemon
binary, service definition and setup record back, so step 4's drain is optional
here. Two things are not rolled back. The launcher and the agent are installed
after the daemon swap, just before the new daemon starts, and stay at the new
version if that start fails. Setup also refreshes the CLI copy at `/usr/local/bin/faber`, and that has
no rollback either. After a failed run, re-run setup from the build you meant
to install, or from the previous one.

Setup takes the launcher and the guest agent from beside the binary it runs
from, so build all three into one directory the operator owns, in the worktree
you stamped in step 2:

```sh
OUT="$HOME/faber-update" && rm -rf "$OUT" && mkdir -m 700 "$OUT"
( cd ui && npm ci && npm run build )
touch build.rs && FABER_REQUIRE_UI=1 cargo build --release --locked
FABER_VM_OUT="$OUT" launcher/build.sh && FABER_VM_OUT="$OUT" launcher/build.sh --agent
install -m 0755 ./target/release/faber "$OUT/faber"
( cd desktop && npm ci && npm run tauri -- build -- --locked )   # the menu-bar app
tar -czf "$OUT/faber-app-aarch64-apple-darwin.tar.gz" \
  -C desktop/src-tauri/target/release/bundle/macos faber.app
"$OUT/faber" --version && "$OUT/faber-vm" --version && "$OUT/faber-agent" --version
plutil -extract FaberBuild raw desktop/src-tauri/target/release/bundle/macos/faber.app/Contents/Info.plist
```

The three versions and the app's `FaberBuild` stamp must match (`<version>+g<sha>`):
setup refuses an agent, a launcher or an app that disagrees with the binary.
Setup also refuses to keep an installed launcher or agent it was not given
when it is about to install a daemon other than the one in place: it never runs
the installed copy to ask its version, and a kept one from an older release
leaves a host that runs no jobs. Build all three here, or pass
`--launcher PATH` with `faber-agent` beside it. A kept launcher and agent stay
only beside a daemon setup leaves in place: this build's, or a newer copy it
keeps. The `ui/` build comes first because
`build.rs` embeds `ui/dist/dashboard`. Without it, `/settings` serves the
"dashboard was not built" page, and `FABER_REQUIRE_UI=1` makes that build fail
rather than install, as in `release.yml`. The `touch build.rs` is there because
`build.rs` re-derives faber's stamp only when `.git/HEAD` changes, so a new
commit on the same branch could otherwise leave `faber` with an old one. Then,
from your own admin terminal
(Terminal.app, never an agent; AGENTS.md):

```sh
sudo "$HOME/faber-update/faber" setup
```

Read the plan before you answer `y`. A normal update changes:
- the daemon binary;
- the service step ("the running daemon is drained … its binary swapped");
- the launcher, the agent and the CLI copy;
- the menu-bar app.

If the daemon binary shows as `kept: its version marker says <x>, newer than
this binary`, or setup prints `CLI <x> < daemon <y>` before the plan, the build
was not stamped. Answer `N`, stamp the worktree as in step 2 and build again.

It can also show **the Linux VM image** as out of date, and plan a rebuild that
takes up to 30 minutes. That happens when this build changed the image's guest
files or its Debian pin. It is expected, and needs no flag.

The first run of a build with the operator group (ADR-0027, amended
2026-11-01) also changes accounts and directories, on a host set up before it:
it creates group `_faber_operator`, adds you and `_faber` to it, takes you out
of group `_faber`, gives the state and log trees and the files you read the new
group, rewrites the record and restarts the daemon. Afterwards, log out of
every session, then replace the GitHub token (`faber auth link`, `sudo faber
auth set`) and revoke the old one: until now every process you ran could read
it.

Anything else means the host drifted: accounts, directories, the wall, the
golden images, the runner-image tarball. Stop and find out why first. Setup
re-imports a golden image or a tarball only when you pass `--golden-image` or
`--runner-image-tar` again. Delete `$OUT` afterwards.

If a config change goes with the build, write it before the restart. Check it
first with the new binary: `./target/release/faber check-config --config <file>`.
On a set-up host the config is `_faber`'s: make the change with
`sudo faber config set|unset|apply` (ADR-0028, #78), not by editing the file.
The menu-bar app moves with the daemon (ADR-0034, amended 2026-10-31): setup
replaces `/Applications/faber.app` from the `faber-app-aarch64-apple-darwin.tar.gz`
in `$OUT` whenever the installed app's `FaberBuild` stamp is not this binary's
version. The plan shows it under "menu-bar app" as replaced, and the app quits and
reopens at the end of the run. If the plan warns there that it has no app to
install, the archive is missing from `$OUT`: build it as above and re-run, rather
than leave the menu bar on an older build.

The new process starts fresh: the drain does not carry over, so claiming resumes
on its own.

## 6. Verify

```sh
curl -s http://127.0.0.1:8787/api/state | jq '{healthy, paused, draining, version: .update.current}'
```

Expect `healthy: true`, `paused: false`, `draining: false`, and the version from
step 2. On a set-up host, `faber status` must also show `wall green`: a healthy
daemon still admits nothing while the wall's checker or the VM supervisor is
down. If either is stuck in `launchctl print` (`state = spawn scheduled`,
`last exit code = 78: EX_CONFIG`), re-run setup from the same build: it reloads
a job launchd cannot spawn (#479). Then watch that the host claims its next
job: a new `inflight` entry, or a runner of this host's in the watched repo's
job list.

## 7. Clean up

```sh
git -C <repo> worktree remove /tmp/faber-build
```

## If it goes wrong

- **The new daemon won't start:** read `~/Library/Logs/faber/stderr.log`. The
  usual cause is a config the new binary rejects, which step 3 should have caught.
- **Going back:** there is no automatic rollback for a hand install. Build the
  previous commit the same way and install it.
- **A forced install** (skipping the drain) kills running jobs. Don't, unless a
  wedged daemon leaves no other way.
