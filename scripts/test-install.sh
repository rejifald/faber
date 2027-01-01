#!/usr/bin/env bash
# install.sh against a made-up release: one that installs, and one refused for each
# check it makes. gh, sudo, uname, sw_vers and id are stand-ins, the "binaries" are
# shell scripts, and nothing reaches the network, root or an installed faber.
# tests/installer_script.rs runs it from `cargo test`.
#
# The script under test is install.sh without its last line, `main "$@"`, so a case
# can say whether there is a terminal and where root's directory goes. It is given a
# terminal unless a case says otherwise: without one it never calls sudo, and "sudo
# was not called" would prove nothing.
set -euo pipefail
cd "$(dirname "$0")/.."

T="$(mktemp -d "${TMPDIR:-/tmp}/test-install.XXXXXX")"
trap 'rm -rf "$T"' EXIT
export T
mkdir "$T/bin" "$T/tmp" "$T/root"

[[ "$(tail -n 1 install.sh)" == 'main "$@"' ]] || {
  echo "install.sh does not end with: main \"\$@\""
  exit 1
}
sed '$d' install.sh > "$T/lib.sh"

# --- stand-ins ----------------------------------------------------------------
stub() { cat > "$T/bin/$1"; chmod 755 "$T/bin/$1"; }

stub uname <<'STUB'
#!/bin/bash
case "$1" in -m) echo "$MACHINE" ;; *) echo "$SYSTEM" ;; esac
STUB
stub sw_vers <<'STUB'
#!/bin/bash
echo "$MACOS"
STUB
stub id <<'STUB'
#!/bin/bash
echo "$MY_UID"
STUB
# Prints what each call's --jq filter leaves of GitHub's answer.
stub gh <<'STUB'
#!/bin/bash
echo "gh $*" >> "$T/log"
[[ "$GH_HOST" == github.com || "$1" == auth ]] || exit 9
case "$1 $2" in
  "auth status") exit "$GH_AUTH" ;;
  "api repos/rejifald/faber/releases"*) cat "$T/releases" ;;
  "api repos/rejifald/faber/commits/tags/"*) echo "$COMMIT_OF_TAG" ;;
  "release download")
    while (( $# )); do
      case "$1" in
        --dir) dir="$2" ;;
        --pattern) if [[ -e "$T/release/$2" ]]; then cp "$T/release/$2" "$dir/"; fi ;;
      esac
      shift
    done ;;
  "attestation verify")
    [[ "$ATTESTED" == yes ]] || { echo "no matching attestation" >&2; exit 1; }
    sum="$(shasum -a 256 < "${ATTESTED_FILE:-$3}")"
    echo "$SIGNED_BY_ID $SIGNED_BY ${sum%% *}" ;;
  *) echo "unexpected: gh $*" >&2; exit 9 ;;
esac
STUB
# Runs the command as you. $SWAP is a file of the download to change first, as any
# process of yours could while sudo waits for the password; $OPEN is one to let
# everyone write, by an access list that leaves its mode and its bytes as they are.
stub sudo <<'STUB'
#!/bin/bash
echo "sudo $1" >> "$T/log"
[[ -z "$SWAP" ]] || echo "# changed" >> "$(echo "$T"/tmp/faber-install.*)/$SWAP"
[[ -z "$OPEN" ]] || chmod +a "everyone allow write" "$(echo "$T"/tmp/faber-install.*)/$OPEN"
exec "$@"
STUB

# --- the release --------------------------------------------------------------
faber="faber-aarch64-apple-darwin"
launcher="faber-launcher-aarch64-apple-darwin"
agent="faber-agent-aarch64-apple-darwin"
app="faber-app-aarch64-apple-darwin.tar.gz"
commit=0123456789abcdef0123456789abcdef01234567
signer=https://github.com/rejifald/faber/.github/workflows/release.yml@refs/heads/main
id=1442751713

# binary <asset> <variable holding its --version line>
binary() {
  cat > "$T/release/$1" <<BINARY
#!/bin/bash
echo "ran $1 \$*" >> "\$T/log"
case "\$*" in
  --version) echo "\$$2" ;;
  provenance-policy) printf 'policy: %s\nrepository_id: %s\nsigner_workflow: %s\n' "\$POLICY" "\$POLICY_ID" "\$POLICY_SIGNER" ;;
  "setup --check-vm-runtime") exit "\$VM_RUNTIME" ;;
  setup)
    dir="\$(dirname "\$0")"
    echo "setup in \$dir \$(ls -ld "\$dir" | cut -c1-10) from \$(pwd): \$(LC_ALL=C ls "\$dir" | tr '\n' ' ')" >> "\$T/log"
    ! ls -le "\$dir" 2>/dev/null | grep -q " allow " || echo "an access list in \$dir" >> "\$T/log"
    exit "\$SETUP" ;;
esac
BINARY
}

sums() { ( cd "$T/release" && shasum -a 256 faber-* > SHA256SUMS ); }

