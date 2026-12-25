---
title: Maintenance actions and tracked root commands
type: spec
status: draft
date: 2026-12-14
owner: rejifald
decided-by: ADR-0072
checked-at: 66dcb19
---

# Maintenance actions and tracked root commands

What [ADR-0072](../adrs/0072-maintenance-is-a-button-where-the-operator-suffices-and-a-tracked-command-where-root-is-needed.md)
asks to be built. The ADR says why; this says what each part does and how it is tested.
Statements about existing code were checked at commit `66dcb19`.

## Scope

In:

1. Three operator routes and their buttons: restart faber, restart the Linux VM, cancel a
   drain the operator started.
2. Tracked root commands: a request id the daemon mints, a `--request` flag on root
   commands, the report the root CLI sends back, and the rows the dashboard shows.
3. Moving every root command a UI hands out to the daemon, so that each one is a row.

Out:

- a privileged helper, Touch ID and Apple signing, all rejected in ADR-0072;
- a native Windows port (ADR-0012). A Windows machine runs faber's Linux build in a Hyper-V
  VM (rejifald/faber#198), and gets the Linux behaviour;
- any change to what counts as widening, since ADR-0028's list stands;
- tracking `uninstall` (ADR-0072 §2).

## 1. Operator routes

All three are mutating routes on the control socket and the dashboard session, with the
caller rules `POST /api/drain` has today. None checks `WIDENING_NEEDS`. Each leaves an audit
line naming the caller. Their buttons are in Maintenance (ADR-0054). Overview's alarm cards
offer one only where the alarm names it as the fix.

### 1.1 Restart faber: `POST /api/restart`

- **Preflight**, the one the shutdown path runs (`src/main.rs`, before its
  `begin_drain(Drain::Stop)`):
  - when `orch.adoptable()` holds, the route records the clean-exit breadcrumb the updater
    writes (`note_clean_exit`), so that the restart does not count against update probation,
    replies `202`, and exits with status 0 once the reply is sent;
  - when the jobs are not adoptable, it replies `202` with `restart: waiting`, stops claiming,
    and exits once nothing is in flight. `POST /api/restart/cancel` lifts that while it waits.
- **Refusals:**
  - `409` while the updater holds `Drain::Update`. The updater will restart the daemon itself.
  - `409` when no service manager will start the daemon again. A foreground `faber run` has
    none, and today the daemon cannot tell. The build adds the check: `XPC_SERVICE_NAME` under
    launchd, `INVOCATION_ID` under systemd, or an equivalent the service definition sets.
- **The service manager** respawns the exit: `KeepAlive` in
  `deploy/io.github.rejifald.faber.plist`, `Restart=always` in `deploy/faber.service`.
- **UI:**
  - Maintenance gains *Restart faber*. `/api/state` says whether the jobs are adoptable, so
    the button can say "jobs in flight carry on" or "waits for N jobs" before it is clicked.
  - The Settings view's "Restart to apply" notice (`ui/src/screens/Settings.tsx`) gains the
    same button when its keys need a daemon restart. Its copy "Running jobs finish first"
    becomes accurate for both cases.

### 1.2 Restart the Linux VM: `POST /api/engine/restart`

It generalizes the grow path of ADR-0061 (`POST /api/engine/grow`), which already holds
Docker admission through the limiter's `grow_hold`, waits for Docker jobs, and restarts the
VM.

- **Steps:**
  1. Refuse with `409` while free space is below ADR-0024's admission floor
     (`disk_admission_floor_gib`). Revival waits there too, with the same sentence.
  2. Hold Docker admission with a flag of its own, beside `grow_hold`. The operator's hold
     (`POST /api/hold`) is a single slot holding one reason, so the restart must not use it.
     An operator hold in place stays in place, and the restart neither sets nor clears it.
  3. Wait until no Docker job is in flight. macOS jobs are not affected.
  4. Stop the `linux-engine` claim through the supervisor, as `faber engine stop` does
     (`src/vm/engine.rs`), and wait for `stopped`.
  5. Let the engine driver start the VM again. Then wait for a healthy probe and lift the
     flag.
- **One restart at a time.** It shares its machinery with a pending grow. When a grow is
  pending, the restart applies it, and the reply says so.
- **Progress** is a field of `/api/state`: `engine_restart` is one of
  - `waiting`, with the number of Docker jobs left;
  - `stopping`;
  - `starting`;
  - `null`, when no restart is under way.
- `POST /api/engine/restart/cancel` lifts the flag while the restart is still `waiting`. Once
  the stop has been sent, it cannot be cancelled.
- Absent where the engine is not in a faber VM. Today that is every Linux host, which runs
  Docker on the host's own daemon until rejifald/faber#198's VM runtime lands. There the
  route replies `404`, and Maintenance does not show the action.
- **UI:**
  - Maintenance gains *Restart Linux VM*, with one confirmation that says how many Docker jobs
    it will wait for.
  - The Settings notice offers it when the pending keys include `linux_vm.memory_mib` or
    `linux_vm.cpus` (`is_linux_vm_size_key`, `src/settings.rs`). A daemon restart does not
    apply those two.

### 1.3 Cancel a drain: `POST /api/drain/cancel`

- `Drain` (`src/reconcile.rs`) gains a holder, `Drain::Operator`. `POST /api/drain` takes it
  for an operator caller or a session. A root caller still takes `Drain::Stop`; setup drains
  that way (`src/setup/apply.rs` through `src/drain.rs`). The shutdown path keeps
  `Drain::Stop`, and the updater keeps `Drain::Update`.
- The route lifts `Drain::Operator` only. Lifting nothing is a no-op, not an error.
- The state view says who holds the drain, so Maintenance offers *Cancel drain* only when the
  operator's drain is the one held. While a root drain is held, Maintenance says that setup
  or an upgrade is under way, and offers nothing.
- ADR-0054 called Drain the action that "stands the host down until faber restarts". That
  stays true for root's drain and is amended for the operator's.

## 2. Tracked root commands

### 2.1 Which commands

| Command | Reaches the daemon today | Report goes |
|---|---|---|
| `sudo faber config set\|unset\|apply` | yes, control socket, to change config | over the socket |
| `sudo faber repo-hold clear` | yes, to change a hold | over the socket |
| `sudo faber auth set` | read-only: reads state and waits for the new token to be picked up (`src/auth.rs`) | over the socket |
| `sudo faber grant add\|remove\|dns\|apply` | no: edits `/etc/faber` itself and audits a `grant` line | over the socket |
| `sudo faber upgrade-cli` | no | over the socket |
| `sudo faber setup` | drains it, then stops it | report file (2.5) |

These places build root commands themselves today, and each moves to minting a row:

- the popover's attention rows (`ui/src/popover/attention.ts`);
- Maintenance (`ui/src/dashboard/maintenance.ts`);
- the settings hints (`src/settings.rs`);
- refused widenings (`sudo_command`, `src/control.rs`).

A hint that is not a root command stays as it is: a `launchctl` step the operator runs in
their own session, for example.

### 2.2 Minting: `POST /api/commands`

- An operator caller or a session asks for a command by kind and arguments, never by shell
  text: `{"kind": "grant_remove", "args": {…}}`, or `{"kind": "config", "widening": …}` for a
  refused settings save. The daemon builds the argv, quoting as `sudo_command` does.
- It stores `{id, kind, argv, purpose, created, expires}`. The id is `r-` and 6 random hex
  digits, unique among live rows. A row expires after 24 hours. Rows live in the daemon's
  state directory, so a restart keeps them.
- It replies with the row, whose `command` field is the text to copy.
- `/api/state` gains `commands`: the live rows and the last 20 finished ones.

### 2.3 Running: `--request`

- Every command in 2.1 accepts `--request <id>`. The flag changes nothing about what the
  command does, and it is read only to fill in the report.
- The flag never makes a command fail. An unknown or expired id, or a daemon that cannot be
  reached, prints one line, and the command does its work anyway.

### 2.4 Reporting: `POST /api/commands/report`

- The root CLI sends it when the command ends:
  - `id`, absent for a command run without `--request`;
  - `argv`;
  - `sudo_uid`;
  - `exit`;
  - `summary`, the command's own one-line result (ADR-0050).
- Only a root caller on the control socket may send it (`class_for_uid` gives `Present`).
  Any other caller gets `403`, and the attempt is audited. That is what keeps a row from being
  marked *ran* by anything but root.
- The row's verdict is one of:
  - *ran*: exit 0, and the argv equals the prepared one;
  - *failed*: a non-zero exit, with the summary;
  - *ran something else*: the argv differs, and both are kept and shown;
  - *ad-hoc*: no id, so the report becomes a new row, in history only.
- `config apply <file>` prepares a placeholder argv (`sudo_command`). So it is compared by the
  widenings the daemon applied against the widenings the row was minted for, not by argv.
- Each report is one `command` audit line (`src/audit.rs` gains the kind) with the request id.
  `control` keeps meaning a trust-widening change, and `grant` keeps its own line.

### 2.5 When the daemon is down: the report file

- `setup` writes its report as one JSON file into a reports directory that root owns,
  mode `0755`, that `_faber` can read and not write, and that `uninstall` leaves alone:
  - on macOS, `/var/db/faber/reports/`, whose parent is root's `0755`
    (`src/platform/layout.rs`);
  - on Linux, a path the layout names in the build, outside `_faber`'s `/var/lib/faber`.
- Each file is root's, `0644`, and written atomically. Setup creates nothing in a directory
  `_faber` owns.
- At boot the daemon reads the reports it has not seen, applies them as in 2.4, and records
  which files it has read, so each is applied once. It cannot delete them, so setup prunes
  files older than 30 days.

### 2.6 What the dashboard shows

- **Overview** carries each *waiting* row as an attention item (ADR-0054 §3).
- **Maintenance** holds the rows in full:
  - the command in a copyable block, with what it is for, who asked and when, and when it
    expires;
  - a *waiting* row first.
- **Activity** lists finished rows. *Ran something else* shows the two argvs one above the
  other.
- **Settings** keeps each refused widening as a read-only field with its command, now minted
  as a row.
- The CLI-copy gap (`cli_copy` in `/api/state`, from `src/upgrade_cli.rs`) offers its
  `sudo faber upgrade-cli` as a row.

## 3. ADR-0028 and ADR-0027 text in code

Phase 2 is withdrawn. These places promise Touch ID and are rewritten to cite ADR-0072:

- the module doc of `src/control.rs`;
- the comment at `WIDENING_NEEDS`;
- the one near the settings refusal text in `src/control.rs`.

`Present` stays "a root caller".

## 4. Acceptance criteria

Each line names the test that proves it.

1. When adoptable, `POST /api/restart` records a clean exit, replies 202 and exits 0. Unit
   test, with the exit behind a seam.
2. When not adoptable, it stops claiming and exits only once nothing is in flight, and
   `/api/restart/cancel` undoes the wait. Unit test.
3. `POST /api/restart` replies 409 while `Drain::Update` is held, and 409 with no service
   manager. Unit tests.
4. `POST /api/engine/restart` below the admission floor replies 409 and holds nothing. Unit
   test.
5. An engine restart holds Docker admission, waits for in-flight Docker jobs, and stops and
   restarts the claim. An operator hold set before it is still set after. Test against a fake
   supervisor that implements `docs/vm-supervisor-protocol.md`.
6. `POST /api/drain` from an operator caller holds `Drain::Operator`, and from root holds
   `Drain::Stop`. `/api/drain/cancel` lifts only `Drain::Operator`. Unit tests on the
   orchestrator and the route.
7. `POST /api/commands` builds the argv from a kind and never takes shell text. Hostile
   argument values come out quoted as `sudo_command` quotes them. Unit test.
8. `POST /api/commands/report` from the operator's uid is refused with 403 and audited. From
   uid 0 it updates the row. Unit test with the peer uid injected.
9. Each verdict (*ran*, *failed*, *ran something else*, *ad-hoc*, and the `config apply`
   comparison) is reached. Table test.
10. A report file in a temporary reports directory is applied once across two boots. Unit
    test.
11. A root command given an unknown `--request` id, or with the daemon unreachable, still does
    its work and exits as it would without the flag. CLI test.
12. The popover, Maintenance and Settings hand out minted commands only. A UI test fails on a
    hard-coded `sudo faber` string in `ui/src` outside stories and tests.
13. A *waiting* row shows with a copy button and turns *ran* after a report. A story, plus a
    dashboard test in `ui/scripts`.

## 5. Verification notes

- The report directory, the uid checks and the service-manager check have Linux branches. A
  macOS run does not compile them (AGENTS.md). The PR is verified on CI's Linux leg or in the
  documented container.
- The UI changes are reviewed against `docs/design/guidelines.md` before merge.
- Prepared commands and reports are local state, and nothing here exports them.
