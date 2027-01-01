---
title: Maintenance is a button where the operator suffices, and a tracked command where root is needed
type: adr
status: accepted
date: 2026-12-14
owner: rejifald
---

# ADR-0072: Maintenance is a button where the operator suffices, and a tracked command where root is needed

## Status

accepted (2026-12-25). Proposed on 2026-12-14 from the owner's decisions of that day, recorded
before any code; the owner accepted it on 2026-12-25. The build is specified in
[`docs/specs/maintenance-actions.md`](../specs/maintenance-actions.md). Nothing is built yet.

- **Amends [ADR-0028](0028-the-control-api-knows-its-caller.md).** Its phase 2, Touch ID or
  the password through the tray for trust-widening changes, is withdrawn. Those changes keep
  needing `sudo`, and the command the dashboard hands out for them becomes a tracked one
  (decision 2). `WIDENING_NEEDS` stays `Present`, and a root caller stays the only `Present`
  caller. [ADR-0027](0027-github-access-is-an-explicit-fine-grained-grant.md)'s "the tray
  app can do the same with Touch ID" goes with it.
- **Amends [ADR-0054](0054-the-dashboard-is-views-in-a-sidebar.md).** Drain is no longer
  one-way when the operator started it (decision 1), and Maintenance gains the new actions.
- [ADR-0025](0025-faber-runs-as-its-own-accounts.md) and
  [ADR-0034](0034-the-app-and-the-cli-copy-follow-the-daemon-each-under-its-own-account.md)
  are unchanged: root still runs only commands a person starts, plus the one standing root
  process ADR-0034 names, `faber wall-daemon`.

## Context

Routine upkeep of a faber host is spread over the CLI: restarting the daemon after a
settings change (`sudo launchctl kickstart -k system/io.github.rejifald.faber`), restarting
the Linux VM (`faber engine stop`, run as `_faber`), promoting root's CLI copy
(`sudo faber upgrade-cli`), changing the wall (`sudo faber grant …`), widening the config
(`sudo faber config …`), and re-running setup. The operator wants each of these to be one
click in the UI, confirmed as administrator, or a command ready to paste.

Read against the code, these tasks fall into two groups, and only one of them needs root:

- **The operator's account, or `_faber`, is enough.**
  - Installing a release: the daemon installs verified releases itself, as `_faber`, and
    exits so that the service manager starts the new binary (`src/update.rs`). It waits for
    the host to go idle, and drains only when asked to install now. `POST /api/update/apply`
    does that, and Maintenance and the app already offer it.
  - Restarting the daemon: the service manager respawns any exit (`KeepAlive` on macOS,
    `Restart=always` on Linux), and ADR-0011 adopts the jobs in flight when the host is
    adoptable. Nothing offers a restart on request.
  - Restarting the Linux VM (macOS): `faber engine stop` asks the VM supervisor to stop the
    `linux-engine` claim, which only `_faber` may do, and the engine driver starts it again.
    `POST /api/engine/grow` (ADR-0061) already holds Docker admission, waits for Docker jobs
    and restarts the VM, but only to apply a pending disk grow. Nothing offers a plain
    restart.
  - Resource settings save from the Settings view as the operator. The autolimiter's knobs
    apply live. The rest apply at a daemon restart, except `linux_vm.memory_mib` and
    `linux_vm.cpus`, which a running VM takes only when it next starts (`src/settings.rs`).
    The view says "Restart to apply" and offers no way to do either.
- **Root is needed.**
  - `upgrade-cli`, `grant add|remove|dns|apply`, `auth set`, `setup` (a local build, a
    runner-image tar, a repair) and `uninstall`.
  - Every trust-widening config change (ADR-0028): the daemon makes the change, but only
    for a root caller on the control socket.

Two ways to put the root group behind a button were weighed and rejected (see
*Alternatives considered*). Both need a second standing root process that takes requests
from the operator's account. And Touch ID only proves that someone is present: it does not
stop a reflexive tap on a prompt that a process in the operator's account raised.

## Decision

### 1. What the operator's account can do is a button

The daemon gains three control routes, each an ordinary operator call like pause and drain,
with no presence check. ADR-0028 already rejected "presence for every change": it turns
routine operations into prompts and teaches the operator to approve them without reading.
The buttons live in Maintenance (ADR-0054), and the Settings view's "Restart to apply" notice
offers the one restart its keys need.

- **Restart faber.** The daemon runs the same preflight as a shutdown: when its jobs are
  adoptable (ADR-0011) it records a clean exit and exits, and the service manager starts it
  again. When they are not, the restart waits for them to finish, and the button says so
  before it is clicked.
- **Restart the Linux VM** (macOS). It generalizes the grow path of ADR-0061: a Docker
  admission hold of its own, a wait for the Docker jobs in flight, then a stop of
  `linux-engine` through the supervisor, which the engine driver starts again. macOS jobs
  carry on. It refuses below ADR-0024's admission floor (`disk_admission_floor_gib`), as
  revival does. A VM booted onto a full disk is worse than one left down.
