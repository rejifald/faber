# faber on a Linux host

What a Linux host runs today, how to set one up, and what it does not do yet.
Linux support is in progress (tracker rejifald/faber#198): a Linux host runs
Docker jobs, but without the isolation a Mac gives them. Read
[What it does not do](#what-it-does-not-do) before you point real repositories at
one.

## What it runs

- **The daemon, as `_faber`, under a systemd system unit.** `sudo faber setup`
  creates the role accounts (`_faber`, `_faber_vm`) and the operator group
  (`_faber_operator`), the SYSTEM directories (`/etc/faber`, `/var/lib/faber`,
  `/var/log/faber`, `/var/cache/faber`), a root-owned CLI at
  `/usr/local/bin/faber`, the daemon's own copy at `/var/lib/faber/bin/faber`,
  and `/etc/systemd/system/faber.service`, rendered from
  [`deploy/faber.service`](../deploy/faber.service). It starts at boot with
  nobody logged in ([ADR-0025](../docs/adrs/0025-faber-runs-as-its-own-accounts.md)).
- **Docker jobs, on the host's own Docker Engine.** Each job's runner is a fresh
  container on the host's `dockerd`, removed when the job ends. Profiles use
  `backend = "docker"`; the starter config has one, `linux-docker`, with
  `dind = false`.
- **The operator's tools without sudo.** Once you have logged in again after
  setup, your membership of `_faber_operator` lets `faber status`, `faber
  dashboard` and the control socket (`/var/lib/faber/control.sock`) answer you,
  and lets you read the config, the logs and the audit trail.
- **The GitHub token, in `/etc/faber/credentials`,** readable by `_faber` alone
  ([ADR-0027](../docs/adrs/0027-github-access-is-an-explicit-fine-grained-grant.md)).

## What it does not do

- **No VM, so job containers share the host's kernel.** On a Mac every job runs
  inside a Linux VM that faber owns, behind a network wall
  ([ADR-0026](../docs/adrs/0026-job-code-runs-only-inside-vms-faber-owns.md)). On Linux
  there is no VM yet: a job's container runs on the host's kernel, and a kernel
  or container-runtime escape reaches the host itself.
- **No network wall.** Nothing limits what a job can reach on your LAN, tailnet or
  the host's own ports beyond what Docker's default bridge does. `faber grant`
  opens holes in a wall, so it changes nothing here.
- **`_faber` is root-equivalent.** Setup adds `_faber` to group `docker`, and
  access to the Docker socket is root on the host. A compromise of the daemon is
  a compromise of the machine. Setup's plan says so before it asks.
- **No macOS jobs.** A `backend = "macos-vm"` profile needs the macOS VM runtime.
- **No release binary, so no automatic updates.** Releases ship macOS assets
  only (`.github/workflows/release.yml`). Build faber from source, and to update,
  build again and run `sudo faber setup` from the new binary.
- **The token is a file, not a systemd credential** (rejifald/faber#17).
- **`_faber_vm` and `/var/lib/faber-vm` exist but are unused.** Setup creates
  them on every OS; on Linux they wait for a VM runtime.

The VM runtime and the wall are the next slice of #198, and need their own ADR.
Until then, give a Linux host only private repositories whose authors you would
trust with root on that machine. faber refuses public repositories unless
`[gate] allow_public_repos` is on; leave it off here.

## Requirements

- x86_64 (amd64) or arm64 Linux with systemd. Debian 13 is what the end-to-end
  check runs on.
- Docker Engine: Debian's `docker.io` and `docker-cli` packages, or Docker CE.
  On Debian 13 the `docker` command is in `docker-cli`, which `docker.io` only
  recommends: install it explicitly if you install without recommends.
- Rust and Node to build faber (`deploy/install.sh` runs `npm ci` in `ui/` and
  `cargo build --release`), or a binary built elsewhere for this architecture.

## Setting one up

```sh
./deploy/install.sh                          # build, then hand off to sudo faber setup
FABER_BIN=/path/to/faber ./deploy/install.sh # or use a binary built elsewhere
```

`install.sh` hands off to `sudo faber setup`, which prints its plan and asks
before it changes anything. Then log out and in again, so your membership of
`_faber_operator` takes effect, and check the daemon:

```sh
systemctl status faber
faber status
```

It waits in standby until it has a GitHub token:

```sh
faber auth link       # prints the token page, with the permissions faber needs
sudo faber auth set   # paste the token; it is checked with GitHub, then stored
```

Build the runner image the starter profile names. It builds for the host's
architecture, with BuildKit or with the legacy builder:

```sh
sudo docker build -t faber-runner:local docker/runner
```

To remove faber, run `sudo faber uninstall`. It removes the service, the
accounts and faber's files, and keeps the images you built.

## How this is checked

[`scripts/linux-host-e2e.sh`](../scripts/linux-host-e2e.sh) runs on every pull
request, in CI's `linux-host` job. It boots a clean Debian 13 system with
systemd and Docker in a throwaway privileged container, then runs
`deploy/install.sh`, `sudo faber setup --yes`, and checks the accounts, the
directories, the unit, `faber status` answering the operator, `faber
check-config` on the starter config, `faber auth link`, `auth set` refusing a
malformed token, the runner image building for the host, a re-run of setup, and
`sudo faber uninstall --yes`.

It does not store a real token or run a job: both need GitHub and a private
repository, which CI does not have. Running one job end to end is an operator
check on a real host.
