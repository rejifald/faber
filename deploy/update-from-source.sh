#!/usr/bin/env bash
#
# Update a set-up macOS host to a build of origin/main in one run: build, check,
# drain, install with `faber setup`, verify.
#
# A set-up host ran `sudo faber setup` and runs faber as `_faber` with its VMs
# (ADR-0025, ADR-0026). This is guide/manual-update.md's procedure for such a
# host, end to end. The runbook stays the fallback, and says why each step is
# there.
#
# Run it from Terminal.app as the operator: never as root, and never from an
# agent (AGENTS.md: agents do not run sudo steps). It asks for your sudo
# password once, after every check that needs none has passed, and for nothing
# else. Then leave the window open and walk away. Everything it prints also
# goes to ~/Library/Logs/faber-update-<date>-<time>.log.
#
#   deploy/update-from-source.sh               build origin/main, install it, verify
#   deploy/update-from-source.sh --restart-vm  the same, and restart the Linux VM, which a
#                                              change to [linux_vm] memory_mib or cpus needs:
#                                              a daemon restart adopts the running VM
#   deploy/update-from-source.sh --check       build and preflight only; stop before sudo
#   deploy/update-from-source.sh --from DIR    install DIR's build (one --check left)
#
# In order:
#   1. Build origin/main in a fresh detached worktree, stamped with the last
#      published release's version, never the next (the runbook's "Stamp the
#      version before you build"), into one directory: faber, faber-vm,
#      faber-agent and the menu-bar app's archive. All four must report the
#      same version.
#   2. Preflight, changing nothing: the new binary's `check-config` and its
#      setup plan (`setup --dry-run`). Stop on a refused item, on a build setup
#      would not install over the running daemon, and on any planned change to
#      accounts or directories (the host drifted from its setup). Stop on a new
#      password too: setup shows it once, and here it would stay in the log. Stop when
#      the Linux VM runs at another size than [linux_vm] asks for and
#      --restart-vm was not given.
#   3. sudo, once, kept alive for the rest of the run. The build is copied into a
#      directory only root can write, and has to match what step 1 checked; every
#      later `sudo faber` runs that copy. The plan is checked again as root.
#   4. Drain with `faber drain`. Then confirm through the control socket that no
#      claim is admitted, and through GitHub that none of this host's runners is
#      busy: a runner is not pinned to the job it was claimed for.
#   5. --restart-vm only: stop the daemon, then the Linux VM.
#   6. `sudo faber setup --yes` from the new build. It swaps what changed and
#      starts the daemon. A faber drain ends only with the process, so a daemon
#      setup left in place is restarted.
#   7. Verify through /api/state: the new version answers, the wall is open and
#      the macOS session up (setup runs once more if not), the Linux VM is in
#      service at the configured size (read from its launcher's arguments), and
#      the daemon is healthy and not draining or paused.
#
# If the run fails or is stopped once the drain has begun, it leaves a daemon
# claiming jobs on the way out: a drained one is restarted (only a restart ends
# a drain), and a stopped one is started again. A daemon that was already
# stopped when the run began (an earlier run stopped it) is taken as drained:
# the run goes on from there, and starts it either way.
#
# Environment: FABER_RELEASE_REPO is the repository whose published releases set
# the version stamp (default: rejifald/faber).
set -Eeuo pipefail

# Bash reads a script while it runs it, and a run takes hours. It reads all of a group
# before it runs any of it, so a change to this file cannot reach a run under way. The
# group ends on the last line, with an exit of its own.
# shellcheck disable=SC2329  # on_exit is the EXIT trap, and calls the others
{

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

RELEASE_REPO="${FABER_RELEASE_REPO:-rejifald/faber}"
SOCK="/Library/Application Support/faber/control.sock"
CONFIG="/Library/Application Support/faber/config.toml"
CLI=/usr/local/bin/faber
SERVICE=system/io.github.rejifald.faber
PLIST=/Library/LaunchDaemons/io.github.rejifald.faber.plist
APP_TGZ=faber-app-aarch64-apple-darwin.tar.gz
# faber drain's own default: above faber's 3 h runner lifetime cap.
GITHUB_WAIT_SECS=11400

if [[ -t 1 ]]; then
  BOLD=$'\033[1m' YELLOW=$'\033[33m' RED=$'\033[31m' RESET=$'\033[0m'
else
  BOLD="" YELLOW="" RED="" RESET=""
fi
say()  { printf '\n%s==> %s%s  (%s)\n' "$BOLD" "$*" "$RESET" "$(date '+%H:%M:%S')"; }
info() { printf '    %s\n' "$*"; }
warn() { printf '%s!!  %s%s\n' "$YELLOW" "$*" "$RESET"; }
die()  { printf '\n%sxx  STOPPED: %s%s\n' "$RED" "$*" "$RESET"; exit 1; }

usage() {
  cat <<'EOF'
deploy/update-from-source.sh: update this set-up Mac to a build of origin/main.

  deploy/update-from-source.sh               build, check, drain, install, verify
  deploy/update-from-source.sh --restart-vm  also restart the Linux VM (a changed
                                             [linux_vm] memory_mib or cpus needs it)
  deploy/update-from-source.sh --check       build and preflight only; stop before sudo
  deploy/update-from-source.sh --from DIR    install DIR's build instead of building

Run it from Terminal.app as yourself. It asks for sudo once and nothing else.
Log: ~/Library/Logs/faber-update-<date>-<time>.log. See guide/manual-update.md.
EOF
}

RESTART_VM=0
CHECK_ONLY=0
FROM=""
while (( $# )); do
  case "$1" in
    --restart-vm) RESTART_VM=1 ;;
    --check)      CHECK_ONLY=1 ;;
    --from)       [[ $# -ge 2 ]] || die "--from needs a directory"; FROM="$2"; shift ;;
    --from=*)     FROM="${1#--from=}" ;;
    -h|--help)    usage; exit 0 ;;
    *)            die "unknown argument: $1 (try --help)" ;;
  esac
  shift
