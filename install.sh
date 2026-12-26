#!/usr/bin/env bash
#
# faber installer: installs a published release on a Mac, and builds nothing.
#
#   curl -fsSL https://raw.githubusercontent.com/rejifald/faber/main/install.sh | bash
#
# It automates steps 1 and 2 of guide/install.md, with the checks faber's own
# updater makes before it installs a release (ADR-0031). In order, stopping at the
# first that fails:
#
#   1. Check the host: Apple silicon, macOS 15 or later, gh signed in, not root.
#   2. Pick the highest vX.Y.Z that is published, is no pre-release, and has been
#      out for at least 24 hours. Never GitHub's "latest", which can be moved.
#   3. Download that release into a new directory only you can read.
#   4. Check that GitHub signed SHA256SUMS: built by this repository (by its name
#      and its numeric ID), by release.yml on main, from the tag's commit, on a
#      GitHub-hosted runner.
#   5. Check every downloaded file against SHA256SUMS.
#   6. Ask the binaries, as you: that they are this release's version and commit,
#      that they trust this repository's releases, and that this Mac can run
#      faber's VMs. Nothing downloaded runs before this step.
#   7. With sudo: copy the files into a new directory only root can write, check
#      them there again, and run `faber setup` from that copy (as_root). Setup shows
#      its plan and asks before it changes anything.
#
# Without a terminal it stops after step 6, runs no sudo, and says how to finish.
#
# There is no way round a check: a release that cannot be verified is not
# installed. Building from source is a separate path, for working on faber
# (guide/install.md, "Building from source").
#
# Flags, all optional:
#   --daemon-only   leave out the menu-bar app
#   --with-app      install it too, which is the default
#   -h, --help
#
# Keeps to bash 3.2, which macOS ships. Everything is in functions and `main` is
# the last line, so a download cut short runs nothing. tests/installer_script.rs
# runs this script without that line, with stand-ins for gh and sudo.
set -euo pipefail

REPO=rejifald/faber
# The repository's numeric ID, as in crates/faber-release/src/policy.rs: a renamed
# or re-created repository keeps the name and not the ID.
REPO_ID=1442751713
SIGNER_WORKFLOW="$REPO/.github/workflows/release.yml"
SIGNER="https://github.com/$SIGNER_WORKFLOW@refs/heads/main"
MATURITY_SECS=86400

# The release's files, named as release.yml stages them. Setup takes the launcher,
# the guest agent and the app's archive from beside the binary it runs from.
FABER=faber-aarch64-apple-darwin
LAUNCHER=faber-launcher-aarch64-apple-darwin
AGENT=faber-agent-aarch64-apple-darwin
APP=faber-app-aarch64-apple-darwin.tar.gz
SUMS_FILE=SHA256SUMS
BUNDLE_FILE=SHA256SUMS.sigstore.json

INSTALL_URL="https://raw.githubusercontent.com/$REPO/main/install.sh"
GUIDE="https://github.com/$REPO/blob/main/guide"

ASSETS=("$FABER" "$LAUNCHER" "$AGENT" "$APP")
TTY=""          # the terminal setup asks on, if there is one
DL=""           # the download directory, while it exists
VERSION=""      # the release's x.y.z
COMMIT=""       # the commit its tag points to
SUMS=""         # the signed SHA256SUMS lines for ASSETS
# Where root's copy goes: every directory above it is root's.
ROOT_BASE=/private/var/db/faber-install

say()  { printf '\n\033[1m==> %s\033[0m\n' "$*"; }
info() { printf '    %s\n' "$*"; }
die()  { printf '\033[31mxx  %s\033[0m\n' "$*" >&2; exit 1; }

# Spelled out rather than read from the header: piped into bash there is no $0.
usage() {
  cat <<USAGE
faber installer: downloads the newest faber release that has been out for a day,
checks that GitHub signed it, and runs its setup, which shows its plan and asks
before it changes anything. It builds nothing, and needs the GitHub CLI (gh),
signed in.

  curl -fsSL $INSTALL_URL | bash

Options:
  --daemon-only   leave out the menu-bar app
  --with-app      install it too (the default)
  -h, --help      this text

Passing options through a pipe needs bash's -s:
  curl -fsSL $INSTALL_URL | bash -s -- --daemon-only

The same steps by hand: $GUIDE/install.md
USAGE
}

