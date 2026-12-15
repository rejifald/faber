#!/usr/bin/env bash
#
# Run faber's Linux SYSTEM install (ADR-0025) end to end on a clean Debian 13
# system with systemd, and check what it leaves behind: `deploy/install.sh`,
# `sudo faber setup --yes`, the accounts, the unit, `faber status` answering the
# operator, `faber check-config` on the starter config, then `sudo faber
# uninstall --yes`, which must remove all of it.
#
# The "system" is a throwaway privileged container with systemd as PID 1 and
# its own dockerd, so the run mutates nothing on the machine that starts it but
# that container. CI runs it on ubuntu-latest (.github/workflows/ci.yml); it
# needs Docker and a Linux faber binary built for the Docker host's
# architecture:
#
#   cargo build --locked && scripts/linux-host-e2e.sh target/debug/faber
#
# Nothing in it talks to GitHub: no token is stored and no job runs, so the
# daemon it checks is in standby. guide/linux-host.md says what this covers and
# what it does not.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

[[ $# -eq 1 ]] || { echo "usage: $0 <linux faber binary>" >&2; exit 2; }
FABER="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
[[ -x "$FABER" ]] || { echo "$FABER is not an executable" >&2; exit 2; }

IMAGE="faber-linux-host-e2e:debian13"
NAME="faber-linux-host-e2e-$$"
# A placeholder person, as in the setup fixtures; not anyone's real account.
OPERATOR="owner"

cleanup() {
  docker rm -f "$NAME" >/dev/null 2>&1 || true
}
trap cleanup EXIT

step() { printf '\n==> %s\n' "$*"; }
fail() { printf '\nFAIL: %s\n' "$*" >&2; diagnose; exit 1; }

# Root inside the container.
in_root() { docker exec "$NAME" bash -lc "$1"; }
# The operator, through a login shell, so group memberships setup granted are
# read afresh, as they are for a person who logs in again.
in_operator() { docker exec "$NAME" su -l "$OPERATOR" -c "$1"; }

diagnose() {
  step "diagnostics"
  in_root 'systemctl --no-pager status faber.service' || true
  in_root 'journalctl --no-pager -u faber.service -n 200' || true
  in_root 'ls -la /etc/faber /var/lib/faber /var/log/faber /var/cache/faber' || true
}

step "build a Debian 13 image with systemd, sudo and Docker"
docker build -q -t "$IMAGE" - <<'EOF' >/dev/null
FROM debian:trixie
ENV DEBIAN_FRONTEND=noninteractive
# Debian 13 ships the docker command in docker-cli, a recommend of docker.io
# that --no-install-recommends would otherwise leave out.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      systemd systemd-sysv dbus sudo ca-certificates procps \
      docker.io docker-cli \
 && rm -rf /var/lib/apt/lists/*
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
EOF

step "boot it"
# --cgroupns=private gives systemd and dockerd a writable cgroup tree of their
# own; the anonymous volume keeps the inner Docker's storage off the outer
# overlay filesystem, which overlay2 cannot stack on.
docker run -d --name "$NAME" --privileged --cgroupns=private \
  --tmpfs /run --tmpfs /run/lock -v /var/lib/docker "$IMAGE" >/dev/null
for _ in $(seq 60); do
  state="$(docker exec "$NAME" systemctl is-system-running 2>/dev/null || true)"
  [[ "$state" == running || "$state" == degraded ]] && break
  sleep 1
done
echo "systemd: $state"
in_root 'systemctl is-active docker.service' || fail "dockerd did not start"

step "an operator who may use sudo"
in_root "useradd -m -s /bin/bash $OPERATOR \
  && echo '$OPERATOR ALL=(ALL) NOPASSWD: ALL' >/etc/sudoers.d/$OPERATOR \
  && chmod 0440 /etc/sudoers.d/$OPERATOR"
docker exec "$NAME" mkdir -p /opt/faber
docker cp "$REPO_DIR/deploy" "$NAME:/opt/faber/deploy"
docker exec "$NAME" mkdir -p /opt/faber/docker
docker cp "$REPO_DIR/docker/runner" "$NAME:/opt/faber/docker/runner"
docker cp "$FABER" "$NAME:/opt/faber/faber"
in_root "chown -R root:root /opt/faber && chmod 0755 /opt/faber/faber"

step "deploy/install.sh, with no terminal: it names the command to run"
out="$(in_operator 'FABER_BIN=/opt/faber/faber /opt/faber/deploy/install.sh' 2>&1)" \
  || fail "install.sh: $out"
echo "$out"
grep -q 'sudo /opt/faber/faber setup' <<<"$out" || fail "install.sh did not name setup"

step "sudo faber setup --yes"
in_operator 'sudo /opt/faber/faber setup --yes' || fail "setup failed"

step "the accounts, groups and directories"
in_root 'getent passwd _faber _faber_vm' || fail "accounts missing"
in_root 'getent group _faber _faber_vm _faber_operator' || fail "groups missing"
in_root "id -nG $OPERATOR | tr ' ' '\n' | grep -qx _faber_operator" \
  || fail "operator is not in _faber_operator"
in_root "id -nG _faber | tr ' ' '\n' | grep -qx docker" || fail "_faber is not in docker"
in_root "! id -nG $OPERATOR | tr ' ' '\n' | grep -qx _faber" \
  || fail "the operator joined _faber, which alone reads the token"
for d in /etc/faber /var/lib/faber /var/lib/faber/bin /var/log/faber /var/cache/faber /var/lib/faber-vm; do
  in_root "test -d $d" || fail "$d missing"
done
in_root 'test "$(stat -c %U /var/lib/faber)" = _faber' || fail "/var/lib/faber not owned by _faber"
in_root 'test -f /etc/faber/setup.json' || fail "no setup record"
in_root 'test -x /usr/local/bin/faber && test -x /var/lib/faber/bin/faber' || fail "binaries missing"

step "the unit"
in_root 'test -f /etc/systemd/system/faber.service' || fail "no unit file"
in_root '! grep -n "{{" /etc/systemd/system/faber.service' || fail "a placeholder survived"
in_root 'systemctl is-enabled faber.service' || fail "unit not enabled"
in_root 'systemctl is-active faber.service' || fail "unit not active"
in_root 'test "$(systemctl show -p User --value faber.service)" = _faber' \
  || fail "unit does not run as _faber"

step "faber status answers the operator over the control socket"
in_operator 'faber status' || fail "faber status failed"
in_operator 'faber status --json | head -c 400; echo'

step "faber check-config accepts the starter config"
in_operator 'faber check-config --config /opt/faber/deploy/config.starter.toml' \
  || fail "check-config refused the starter"
in_root 'grep -q "^dind = false" /var/lib/faber/config.toml' || fail "seeded config is not the starter"
in_operator 'faber check-config --config /var/lib/faber/config.toml' || fail "check-config refused the seeded config"

step "faber auth: link answers the operator, set refuses a malformed token"
# Storing a real token needs GitHub and a token, which this run has neither of:
# guide/linux-host.md lists it as not covered here.
in_operator 'faber auth link' || fail "faber auth link failed"
if out="$(in_operator 'echo not-a-token | sudo faber auth set' 2>&1)"; then
  fail "auth set accepted a malformed token: $out"
fi
echo "$out"
grep -qi 'token' <<<"$out" || fail "auth set failed for another reason: $out"
in_root 'test -z "$(ls -A /etc/faber/credentials 2>/dev/null)"' || fail "a malformed token was stored"

step "the starter runner image builds for this host, with the legacy builder"
# Debian's docker.io comes without buildx, so TARGETARCH is unset here: the
# case tests/runner_dockerfile.rs guards.
host_arch="$(in_root 'dpkg --print-architecture')"
in_root 'DOCKER_BUILDKIT=0 docker build -q -t faber-runner:local /opt/faber/docker/runner' \
  || fail "the runner image did not build"
image_arch="$(in_root "docker image inspect -f '{{.Architecture}}' faber-runner:local")"
[[ "$image_arch" == "$host_arch" ]] || fail "runner image is $image_arch on a $host_arch host"
in_root "docker run --rm --entrypoint node faber-runner:local -p process.arch"
in_root "docker run --rm --entrypoint /runner/bin/Runner.Listener faber-runner:local --version" \
  || fail "the runner in the image does not run on this host"

step "a re-run plans nothing and keeps the daemon up"
in_operator 'sudo /opt/faber/faber setup --yes' || fail "re-run failed"
in_root 'systemctl is-active faber.service' || fail "unit not active after a re-run"

step "sudo faber uninstall --yes"
in_operator 'sudo /usr/local/bin/faber uninstall --yes' || fail "uninstall failed"
in_root '! getent passwd _faber && ! getent passwd _faber_vm' || fail "accounts left behind"
in_root '! getent group _faber_operator' || fail "operator group left behind"
in_root 'test ! -e /etc/systemd/system/faber.service' || fail "unit left behind"
in_root '! systemctl is-active faber.service' || fail "daemon still running"
in_root 'test ! -e /etc/faber/setup.json' || fail "setup record left behind"
in_root 'docker image inspect faber-runner:local >/dev/null' || fail "uninstall removed the runner image"

step "ok"