done

# --- what this script will not run on ---------------------------------------------------
[[ "$(uname -s)" == Darwin ]] || die "macOS only: on Linux, follow guide/manual-update.md"
[[ "$(uname -m)" == arm64 ]] || die "Apple silicon only: the launcher and the app are built for arm64"
[[ "$EUID" != 0 ]] || die "run this as yourself, not as root: it asks for sudo itself"
[[ -f /etc/faber/setup.json ]] \
  || die "this Mac has not been through 'sudo faber setup': see guide/manual-update.md for the per-user layout"
[[ -x "$CLI" ]] || die "no faber CLI copy at $CLI: this host's setup is incomplete"
need="git jq gh curl plutil tar perl"
[[ -n "$FROM" ]] || need="$need cargo npm swiftc"
for tool in $need; do
  command -v "$tool" >/dev/null || die "$tool is not on PATH"
done
export GH_PROMPT_DISABLED=1

LOG="$HOME/Library/Logs/faber-update-$(date +%Y%m%d-%H%M%S).log"
mkdir -p "$(dirname "$LOG")"
exec > >(tee -a "$LOG") 2>&1

# --- leaving: leave a daemon claiming jobs, and tidy up ----------------------------------
TOUCHED=0         # 1 once the drain has begun: a failure from then on recovers the daemon
DONE=0
WT_BASE=""        # the build worktree's parent, while it exists
OUT=""            # the build: faber, faber-vm, faber-agent, the app archive
MADE_OUT=0
KEEPALIVE=""
SUMS=""           # the checked build's SHA-256 sums
ROOT_BASE=/private/var/db/faber-update
ROOT_OUT=""       # root's own copy of the build, while it exists
CAFFEINATE=""

# launchctl print needs no sudo: 0 while the service is loaded, 113 ("Could not find
# service") once launchd has let it go.
loaded() { launchctl print "$SERVICE" >/dev/null 2>&1; }

