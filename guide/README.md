# faber guide

Everything a person running faber needs, in reading order. Pages for people changing
faber's own code (decision records, design, the VM protocols) are in
[`../docs/`](../docs/README.md).

## Start here

1. [`../README.md`](../README.md): what faber is, and whether it suits you.
2. [`install.md`](install.md): from nothing to a first job, with a check after each
   step. Its last section is the brief for an AI agent helping someone install faber.
3. [`operating.md`](operating.md): living with faber. The trust boundary, the runner
   image, configuration, updating, and what to do when something goes wrong.
4. [`linux-host.md`](linux-host.md): faber on a Linux machine. What it runs today, what
   it does not, and how to set one up.

## Writing workflows

- [`workflows.md`](workflows.md): what a workflow can ask of faber, what a job must not
  assume, and where to read how long a job waited and ran.
- [`../agents/`](../agents/README.md): two experts for an AI coding agent. One moves a
  repository's workflows onto faber, the other reviews workflows that already run there.

## Turning features on

- [`mirrors.md`](mirrors.md): the download mirror, a local cache that answers Git LFS
  and npm downloads.
- [`git-mirror.md`](git-mirror.md): the git mirror, a copy of each repository's history
  that makes checkouts cheap.
- [`autolimiter.md`](autolimiter.md): how faber decides how many jobs fit at once, and
  why a job waits.

## Updating and removing

- [`operating.md`](operating.md#updating): how a Mac gets new releases.
- [`manual-update.md`](manual-update.md): updating a Mac by hand, from source.

## Scripts

These sit at the root of the repository; all but `install.sh` need a checkout of it.
Each shows what it will do and asks before it changes anything.

| Script | What it does |
|---|---|
| [`../install.sh`](../install.sh) | Installs the newest release that has been out for a day: downloads it, verifies it and runs setup. The automated form of [`install.md`](install.md#or-let-the-script-do-both-steps)'s steps 1 and 2, and it needs no checkout |
| [`../update.sh`](../update.sh) | Updates a set-up Mac to a source build of `main` ([`manual-update.md`](manual-update.md)) |
| [`../uninstall.sh`](../uninstall.sh) | Removes faber, keeping your runner image (`sudo faber uninstall` does the same without a checkout) |

The service templates and release tooling behind them are in
[`../deploy/`](../deploy/README.md).