# Setup asks its questions on the terminal: under `curl | bash` stdin is the script.
open_tty() {
  if [[ -t 1 ]] && : >/dev/tty 2>/dev/null; then TTY=/dev/tty; fi
}

cleanup() {
  [[ -z "$DL" ]] || rm -rf "$DL"
  DL=""
}

source_build() {
  die "$1 asks for a build from source, and this script installs releases only. Building from source is in $GUIDE/install.md, \"Building from source\"."
}

# --- 1. the host -----------------------------------------------------------------
check_host() {
  local macos major
  [[ "$(uname -s)" == Darwin ]] \
    || die "faber's releases are for macOS. For a Linux host, see $GUIDE/linux-host.md."
  [[ "$(uname -m)" == arm64 ]] \
    || die "faber's releases need a Mac with Apple silicon; this one is $(uname -m)."
  macos="$(sw_vers -productVersion)"
  major="${macos%%.*}"
  [[ "$major" =~ ^[0-9]+$ && "$major" -ge 15 ]] \
    || die "faber needs macOS 15 or later; this Mac runs $macos."
  [[ "$(id -u)" != 0 ]] \
    || die "run this as yourself, not as root: it asks for your sudo password at the one step that needs it."
  command -v gh >/dev/null 2>&1 \
    || die "the GitHub CLI (gh) is missing, and without it the release cannot be verified. Install it from https://cli.github.com, run 'gh auth login', then run this again."
  gh auth status --hostname github.com >/dev/null 2>&1 \
    || die "gh is not signed in to github.com, and without it the release cannot be verified. Run 'gh auth login', then run this again."
}

# --- 2. the release --------------------------------------------------------------
# The highest version that qualifies, or nothing.
pick_version() {
  local list now tag draft prerelease published
  list="$(gh api "repos/$REPO/releases?per_page=100" --paginate --jq \
    '.[] | [.tag_name, .draft, .prerelease, (.published_at | if . then fromdateiso8601 else "-" end)] | @tsv')" \
    || return 1
  now="$(date +%s)"
  while IFS=$'\t' read -r tag draft prerelease published; do
    [[ "$draft" == false && "$prerelease" == false ]] || continue
    [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ && "$published" =~ ^[0-9]+$ ]] || continue
    (( now - published >= MATURITY_SECS )) || continue
    printf '%s\n' "${tag#v}"
  done <<<"$list" | sort -t. -k1,1n -k2,2n -k3,3n | tail -n1
}

pick_release() {
  VERSION="$(pick_version)" || die "could not list $REPO's releases: see gh's message above."
  [[ -n "$VERSION" ]] \
    || die "$REPO has no release that has been out for 24 hours. A new release waits a day before anything installs it: try again later."
  COMMIT="$(gh api "repos/$REPO/commits/tags/v$VERSION" --jq .sha)" \
    || die "could not read the commit v$VERSION points to: see gh's message above."
  [[ "$COMMIT" =~ ^[0-9a-f]{40}$ ]] || die "v$VERSION points to '$COMMIT', which is not a commit."
  info "v$VERSION, from commit $COMMIT"
}

# --- 3. the download -------------------------------------------------------------
download() {
  local f args=()
  DL="$(mktemp -d "${TMPDIR:-/tmp}/faber-install.XXXXXX")" || die "could not make a download directory."
  for f in "$SUMS_FILE" "$BUNDLE_FILE" "${ASSETS[@]}"; do args+=(--pattern "$f"); done
  gh release download "v$VERSION" --repo "$REPO" --dir "$DL" "${args[@]}" \
    || die "could not download v$VERSION: see gh's message above."
  for f in "$SUMS_FILE" "$BUNDLE_FILE" "${ASSETS[@]}"; do
    [[ -f "$DL/$f" ]] || die "release v$VERSION has no $f."
  done
}