# release <tag> <draft> <prerelease> <hours since it was published>
release() { printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$(( $(date +%s) - $4 * 3600 ))" >> "$T/releases"; }

# A good release, and a Mac that takes it.
fresh() {
  rm -rf "$T/release" "$T/log" "$T/releases"
  mkdir "$T/release"
  touch "$T/log"
  binary "$faber" V_FABER
  binary "$launcher" V_LAUNCHER
  binary "$agent" V_AGENT
  echo app > "$T/release/$app"
  echo other > "$T/release/faber-golden-prep-aarch64-apple-darwin"
  sums
  echo '{}' > "$T/release/SHA256SUMS.sigstore.json"
  release v1.2.3 false false 100
  export SYSTEM=Darwin MACHINE=arm64 MACOS=15.0 MY_UID=501 GH_AUTH=0
  export COMMIT_OF_TAG=$commit ATTESTED=yes ATTESTED_FILE="" SIGNED_BY_ID=$id SIGNED_BY=$signer
  export V_FABER="faber 1.2.3+g0123456" V_LAUNCHER="faber-vm 1.2.3+g0123456"
  export V_AGENT="faber-agent 1.2.3+g0123456 protocol=4"
  export POLICY=release POLICY_ID=$id POLICY_SIGNER=$signer
  export VM_RUNTIME=0 SETUP=0 SWAP="" OPEN=""
  terminal=/dev/null
}

# --- checks -------------------------------------------------------------------
fail() {
  echo "$label: $*"
  echo "--- output"; echo "$out"
  echo "--- calls"; cat "$T/log"
  exit 1
}

# Runs the installer with these arguments. Sets $out and $code.
install() {
  code=0
  # shellcheck disable=SC2016  # expanded by the shell it starts
  out="$(env -u FABER_REF -u FABER_SRC -u FABER_REPO -u GH_HOST \
    ${with:+"$with"} PATH="$T/bin:$PATH" TMPDIR="$T/tmp" \
    /bin/bash -c '
      . "$1"
      ROOT_BASE="$2/faber-install" terminal="$3"
      open_tty() { TTY="$terminal"; }
      shift 3
      main "$@"' install.sh "$T/lib.sh" "$T/root" "$terminal" "$@" 2>&1 </dev/null)" || code=$?
  with=""
  [[ -z "$(ls -A "$T/tmp")$(ls -A "$T/root")" ]] || fail "left a directory behind"
}
with=""

logged()  { grep -qF -e "$1" "$T/log" || fail "no call: $1"; }
unlogged() { ! grep -q -e "$1" "$T/log" || fail "unexpected call: $1"; }

installs() { # <label> [<argument>...]
  label="$1"; shift
  install "$@"
  [[ "$code" == 0 ]] || fail "expected it to install, exit $code"
  logged "ran $faber setup"
}

# refuses <label> <text of the message> [<argument>...]: it stops, says so, and
# never calls sudo.
refuses() {
  label="$1"; local text="$2"; shift 2
  install "$@"
  [[ "$code" != 0 ]] || fail "expected a refusal"
  [[ "$out" == *"xx  $text"* ]] || fail "refused for the wrong reason (wanted '$text')"
  unlogged '^sudo'
}
ran_nothing()        { unlogged '^ran'; }
downloaded_nothing() { unlogged '^gh release download'; }

# --- the release that installs ------------------------------------------------
fresh
installs "a good release"
logged "/SHA256SUMS --repo rejifald/faber --bundle "
for flag in "SHA256SUMS.sigstore.json --signer-workflow rejifald/faber/.github/workflows/release.yml" \
  "--source-ref refs/heads/main" "--source-digest $commit" "--deny-self-hosted-runners"; do
  logged "$flag"
done
logged "setup in $T/root/faber-install."
logged " drwxr-xr-x from /: $faber $agent $app $launcher "
[[ "$(grep -c '^sudo' "$T/log")" == 1 ]] || fail "expected one sudo"
[[ "$(grep -n -m 1 '^ran' "$T/log" | cut -d: -f1)" -gt "$(grep -n '^gh attestation' "$T/log" | cut -d: -f1)" ]] \
  || fail "ran a downloaded file before the attestation"

fresh
installs "--daemon-only" --daemon-only
logged " from /: $faber $agent $launcher "

fresh
terminal=""
label="no terminal"
install --daemon-only
[[ "$code" == 0 && "$out" == *"install.sh | bash -s -- --daemon-only"* ]] || fail "expected the command to finish with"
logged "ran $faber setup --check-vm-runtime"
unlogged '^sudo'

fresh
SETUP=3
label="setup fails or is declined"
install
[[ "$code" != 0 && "$out" == *"setup did not finish"* ]] || fail "expected setup's failure to be the installer's"

# --- the host -----------------------------------------------------------------
fresh; SYSTEM=Linux; refuses "Linux" "faber's releases are for macOS"; downloaded_nothing
fresh; MACHINE=x86_64; refuses "an Intel Mac" "faber's releases need a Mac with Apple silicon"; downloaded_nothing
fresh; MACOS=14.7; refuses "macOS 14" "faber needs macOS 15"; downloaded_nothing
fresh; MY_UID=0; refuses "root" "run this as yourself"; downloaded_nothing
fresh; GH_AUTH=1; refuses "gh signed out" "gh is not signed in"; downloaded_nothing
fresh; VM_RUNTIME=1; refuses "no VM runtime" "this Mac cannot run faber's VMs"

# --- a request for something else than a release --------------------------------
fresh; refuses "--ref" "--ref asks for a build from source" --ref v1.2.3; unlogged .
fresh; refuses "--dir" "--dir asks for a build from source" --dir=src; unlogged .
for name in FABER_REF FABER_SRC FABER_REPO; do
  fresh; with="$name=x"; refuses "$name" "$name asks for a build from source"; unlogged .
done

# --- which release ------------------------------------------------------------
fresh
: > "$T/releases"
release v3.0.0 true false 100
release v2.9.0 false true 100
release v2.8.0-rc1 false false 100
release nightly false false 100
release v2.0.0 false false 23
release v1.2.3 false false 25
release v0.10.0 false false 900
printf 'v9.0.0\ttrue\tfalse\t-\n' >> "$T/releases"
installs "the highest of the old enough ones"
logged "gh release download v1.2.3 "

fresh
: > "$T/releases"
release v0.9.0 false false 100
release v1.2.3 false false 24
installs "versions compare as numbers, and 24 hours is enough"
logged "gh release download v1.2.3 "

fresh
: > "$T/releases"
release v1.2.3 false false 23
refuses "none old enough" "rejifald/faber has no release that has been out for 24 hours"; downloaded_nothing

fresh; COMMIT_OF_TAG=main; refuses "a tag with no commit" "v1.2.3 points to 'main'"; downloaded_nothing

# --- the signature: nothing downloaded has run ----------------------------------
fresh; ATTESTED=no; refuses "a failed attestation" "attestation: GitHub's signature"; ran_nothing
fresh; SIGNED_BY_ID=424242; refuses "another repository's ID" "attestation: v1.2.3 was built by the repository with ID '424242'"; ran_nothing
fresh; SIGNED_BY_ID=""; refuses "no repository ID" "attestation: v1.2.3 was built by"; ran_nothing
fresh; SIGNED_BY="${signer%main}dev"; refuses "another ref's signer" "attestation: v1.2.3 was signed by"; ran_nothing
fresh; echo x > "$T/other"; ATTESTED_FILE="$T/other"; refuses "another file's attestation" "attestation: SHA256SUMS is not the file"; ran_nothing

# --- the checksums ------------------------------------------------------------
for f in "$faber" "$launcher" "$agent" "$app"; do
  fresh; echo "# changed" >> "$T/release/$f"; refuses "$f changed" "checksums: a downloaded file is not"; ran_nothing
  fresh; grep -v " $f\$" "$T/release/SHA256SUMS" > "$T/s"; mv "$T/s" "$T/release/SHA256SUMS"
  refuses "$f not listed" "checksums: SHA256SUMS does not list $f"; ran_nothing
  fresh; rm "$T/release/$f"; refuses "$f not in the release" "release v1.2.3 has no $f"; ran_nothing
  fresh; SWAP="$f"; label="$f changed after it was verified"
  install
  [[ "$code" != 0 && "$out" == *"a file changed after it was verified"* ]] || fail "expected root's check to stop it"
  logged "sudo /bin/bash"
  unlogged "^ran $faber setup\$"
done

# macOS's access lists: Linux has no `chmod +a`.
if [[ "$(/usr/bin/uname 2>/dev/null)" == Darwin ]]; then
  for f in "$faber" "$launcher"; do
    fresh; OPEN="$f"; installs "$f with an access list"
    unlogged "^an access list"
  done
fi

# --- what the binaries say ----------------------------------------------------
fresh; V_FABER="faber 1.2.4+g0123456"; refuses "another version" "version: $faber reports 1.2.4, not 1.2.3"
fresh; V_FABER="faber 1.2.3+gfedcba9"; refuses "another commit" "version: $faber was built from commit fedcba9"
fresh; V_FABER="faber 1.2.3"; refuses "no commit" "version: $faber reports 'faber 1.2.3'"
fresh; V_LAUNCHER="faber-vm 1.2.4+g0123456"; refuses "another launcher version" "version: $launcher reports 1.2.4"
fresh; V_AGENT="faber-agent 1.2.3+gfedcba9 protocol=4"; refuses "another agent commit" "version: $agent was built from"
fresh; V_AGENT="faber-agent 1.2.3+g0123456"; refuses "an agent with no protocol" "version: $agent reports"
fresh; POLICY=sandbox; refuses "the sandbox policy" "policy: $faber enforces 'policy: sandbox'"
fresh; POLICY_ID=424242; refuses "a policy for another repository" "policy: $faber trusts repository '424242'"
fresh; POLICY_SIGNER="${signer%main}dev"; refuses "a policy for another signer" "policy: $faber trusts the signer"

echo "install.sh: every case passed"