# The running Linux VM's size, "<cpus> <MiB>", from its launcher's arguments, or
# nothing. /api/state reports the configured size instead, whatever the VM booted at.
vm_size() {
  local pid args cpus mib
  pid="$(pgrep -f 'faber-vm run .*--claim linux-engine' | head -n1)" || return 0
  [[ -n "$pid" ]] || return 0
  args="$(ps -o args= -p "$pid")" || return 0
  cpus="$(sed -n 's/.* --cpus \([0-9][0-9]*\).*/\1/p' <<<"$args")"
  mib="$(sed -n 's/.* --memory-mib \([0-9][0-9]*\).*/\1/p' <<<"$args")"
  if [[ -n "$cpus" && -n "$mib" ]]; then printf '%s %s\n' "$cpus" "$mib"; fi
}
# size "<cpus> <MiB>" -> "<cpus> CPUs, <MiB> MiB"
size() { printf '%s CPUs, %s MiB' "${1% *}" "${1#* }"; }
state()  { curl -sf --max-time 10 --unix-socket "$SOCK" http://faber/api/state; }

drop_worktree() {
  [[ -n "$WT_BASE" ]] || return 0
  git -C "$REPO_DIR" worktree remove --force "$WT_BASE/src" >/dev/null 2>&1 || true
  rm -rf "$WT_BASE"
  git -C "$REPO_DIR" worktree prune >/dev/null 2>&1 || true
  WT_BASE=""
}

# The host's uptime in whole seconds, or a failure. Deadlines do not use `date` or bash's
# SECONDS: both follow the wall clock, which can step. CLOCK_UPTIME_RAW is the launcher's
# clock too (launcher/Shared/MonotonicTime.swift).
uptime_seconds() {
  local up
  up=$(/usr/bin/perl -MTime::HiRes=clock_gettime,CLOCK_UPTIME_RAW -e '
    my $t = clock_gettime(CLOCK_UPTIME_RAW);
    exit 1 if $t <= 0;
    printf "%d", $t;') || return 1
  case "$up" in ""|*[!0-9]*) return 1 ;; esac
  printf '%s\n' "$up"
}

# wait_unloaded SECONDS: launchctl bootout can return before launchd lets the job go.
wait_unloaded() {
  local until now
  now="$(uptime_seconds)" || return 1
  until=$(( now + $1 ))
  while loaded; do
    now="$(uptime_seconds)" || return 1
    (( now < until )) || return 1
    sleep 3
  done
}

# A failure after the drain began: leave a daemon that claims jobs, whichever build
# it is. Never kills a job: a restart adopts the containers still running (ADR-0011).
recover() {
  local s
  if s="$(state)"; then
    [[ "$(jq -r '.draining' <<<"$s")" == true ]] || return 0
    say "the run stopped after the drain: restarting the daemon, which ends the drain"
    if sudo -n /bin/launchctl kickstart -k "$SERVICE"; then
      info "restarted: it claims jobs again, on the build it runs"
    else
      warn "could not restart it. Run: sudo launchctl kickstart -k $SERVICE"
    fi
    return 0
  fi
  if ! wait_unloaded 120; then
    say "the daemon is loaded but does not answer: asking launchd to start it"
    sudo -n /bin/launchctl kickstart "$SERVICE" \
      || warn "could not. Read /Library/Logs/faber/stderr.log, then: sudo launchctl kickstart -k $SERVICE"
    return 0
  fi
  say "the run stopped with the daemon stopped: starting it again"
  if sudo -n /bin/launchctl bootstrap system "$PLIST"; then
    info "started, on the build it had (and the Linux VM at its configured size, if it was stopped)"
  else
    warn "could not start it. Run: sudo launchctl bootstrap system $PLIST"
  fi
}

# The copy of the build that root runs from (step 3).
drop_root_copy() {
  [[ "$ROOT_OUT" == "$ROOT_BASE".* ]] || return 0
  sudo -n /bin/rm -rf "$ROOT_OUT" 2>/dev/null \
    || warn "could not remove the build's copy. Run: sudo rm -rf $ROOT_OUT"
  ROOT_OUT=""
}

on_exit() {
  local rc=$?
  set +e
  trap - ERR
  [[ "$rc" != 0 && "$TOUCHED" == 1 ]] && recover
  drop_root_copy
  [[ -n "$KEEPALIVE" ]] && kill "$KEEPALIVE" 2>/dev/null
  [[ -n "$CAFFEINATE" ]] && kill "$CAFFEINATE" 2>/dev/null
  drop_worktree
  if [[ "$DONE" == 1 && "$MADE_OUT" == 1 ]]; then
    rm -rf "$OUT"
  elif [[ "$MADE_OUT" == 1 && -d "$OUT" ]]; then
    local again="$0 --from \"$OUT\""
    [[ "$RESTART_VM" == 1 ]] && again="$again --restart-vm"
    info "the build stays in $OUT. To install it without building again:"
    info "  $again"
  fi
  printf '\nlog: %s\n' "$LOG"
}
trap on_exit EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
trap 'printf "%sxx  failed (exit %s) at line %s: %s%s\n" "$RED" "$?" "$LINENO" "$BASH_COMMAND" "$RESET"' ERR

# --- versions ------------------------------------------------------------------------------
core() { printf '%s\n' "${1%%+*}"; }
# newer A B: A's x.y.z is above B's.
newer() {
  local a b
  a="$(core "$1")" b="$(core "$2")"
  [[ "$a" != "$b" && "$(printf '%s\n%s\n' "$a" "$b" | sort -V | tail -n1)" == "$a" ]]
}

# The highest published, non-pre-release version, the way release.yml finds it:
# a draft is not something any host has seen, and GitHub's "latest" flag can be
# moved by a token.
last_release() {
  gh api "repos/$RELEASE_REPO/releases" --paginate \
    --jq '.[] | select(.draft == false and .prerelease == false) | .tag_name' \
    | sed -n 's/^v\([0-9]*\.[0-9]*\.[0-9]*\)$/\1/p' | sort -V | tail -n1
}

say "faber update from source"
info "log: $LOG"
VERSION="$(last_release)" || die "could not list $RELEASE_REPO's releases (is gh signed in?)"
[[ -n "$VERSION" ]] || die "$RELEASE_REPO has no published release to stamp a build with"
info "last published release: $VERSION. The build carries it, so this host's updater keeps the build"
export VERSION

# --- 1. build --------------------------------------------------------------------------------
# release.yml's "Stamp the version": one line in each file, never committed. A file
# that already says $VERSION changes nothing.
stamp() { # file, perl substitution
  local changed
  ( cd "$WT" && perl -0pi -e "$2" "$1" ) || die "could not stamp $1"
  changed="$(git -C "$WT" diff --numstat -- "$1" | cut -f1,2)"
  [[ -z "$changed" || "$changed" == $'1\t1' ]] \
    || die "stamping $1 changed '$changed' lines (+/-), expected one"
}

build() {
  local sha bundle
  say "build origin/main, stamped $VERSION"
  git -C "$REPO_DIR" fetch --quiet origin main || die "git fetch origin main failed"
  sha="$(git -C "$REPO_DIR" rev-parse --verify 'origin/main^{commit}')"
  WT_BASE="$(mktemp -d "${TMPDIR:-/tmp}/faber-update-src.XXXXXX")"
  WT="$WT_BASE/src"
  git -C "$REPO_DIR" worktree add --quiet --detach "$WT" "$sha" || die "could not add a worktree at $sha"
  info "origin/main: $(git -C "$WT" log -1 --format='%h %s')"
  BUILT_SHA="$sha"

  # shellcheck disable=SC2016  # $ENV{VERSION} is perl's, not the shell's
  {
    stamp Cargo.toml                        's/^version = "[^"]*"/version = "$ENV{VERSION}"/m'
    stamp Cargo.lock                        's/(\nname = "faber"\nversion = ")[^"]*"/$1$ENV{VERSION}"/'
    stamp desktop/src-tauri/Cargo.toml      's/^version = "[^"]*"/version = "$ENV{VERSION}"/m'
    stamp desktop/src-tauri/Cargo.lock      's/(\nname = "faber-menubar"\nversion = ")[^"]*"/$1$ENV{VERSION}"/'
    stamp desktop/src-tauri/tauri.conf.json 's/^(  "version": ")[^"]*"/$1$ENV{VERSION}"/m'
  }
  git -C "$WT" diff --stat | sed 's/^/    /'

  # Every piece derives its version from the stamped files, nothing from this shell.
  unset CARGO_TARGET_DIR FABER_VERSION

  say "build: the web UI the daemon embeds"
  ( cd "$WT/ui" && npm ci --no-audit --no-fund && npm run build ) || die "the web UI did not build"
  say "build: faber"
  ( cd "$WT" && FABER_REQUIRE_UI=1 cargo build --release --locked ) || die "faber did not build"

  mkdir -p "$HOME/Library/Caches/faber-update"
  OUT="$(mktemp -d "$HOME/Library/Caches/faber-update/build-$(date +%Y%m%d-%H%M%S).XXXXXX")"
  MADE_OUT=1
  install -m 0755 "$WT/target/release/faber" "$OUT/faber"

  say "build: the VM launcher and the guest agent"
  FABER_VM_OUT="$OUT" "$WT/launcher/build.sh" || die "the launcher did not build"
  FABER_VM_OUT="$OUT" "$WT/launcher/build.sh" --agent || die "the guest agent did not build"
  rm -rf "$OUT/gen"

  say "build: the menu-bar app"
  ( cd "$WT/desktop" && npm ci --no-audit --no-fund && npm run tauri -- build -- --locked ) \
    || die "the menu-bar app did not build"
  bundle="$WT/desktop/src-tauri/target/release/bundle/macos"
  [[ -d "$bundle/faber.app" ]] || die "no app bundle at $bundle/faber.app"
  # From the bundle's parent, so the archive holds faber.app/..., as a release's does.
  tar -czf "$OUT/$APP_TGZ" -C "$bundle" faber.app

  drop_worktree
  info "built into $OUT"
}

# All four pieces must say the same <version>+g<sha>: setup refuses a launcher, an
# agent or an app that disagrees with the binary it runs from.
check_versions() {
  local f vm agent app tmp re='^[0-9]+\.[0-9]+\.[0-9]+\+g[0-9a-f]{7,40}$'
  f="$("$OUT/faber" --version | awk '{print $2}')"
  vm="$("$OUT/faber-vm" --version | awk '{print $2}')"
  agent="$("$OUT/faber-agent" --version | awk '{print $2}')"
  tmp="$(mktemp -d)"
  tar -xzf "$OUT/$APP_TGZ" -C "$tmp" faber.app/Contents/Info.plist || die "$OUT/$APP_TGZ holds no faber.app"
  app="$(plutil -extract FaberBuild raw "$tmp/faber.app/Contents/Info.plist")" || app="(none)"
  rm -rf "$tmp"
  info "faber $f · faber-vm $vm · faber-agent $agent · app FaberBuild $app"
  [[ "$f" =~ $re ]] || die "faber reports '$f', not <x.y.z>+g<sha>"
  [[ "$vm" == "$f" && "$agent" == "$f" && "$app" == "$f" ]] \
    || die "the four versions disagree: build them together, from one stamped worktree"
  [[ "$(core "$f")" == "$VERSION" ]] \
    || die "the build is stamped $(core "$f"), not $VERSION, the last published release (guide/manual-update.md, \"Stamp the version before you build\")"
  if [[ -n "${BUILT_SHA:-}" && "$BUILT_SHA" != "${f##*+g}"* ]]; then
    die "faber reports commit ${f##*+g}, but the worktree is at $BUILT_SHA"
  fi
  NEW="$f"
  # What was checked is what root runs later (copy_for_root).
  SUMS="$(cd "$OUT" && /usr/bin/shasum -a 256 faber faber-vm faber-agent "$APP_TGZ")"
}

# The drain can take hours, and until it ends the build sits in a directory of
# yours. So root gets its own copy now, in a directory only root can write. Setup
# takes the other three from beside faber, so all four move together. The copy is
# compared before anyone else can enter the directory: what root just read is not
# known to be the build until then. Whatever sudo runs is named in full, here and
# below, since sudo may keep your PATH.
copy_for_root() {
  ROOT_OUT="$(sudo /usr/bin/mktemp -d "$ROOT_BASE.XXXXXX")" || die "could not make a directory for root's copy"
  sudo /usr/bin/install -o root -g wheel -m 755 "$OUT/faber" "$OUT/faber-vm" "$OUT/faber-agent" "$ROOT_OUT/"
  sudo /usr/bin/install -o root -g wheel -m 644 "$OUT/$APP_TGZ" "$ROOT_OUT/"
  # `install` brings a file's access list along, and one that lets you write would
  # outlive the check below.
  sudo /bin/chmod -R -N "$ROOT_OUT"
  # shellcheck disable=SC2016  # $1 is the inner shell's
  sudo /bin/bash -c 'cd "$1" && /usr/bin/shasum -a 256 -c - >/dev/null' faber-update "$ROOT_OUT" \
    <<<"$SUMS" || die "the build in $OUT changed after it was checked: build again"
  # Setup runs probes as _faber, which has to be able to enter it.
  sudo /bin/chmod 755 "$ROOT_OUT"
}

if [[ -n "$FROM" ]]; then
  OUT="$(cd "$FROM" && pwd)" || die "no directory $FROM"
  for f in faber faber-vm faber-agent "$APP_TGZ"; do
    [[ -e "$OUT/$f" ]] || die "$OUT has no $f: --from needs a whole build"
  done
  say "using the build in $OUT"
else
  build
fi
check_versions

# --- 2. preflight: nothing changes here ----------------------------------------------------
say "preflight: nothing changes here"
CUR="" INSTANCE="" WAS_PAUSED=false REPOS="" LINUX=""
if S="$(state)"; then
  UP=1
  CUR="$(jq -r '.update.current // empty' <<<"$S")"
  INSTANCE="$(jq -r '.instance // empty' <<<"$S")"
  WAS_PAUSED="$(jq -r '.paused' <<<"$S")"
  REPOS="$(jq -r '[(.outcomes // [])[].repo, (.inflight // [])[].repo] | unique | .[]' <<<"$S")"
  LINUX="$(jq -c '[(.budget.vm.vms // [])[] | select(.kind == "linux")] | first // empty' <<<"$S")"
  info "running $CUR, installing $NEW"
  if newer "$CUR" "$NEW"; then
    die "the daemon runs $CUR, newer than this build: setup would keep it. Stamp the build with the release the host runs"
  fi
elif loaded; then
  die "the daemon is loaded but does not answer on its control socket: read /Library/Logs/faber/stderr.log"
else
  # Stopped, by an earlier run that failed after it stopped the daemon: go on from there.
  UP=0
  warn "the daemon is stopped (an earlier run stopped it?): this run goes on without a drain,"
  warn "and cannot see whether a job still runs in the Linux VM"
  info "installing $NEW"
fi

info "check-config, with the new binary:"
"$OUT/faber" check-config 2>&1 | sed 's/^/    /' \
  || die "the new build rejects this host's config: fix it first (sudo faber config set|unset|apply)"

# check_plan TEXT: stop on what setup's plan says it should not do here.
check_plan() {
  local plan="$1" glance section line
  glance="$(awk '/^  At a glance$/ { f = 1 } f && /^$/ { exit } f' <<<"$plan")"
  if [[ -n "$glance" ]]; then
    printf '%s\n' "$glance"
  else
    grep -m1 -E 'nothing to change|to create|to change' <<<"$plan" | sed 's/^ */    /' || true
  fi
  if grep -Eq 'x [1-9][0-9]* refused' <<<"$plan"; then
    awk '/^  Refused/ { f = 1 } f && /^$/ { exit } f' <<<"$plan"
    die "setup refuses part of its plan (above): fix that, then run again"
  fi
  # The running daemon's version marker says it is newer than this build, so setup
  # would keep it (the runbook's "Setup keeps the old daemon").
  if grep -Eq 'kept: its version marker|newer than this binary|CLI [^ ]+ < daemon' <<<"$plan"; then
    grep -E 'kept: its version marker|newer than this binary|CLI [^ ]+ < daemon' <<<"$plan" | sed 's/^ */    /'
    die "setup would keep the running daemon: this build is not stamped with the release the host runs"
  fi
  # setup shows a new password of the macOS session's account once, on its output,
  # and this script keeps that in a log. The plan may break the line.
  if tr -s '[:space:]' ' ' <<<"$plan" | grep -Eq 'and shown once|you type it into .dscl'; then
    die "setup would set a password, and shows a new one once: run setup by hand, where no log keeps it (guide/manual-update.md)"
  fi
  for section in accounts directories; do
    line="$(grep -m1 -E "^$section +" <<<"$plan" || true)"
    if ! [[ "$line" =~ ^$section\ +ok\ [0-9]+$ ]]; then
      printf '%s\n' "$plan"
      die "setup would change $section (${line:-no such section}): the host drifted from its setup, or this build changes it. Read the plan above, and update by hand (guide/manual-update.md)"
    fi
  done
}

info "setup's plan, as you (some probes need root: the plan is checked again once sudo is granted):"
PLAN="$("$OUT/faber" setup --dry-run --verbose --color never 2>&1)" \
  || die "setup could not make a plan:"$'\n'"$PLAN"
check_plan "$PLAN"
if [[ "$CUR" == "$NEW" && "$RESTART_VM" == 0 ]] && grep -q 'nothing to change: this host is set up' <<<"$PLAN"; then
  DONE=1
  say "nothing to do: this host already runs $NEW, and setup has nothing to change"
  exit 0
fi

# The Linux VM is expected unless the config turns it off (ADR-0051). /api/state
# reports its size from the config, not from the VM.
if [[ "$UP" == 0 ]]; then
  if awk '/^\[linux_vm\][[:space:]]*$/ { f = 1; next } /^\[/ { f = 0 }
          f && /^[[:space:]]*enabled[[:space:]]*=[[:space:]]*false/ { off = 1 }
          END { exit !off }' "$CONFIG" 2>/dev/null; then
    info "[linux_vm] enabled = false: no Linux VM to restart or check"
    [[ "$RESTART_VM" == 0 ]] || die "--restart-vm, but [linux_vm] enabled = false"
  else
    LINUX='{"expected": true}'
    if [[ "$RESTART_VM" == 1 ]]; then
      info "--restart-vm: the Linux VM is stopped before setup, and the new daemon boots it at the configured size"
    else
      info "a Linux VM still running keeps running, at the size it booted with: pass --restart-vm"
      info "if [linux_vm] memory_mib or cpus changed since"
    fi
  fi
elif [[ -n "$LINUX" ]]; then
  since="$(jq -r '.started_unix // 0' <<<"$LINUX")"
  since="$(date -r "$since" '+%Y-%m-%d %H:%M' 2>/dev/null || echo "an unknown time")"
  want="$(jq -r '"\(.cpus) \(.memory_mib)"' <<<"$LINUX")"
  have="$(vm_size)"
  runs="a size its launcher does not show"
  [[ -z "$have" ]] || runs="$(size "$have")"
  info "Linux VM: $(jq -r '.state' <<<"$LINUX") since $since; runs at $runs, configured $(size "$want")"
  if [[ "$RESTART_VM" == 1 ]]; then
    info "--restart-vm: it is stopped after the drain, and the new daemon boots it at the configured size"
  elif [[ -n "$have" && "$have" != "$want" ]]; then
    die "the Linux VM runs at $(size "$have"), but [linux_vm] asks for $(size "$want"): an update alone keeps the running VM. Run again with --restart-vm"
  else
    info "it keeps running through the update, at the size it has"
  fi
else
  [[ "$RESTART_VM" == 0 ]] || die "--restart-vm, but the daemon reports no Linux VM"
  info "the daemon reports no Linux VM: none to restart or check"
fi
if [[ "$WAS_PAUSED" == true ]]; then
  warn "faber is paused: the check afterwards accepts it paused"
fi
[[ -z "$INSTANCE" ]] || info "this host's runners are named faber-<job>-<time>-$INSTANCE"

if [[ "$CHECK_ONLY" == 1 ]]; then
  say "stopping before sudo (--check): nothing has changed"
  exit 0
fi

# --- 3. sudo, once -------------------------------------------------------------------------
say "sudo: asked once, and kept alive for the rest of the run"
sudo -v || die "no sudo"
( while kill -0 "$$" 2>/dev/null; do sudo -n -v 2>/dev/null || true; sleep 50; done ) &
KEEPALIVE=$!
# A sleeping Mac suspends the run too. setup turns sleep off, unless it was told not to.
caffeinate -i -w "$$" &
CAFFEINATE=$!

copy_for_root

# The same plan as root: a dry run without sudo cannot read everything it checks.
say "setup's plan again, as root: still a dry run"
PLAN="$( cd / && sudo "$ROOT_OUT/faber" setup --dry-run --verbose --color never 2>&1 )" \
  || die "setup could not make a plan as root:"$'\n'"$PLAN"
check_plan "$PLAN"

# --- 4. drain ------------------------------------------------------------------------------
TOUCHED=1
if [[ "$UP" == 0 ]]; then
  if state >/dev/null; then
    die "the daemon answers now, but did not at preflight: run again"
  elif ! wait_unloaded 30; then
    die "the daemon is loaded but does not answer on its control socket: read /Library/Logs/faber/stderr.log"
  fi
  say "the daemon is stopped: nothing to drain"
else
  say "drain: claim nothing new, and let the admitted jobs finish (up to 3 h 10 min)"
  "$CLI" drain 2>&1 | uniq || die "faber drain failed"
  S="$(state)" || die "faber stopped answering during the drain: read /Library/Logs/faber/stderr.log before installing"
  [[ "$(jq -r '.draining' <<<"$S")" == true ]] || die "faber is not draining after faber drain"
  n="$(jq '[(.inflight // [])[] | select(.admitted)] | length' <<<"$S")"
  [[ "$n" == 0 ]] || die "$n claims are still admitted after the drain"
  info "no claim is admitted"
fi

# A JIT runner can run a different job from the one it was claimed for, so the
# daemon's claims are not the whole truth: ask GitHub whether any of this host's
# runners is still busy.
github_idle() {
  local deadline now skip=" " last="" busy repo names
  say "GitHub: wait until none of this host's runners is busy"
  if ! [[ "$INSTANCE" =~ ^[A-Za-z0-9._-]+$ ]]; then
    warn "the daemon reports no usable instance id ('$INSTANCE'): relying on the drain alone"
    return 0
  fi
  if [[ -z "$REPOS" ]]; then
    info "no repository in the daemon's recent outcomes: nothing to ask"
    return 0
  fi
  now="$(uptime_seconds)" || die "cannot read the uptime clock"
  deadline=$(( now + GITHUB_WAIT_SECS ))
  while :; do
    busy=""
    for repo in $REPOS; do
      case "$skip" in *" $repo "*) continue ;; esac
      if ! [[ "$repo" =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]]; then
        warn "skipping '$repo': not owner/name"
        skip="$skip$repo "
        continue
      fi
      if names="$(gh api "repos/$repo/actions/runners" --paginate \
          --jq ".runners[] | select(.busy and (.name | startswith(\"faber-\")) and (.name | endswith(\"-$INSTANCE\"))) | .name")"; then
        [[ -z "$names" ]] || busy="$busy $repo: $(tr '\n' ' ' <<<"$names")"
      else
        warn "could not list the runners of $repo: relying on the drain there"
        skip="$skip$repo "
      fi
    done
    if [[ -z "$busy" ]]; then
      info "none busy"
      return 0
    fi
    now="$(uptime_seconds)" || die "cannot read the uptime clock"
    (( now < deadline )) || die "still busy after $(( GITHUB_WAIT_SECS / 60 )) min:$busy"
    [[ "$busy" == "$last" ]] || info "busy:$busy"
    last="$busy"
    sleep 60
  done
}
[[ "$UP" == 0 ]] || github_idle

# --- 5. --restart-vm: stop the daemon, then the Linux VM ------------------------------------
T_STOP=0
if [[ "$RESTART_VM" == 1 ]]; then
  if [[ "$UP" == 1 ]]; then
    say "stop the daemon"
    sudo /bin/launchctl bootout "$SERVICE" || info "(launchctl bootout said so; checking whether launchd let go)"
    wait_unloaded 120 || die "the daemon is still loaded 2 min after bootout"
    info "stopped"
  fi
  # While the daemon runs it starts the VM again, so it is stopped first. Run from /:
  # _faber cannot enter your working directory.
  say "stop the Linux VM: the new daemon boots it at the configured size"
  T_STOP="$(date +%s)"
  ( cd / && sudo -u _faber "$CLI" engine stop ) || die "faber engine stop failed"
fi

# --- 6. install ----------------------------------------------------------------------------
# From /, since setup runs probes as _faber, which cannot enter your working
# directory; stdin is /dev/null, so nothing can wait on an answer.
run_setup() {
  ( cd / && sudo "$ROOT_OUT/faber" setup --yes --color never </dev/null )
}
say "setup: install $NEW"
run_setup || die "setup failed. It puts the previous daemon back itself: read its output above"

S=""
for _ in $(seq 1 20); do S="$(state)" && break; sleep 3; done
[[ -n "$S" ]] || die "the daemon does not answer after setup"
if [[ "$(jq -r '.draining' <<<"$S")" == true ]]; then
  say "setup left the running daemon in place: restarting it, since only a restart ends a drain"
  sudo /bin/launchctl kickstart -k "$SERVICE" || die "could not restart the daemon"
fi

# --- 7. verify -----------------------------------------------------------------------------
wait_for() { # seconds, what, a jq test on /api/state
  local until now
  now="$(uptime_seconds)" || return 1
  until=$(( now + $1 ))
  while :; do
    if S="$(state)" && [[ "$(jq -r "$3" <<<"$S")" == true ]]; then
      info "ok: $2"
      return 0
    fi
    now="$(uptime_seconds)" || return 1
    if (( now >= until )); then
      warn "not after $1 s: $2"
      return 1
    fi
    sleep 10
  done
}

say "verify"
wait_for 300 "the daemon answers as $NEW" ".update.current == \"$NEW\"" \
  || die "the new daemon does not answer as $NEW: read /Library/Logs/faber/stderr.log"

# A healthy daemon admits nothing while the wall's checker or the VM supervisor is
# down. A second setup run reloads a job launchd could not spawn (the runbook's
# "Verify", rejifald/faber-legacy#479).
WALL='.budget.vm.wall == "open" and (.budget.vm.session == "up" or .budget.vm.session == "not_required")'
if ! wait_for 300 "the wall is open and the macOS session up" "$WALL"; then
  jq -r '"    wall: \(.budget.vm.wall) \(.budget.vm.wall_detail // "")", "    session: \(.budget.vm.session) \(.budget.vm.session_detail // "")"' <<<"$S" || true
  say "setup, once more: it reloads a wall checker or VM supervisor launchd could not spawn"
  run_setup || die "the second setup run failed"
  wait_for 300 "the wall is open and the macOS session up" "$WALL" \
    || die "the wall or the macOS session is still not up: see faber status, and launchctl print for io.github.rejifald.faber.wall and .vm-supervisor"
fi

if [[ -n "$LINUX" ]]; then
  if [[ "$RESTART_VM" == 1 ]]; then
    check="any((.budget.vm.vms // [])[]; .kind == \"linux\" and .state == \"in_service\" and .started_unix >= $T_STOP)"
    what="the Linux VM is in service, booted after the stop"
  else
    check='any((.budget.vm.vms // [])[]; .kind == "linux" and .state == "in_service")'
    what="the Linux VM is in service"
  fi
  wait_for 900 "$what" "$check" || die "the Linux VM is not in service: see faber status"
  # Prove the size from the VM's own launcher: /api/state reports the configured one.
  want="$(jq -r '[.budget.vm.vms[] | select(.kind == "linux")][0] | "\(.cpus) \(.memory_mib)"' <<<"$S")"
  have="$(vm_size)"
  if [[ -z "$have" ]]; then
    warn "could not read the Linux VM's size from its launcher; [linux_vm] asks for $(size "$want")"
  elif [[ "$have" == "$want" ]]; then
    info "ok: the Linux VM runs at $(size "$have"), as configured"
  elif [[ "$RESTART_VM" == 1 ]]; then
    die "the Linux VM came back at $(size "$have"), not the configured $(size "$want")"
  else
    die "installed, but the Linux VM runs at $(size "$have") and [linux_vm] asks for $(size "$want"): run again with --restart-vm"
  fi
fi

HEALTH='.healthy and (.draining | not)'
what="healthy and not draining"
if [[ "$WAS_PAUSED" != true ]]; then
  HEALTH="$HEALTH and (.paused | not)"
  what="healthy, not draining, not paused"
fi
wait_for 120 "$what" "$HEALTH" || die "the daemon is not $what: see faber status"

DONE=1
say "done: this host runs $NEW"
"$CLI" status 2>&1 | sed -n '1,12p' || true
exit 0
}