# --- 4. the signature ------------------------------------------------------------
# Leaves the signed text in SUMS. It is read once, and the digest gh verified has to
# be that text's, so everything after this compares against what GitHub signed and
# never against the file again.
check_attestation() {
  local text digest verified id signer subject
  text="$(cat "$DL/$SUMS_FILE")"
  digest="$(printf '%s\n' "$text" | shasum -a 256)"
  digest="${digest%% *}"
  # shellcheck disable=SC2016  # $c is jq's
  verified="$(gh attestation verify "$DL/$SUMS_FILE" --repo "$REPO" \
    --bundle "$DL/$BUNDLE_FILE" \
    --signer-workflow "$SIGNER_WORKFLOW" \
    --source-ref refs/heads/main \
    --source-digest "$COMMIT" \
    --deny-self-hosted-runners \
    --format json --jq '.[].verificationResult
      | .signature.certificate as $c | .statement.subject[]
      | [$c.sourceRepositoryIdentifier, $c.buildSignerURI, .digest.sha256] | join(" ")')" \
    || die "attestation: GitHub's signature on v$VERSION could not be verified. Nothing was run or installed. If gh says it does not know a flag, update gh and run this again."
  [[ "$verified" != *$'\n'* ]] || die "attestation: v$VERSION is signed for more than its $SUMS_FILE."
  read -r id signer subject <<<"$verified"
  [[ "$id" == "$REPO_ID" ]] \
    || die "attestation: v$VERSION was built by the repository with ID '$id', not $REPO_ID ($REPO)."
  [[ "$signer" == "$SIGNER" ]] \
    || die "attestation: v$VERSION was signed by '$signer', not $SIGNER."
  [[ "$subject" == "$digest" ]] \
    || die "attestation: $SUMS_FILE is not the file GitHub signed."
  SUMS="$text"
}

# --- 5. the checksums ------------------------------------------------------------
# Narrows SUMS to the files this script uses: `shasum -c` says nothing of a file
# that is not listed, and fails on a listed one that was not downloaded.
check_sums() {
  local f line found used=""
  for f in "${ASSETS[@]}"; do
    found=""
    while IFS= read -r line; do
      [[ "${line#* }" == " $f" && "${line%% *}" =~ ^[0-9a-f]{64}$ ]] || continue
      [[ -z "$found" ]] || die "checksums: $SUMS_FILE lists $f twice."
      found="$line"
    done <<<"$SUMS"
    [[ -n "$found" ]] || die "checksums: $SUMS_FILE does not list $f."
    used="$used$found"$'\n'
  done
  SUMS="${used%$'\n'}"
  printf '%s\n' "$SUMS" | ( cd "$DL" && shasum -a 256 -c - ) \
    || die "checksums: a downloaded file is not the one that was signed."
}

# --- 6. what the binaries say ----------------------------------------------------
check_version() { # <file> <program> [<pattern the line ends with>]
  local line
  line="$("$DL/$1" --version)" || die "version: $1 does not run."
  [[ "$line" =~ ^$2\ ([0-9]+\.[0-9]+\.[0-9]+)\+g([0-9a-f]{7,40})${3:-}$ ]] \
    || die "version: $1 reports '$line', not '$2 $VERSION+g<commit>'."
  [[ "${BASH_REMATCH[1]}" == "$VERSION" ]] \
    || die "version: $1 reports ${BASH_REMATCH[1]}, not $VERSION."
  [[ "$COMMIT" == "${BASH_REMATCH[2]}"* ]] \
    || die "version: $1 was built from commit ${BASH_REMATCH[2]}, not v$VERSION's $COMMIT."
}

# The releases the installed faber will accept from then on. release.yml checks the
# same with scripts/check-release-policy.sh, which a script run through a pipe
# does not have.
check_policy() {
  local policy line id="" signer=""
  policy="$("$DL/$FABER" provenance-policy)" || die "policy: $FABER does not say which releases it trusts."
  [[ "${policy%%$'\n'*}" == "policy: release" ]] \
    || die "policy: $FABER enforces '${policy%%$'\n'*}', not the release policy."
  while IFS= read -r line; do
    case "$line" in
      "repository_id: "*) id="${line#*: }" ;;
      "signer_workflow: "*) signer="${line#*: }" ;;
    esac
  done <<<"$policy"
  [[ "$id" == "$REPO_ID" ]] || die "policy: $FABER trusts repository '$id', not $REPO_ID ($REPO)."
  [[ "$signer" == "$SIGNER" ]] || die "policy: $FABER trusts the signer '$signer', not $SIGNER."
}