- **Cancel a drain the operator started.** A drain from the operator's account or a dashboard
  session gets a holder of its own, which the new route lifts. A drain held by root (setup,
  and every other command that drains through the control socket as root), by the shutdown
  path or by the updater is never lifted by it. A dashboard click must not resume claiming
  while setup is about to stop the service.

A caller that can reach these routes can already pause, drain and install a staged release.
The worst a hostile process in the operator's account gains is one more way to interrupt
service, which it had.

### 2. What needs root is a command the operator runs, and faber tracks it

Every place a UI needs a root step, it shows the exact command with a copy button, as the
Settings view already does for a refused widening. The command now comes from the daemon and
carries a **request id**:

```sh
sudo faber grant remove --profile linux-docker --to 192.0.2.5/32 --port 5432/tcp --request r-7f3a2c
```

- **The daemon mints the id** when a UI asks for a command by kind and arguments, never by
  shell text. It keeps the argv it built, what it is for, and an expiry. The dashboard lists
  the row as *waiting for you*. Commands the UIs build themselves today (in the popover, in
  Maintenance, and in the settings hints) move to the daemon, so that every handed-out
  command is a row.
- **The root CLI reports back.** A root command reports its argv, the account that ran
  `sudo`, and its outcome to the daemon over the control socket. Its socket peer is root, so
  the report is `Present`, the same test a widening passes. The row becomes *ran*, *failed*
  or *ran something else*. *Ran something else* means the argv differs from the prepared one,
  and both are shown.
- **When the daemon is not there to hear it.** `setup` stops the daemon. It writes its report
  into a directory root owns and `_faber` can read but not write, and the daemon takes it in
  at its next boot. The report creates nothing in a directory `_faber` owns.
- **A root command run without `--request` reports too,** as an *ad-hoc* row, so the history
  is complete whether or not the command came from a UI.
- **The id authorizes nothing.** It is a correlation key, not a credential. Only a root
  caller can mark a row *ran*, and the daemon takes no action because a row was reported. A
  process in the operator's account can mint ids, which gets it a row in a list.
- **The audit log keeps the record,** as a `command` line of its own in `audit.jsonl` with the
  request id. `control` keeps meaning a trust-widening change, and `grant` keeps its own line.
- **`uninstall` is not tracked.** It removes the daemon and its dashboard, so there is no
  row left to show. It keeps its current audit behaviour.

It records; it does not enforce. A command never run stays *waiting* until it expires, and a
command run on another host is invisible to this one.

### 3. Platforms

The tracked commands are the same on Linux, which runs the same `sudo faber …`, and on a
Windows machine, which hosts faber's Linux build in a Hyper-V Linux VM
(rejifald/faber#198), so its commands run inside that VM. The report directory is named by
each platform's layout. Restarting the Linux VM applies where faber runs the Docker engine
in a VM of its own: macOS today, and Linux hosts once #198's VM runtime lands. Until then a
Linux host has no engine VM to restart, and the action is absent there. A native Windows
port stays unimplemented (ADR-0012).

## Consequences

- One click covers the routine path: install the staged release, restart after a settings
  change, restart the VM after a size change or when it wedges, cancel a drain the operator
  started. None of it asks for a password.
- Root steps stay one paste, and the dashboard shows whether each was run, by whom, and
  whether it was the command that was prepared.
- No new root process, no Apple signing work, and no change to who `Present` is.
- ADR-0028's phase 2 is withdrawn. The widening fields stay read-only in Settings, each with
  its tracked command. The comments in `src/control.rs` that promise Touch ID are rewritten.
- A local build, a repair or an uninstall still needs a terminal. That is ADR-0025's rule,
  kept on purpose.
- Prepared commands and reports are local state, and nothing exports them.

## Alternatives considered

**A privileged helper with Touch ID.** A small root LaunchDaemon that takes a closed list of
verbs from the operator's app and asks Authorization Services for Touch ID. The owner first
chose it, limited to redeploying the newest matured release, kickstart, and the narrowing
grant verbs. It was rejected once the code showed that redeploy, kickstart and the VM restart
need no root at all, which left only `upgrade-cli`, `grant remove` and `grant dns --default`.
For those three it would cost:

- a second standing root process;
- a parser running as root that any process in the operator's account can reach, where a
  parsing bug would be a local root escalation with no prompt;
- Developer ID signing and notarization in `release.yml`, so the helper can check its caller;
- a helper that the release channel must update.

**ADR-0028's phase 2.** Touch ID for trust-widening changes, through the tray. Rejected by the
owner's rule that whatever widens trust is a command the operator runs, not a tap. The daemon
cannot check a Touch ID verdict itself, because it runs as `_faber` with no login session. So
the check would rest on a root helper too, or on the app's word.

**An admin-password prompt from the app** (`osascript … with administrator privileges`). It
runs a shell command as root on behalf of an operator process. The arguments come from the
app, not from what the operator read, and ADR-0025 keeps root to commands a person starts.

**No tracking.** `config` already leaves `control` lines and `grant` leaves `grant` lines. But
no UI reads them, and `upgrade-cli` and `setup` leave nothing a UI can match to the step it
handed out. So a step that was handed out could not be told apart from one never run.