check_binaries() {
  chmod 700 "$DL/$FABER" "$DL/$LAUNCHER" "$DL/$AGENT"
  check_version "$FABER" faber
  check_version "$LAUNCHER" faber-vm
  check_version "$AGENT" faber-agent '\ protocol=[0-9]+'
  check_policy
  "$DL/$FABER" setup --check-vm-runtime \
    || die "this Mac cannot run faber's VMs yet: the line above says what is missing."
}

# --- 7. root ---------------------------------------------------------------------
# The whole of what root does, in one shell of its own, so one password covers it
# and its copy is removed however it ends. The download directory is yours, and
# anything running as you can write there, so root takes a copy into a directory
# only it can write and checks the copy. Root opens it to others only then: setup
# runs probes as _faber, which has to be able to enter it.
#
# Root's shell knows nothing of this script but this function (install_as_root):
# no other function or variable of it can be used here. Commands are named in full,
# since sudo may keep your PATH.
as_root() { # <download directory> <base of root's directory> <sums> <binary> [<file>...]
  set -euo pipefail
  local from="$1" base="$2" sums="$3"
  shift 3
  ROOT_DIR="$(/usr/bin/mktemp -d "$base.XXXXXX")"
  trap '/bin/rm -rf "$ROOT_DIR"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  trap 'exit 129' HUP
  # Only the bytes: `install` and `cp` can bring a file's access list along, and
  # one that lets you write would outlive the check.
  local f
  for f in "$@"; do
    /bin/cat "$from/$f" > "$ROOT_DIR/$f"
    /bin/chmod 755 "$ROOT_DIR/$f"
  done
  if ! printf '%s\n' "$sums" | ( cd "$ROOT_DIR" && /usr/bin/shasum -a 256 -c - ); then
    echo "xx  checksums: a file changed after it was verified. Nothing was installed: run the installer again." >&2
    exit 1
  fi
  /bin/chmod 755 "$ROOT_DIR"
  # From /: _faber cannot enter your working directory.
  cd /
  "$ROOT_DIR/$1" setup
}

install_as_root() {
  # shellcheck disable=SC2024  # the terminal is yours to open, and setup reads it
  sudo /bin/bash -c "$(declare -f as_root)"$'\n''as_root "$@"' faber-install \
    "$DL" "$ROOT_BASE" "$SUMS" "${ASSETS[@]}" <"$TTY"
}

main() {
  local flags=""
  while (( $# )); do
    case "$1" in
      --with-app)    flags="" ; ASSETS=("$FABER" "$LAUNCHER" "$AGENT" "$APP") ;;
      --daemon-only) flags=" -s -- --daemon-only" ; ASSETS=("$FABER" "$LAUNCHER" "$AGENT") ;;
      --ref|--ref=*|--dir|--dir=*) source_build "${1%%=*}" ;;
      -y|--yes)      info "$1 has nothing to answer here: only setup asks, and it always does." ;;
      -h|--help)     usage; exit 0 ;;
      *)             die "unknown option: $1 (try --help)" ;;
    esac
    shift
  done
  [[ -z "${FABER_REF:-}" ]]  || source_build FABER_REF
  [[ -z "${FABER_SRC:-}" ]]  || source_build FABER_SRC
  [[ -z "${FABER_REPO:-}" ]] || source_build FABER_REPO
  # Every gh call below means github.com, whatever host your shell points gh at.
  export GH_HOST=github.com

  open_tty
  trap cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  trap 'exit 129' HUP

  say "Checking this Mac"
  check_host
  info "macOS $(sw_vers -productVersion), gh signed in"

  say "Choosing the release"
  pick_release

  say "Downloading it"
  download

  say "Verifying it"
  check_attestation
  info "signed by $SIGNER"
  check_sums
  check_binaries

  if [[ -z "$TTY" ]]; then
    cat <<DONE

v$VERSION is verified, and nothing was installed: setup asks before it changes
anything, and there is no terminal to ask on. To install it, run this from
Terminal.app. It downloads and verifies the release again.

  curl -fsSL $INSTALL_URL | bash$flags
DONE
    return 0
  fi

  say "Running setup with sudo, from a verified copy only root can write"
  install_as_root || die "setup did not finish: its output is above."

  cat <<NEXT

Once setup has gone through, two commands connect faber to GitHub. Until then it
sits in standby, and 'faber status' says so:

  faber auth link
  sudo faber auth set

Then give it a runner image and send it a repository's jobs, steps 4 to 6 of
$GUIDE/install.md
NEXT
}

main "$@"
