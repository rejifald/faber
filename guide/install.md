# Installing faber

This guide takes a Mac from nothing to its first CI job on faber. It is written for two
readers:

- **You, setting faber up yourself.** No CI background needed: every term is explained
  the first time it matters, and each step ends with a check that tells you it worked.
- **An AI agent helping you install it.** [For AI agents](#for-ai-agents) at the end
  says which steps an agent may run and which only you can do.

The [README](../README.md) says what faber is and whether it suits you. Once faber runs,
[operating.md](operating.md) is the guide for living with it.

## Words used here

- **Job:** one entry under `jobs:` in a GitHub Actions workflow file
  (`.github/workflows/*.yml`), such as `test` or `build`.
- **Runner:** the computer a job runs on. GitHub lends you one (`ubuntu-latest`), or
  you bring your own, which is called *self-hosted*. faber starts a fresh self-hosted
  runner for each job and deletes it when the job ends.
- **Runner image:** the snapshot of an operating system and tools that each runner
  starts from. You build it once and add what your jobs need.
- **Labels:** the words in a job's `runs-on`. A job that asks for `[faber, docker]` goes
  to a faber Mac; `ubuntu-latest` goes to GitHub.
- **The daemon:** faber's background service. It runs under its own hidden accounts,
  not yours, and starts when the Mac starts.
- **Operator:** the person who runs faber on a Mac. Here, that's you.

## Before you start

| You need | Check it with | Expect |
|---|---|---|
| A Mac with Apple silicon | `uname -m` | `arm64` |
| macOS 15 or later | `sw_vers -productVersion` | `15` or higher |
| An admin account on that Mac, once, for setup | `sudo -v` | asks for your password, then no error |
| The [GitHub CLI](https://cli.github.com), signed in | `gh auth status` | `Logged in to github.com` |
| A private GitHub repository with an Actions workflow | `gh repo view owner/demo --json visibility -q .visibility` | `PRIVATE` |
| Docker on the Mac, only to build the runner image in step 4 | `docker version` | a client and a server version |

This guide is for a Mac. On a Linux machine, follow [linux-host.md](linux-host.md)
instead: a Linux host runs Docker jobs, but without the VM and network wall described
here.

Also plan for:

- **Memory.** Linux jobs run inside a Linux virtual machine that faber manages. It takes
  16 GiB of memory and 6 cores unless you size it under `[linux_vm]` in the config, and
  on top of that comes what you tell faber to leave for yourself (`keep_memory_gib`).
- **Disk.** Images, caches and the VM's disk grow with use. faber stops starting jobs
  when free space runs low, rather than filling the disk
  ([ADR-0024](../docs/adrs/0024-a-full-disk-stops-admission-not-docker.md)).
- **Public repositories.** faber refuses them by default, because anyone can open a pull
  request against one. GitHub's own runners are free for public repositories, so keep
  those there.

## 1. Download and verify faber

Every faber release carries ready-built binaries and a signature from GitHub that proves
they were built from this repository by its release workflow. Download the latest one
into a folder of its own:

```bash
mkdir -p ~/faber-release && cd ~/faber-release
```

```bash
gh release download --repo rejifald/faber --pattern '*' --clobber
```

Check that GitHub signed the checksum list, and that every file matches it:

```bash
gh attestation verify SHA256SUMS --repo rejifald/faber \
  --bundle SHA256SUMS.sigstore.json \
  --signer-workflow rejifald/faber/.github/workflows/release.yml \
  --source-ref refs/heads/main \
  --deny-self-hosted-runners
```

```bash
shasum -a 256 -c SHA256SUMS
```

**Check:** the first command ends with `Verification succeeded!`, and the second prints
`OK` for every file. If either fails, stop: do not run anything you downloaded.

Then make the binaries runnable, and ask faber whether this Mac can run its VMs (this
needs no `sudo` and changes nothing):

```bash
chmod +x faber-*aarch64-apple-darwin
```

```bash
./faber-aarch64-apple-darwin setup --check-vm-runtime
```

**Check:** it exits without an error. If it names something missing, fix that first.

Download with `gh`, as above, rather than a browser: macOS quarantines files a browser
downloads, and then refuses to open them.

## 2. Set faber up

```bash
sudo ./faber-aarch64-apple-darwin setup
```

Setup first prints its plan, every step it will take, and changes nothing until you
confirm. It creates faber's hidden accounts, installs the background service, puts the
`faber` command in `/usr/local/bin`, installs the VM launcher and the menu-bar app from
the same folder, and writes a starter config. It also asks once whether this Mac should
install new faber releases on its own; you can change that later
([operating.md](operating.md#updating)).

Setup downloads a Debian cloud image and builds faber's Linux VM from it, so the first
run takes a while.

**Check:**

```bash
faber status
```

It answers, says the daemon is in `standby`, and its `token` line says there is no
token yet. That is expected: step 3 gives it one. [deploy/README.md](../deploy/README.md) lists everything setup changed and every
flag it takes.

### Or let the script do both steps

[`install.sh`](../install.sh) is the automated form of steps 1 and 2. Run it from
Terminal.app, as yourself:

```bash
curl -fsSL https://raw.githubusercontent.com/rejifald/faber/main/install.sh | bash
```

It makes every check above and stops at the first that fails. It also:

- takes the highest version that has been out for at least 24 hours, the wait a Mac
  that follows releases keeps too, so a release published today is not picked yet
- checks the numeric ID of the repository that built the release, and that it was built
  from the commit its tag points to
- checks that the binaries report that version and commit, and that they accept updates
  only from this repository's releases
- copies the files into a directory only root can write, checks the copies there, and
  runs setup from them, so what root runs is what was verified

It downloads with `gh`, installs no other tool, and builds nothing. If it cannot verify
a release, it installs nothing and says what to do. Setup then asks as in step 2. Without
a terminal to ask on, the script stops after the checks and prints the command to finish
with. `--daemon-only` leaves out the menu-bar app:

```bash
curl -fsSL https://raw.githubusercontent.com/rejifald/faber/main/install.sh | bash -s -- --daemon-only
```

The script itself is the one part nothing verifies: piped from `main`, it is only as
trustworthy as `main` is at that moment. Read it first, or type the commands of steps 1
and 2 yourself.

## 3. Connect faber to GitHub

faber needs a GitHub token that reaches only the repositories you pick, with only the
permissions it uses
([ADR-0027](../docs/adrs/0027-github-access-is-an-explicit-fine-grained-grant.md)).

```bash
faber auth link
```

This prints a link to GitHub's token page with the permissions already filled in. Open
it in your browser, choose the repositories this Mac should run jobs for, and create the
token. Then hand it to faber:

```bash
sudo faber auth set
```

Paste the token at the hidden prompt. faber checks it with GitHub, lists the
repositories it reaches, and waits for the daemon to pick it up.

**Check:** `faber status` shows the token on its `token` line, with its expiry, and no
longer says `standby`.

The token expires (90 days unless you passed `--days`), and faber warns you 14 days
ahead. Renewing is the same two commands.

## 4. Give faber a runner image

Each Linux job runs in a fresh container started from your runner image. faber ships a
recipe that works out of the box, in `docker/runner`. Build it on the Mac and hand it to
faber's Linux VM:

```bash
gh repo clone rejifald/faber ~/faber-src -- --depth 1
```

```bash
docker build -t faber-runner:local ~/faber-src/docker/runner
```

```bash
docker save faber-runner:local -o ~/faber-runner.tar
```

```bash
sudo faber setup --runner-image-tar ~/faber-runner.tar
```

The image stays on your Mac: it is never pushed to a registry, and faber never deletes
it. Later, add what your jobs need (a browser, a JDK, Python) to the Dockerfile, then
repeat these steps. [operating.md](operating.md#the-runner-image) says what an image
must do.

**Check:** `faber status` no longer says `runner image: missing`. Until the image is
there, jobs sent to faber wait instead of failing, and the dashboard says why.

## 5. Send a repository's jobs to faber

First opt the repository in by giving it the `faber` topic:

```bash
gh repo edit owner/demo --add-topic faber
```

faber runs jobs only for repositories that carry the topic **and** that the token
reaches.

Then, in that repository's workflow, change `runs-on` for each job you want on faber:

```yaml
jobs:
  test:
    runs-on: ${{ github.actor != 'dependabot[bot]' && (contains(fromJSON('["push","workflow_dispatch","schedule","merge_group"]'), github.event_name) || (github.event_name == 'pull_request' && !github.event.pull_request.head.repo.fork && contains(fromJSON('["your-login"]'), github.event.pull_request.user.login))) && fromJSON('["faber","docker"]') || 'ubuntu-latest' }}
    steps:
      - uses: actions/checkout@v4
      - run: npm ci && npm test
```

Replace `your-login` with the GitHub usernames whose pull requests you trust, for
example `["alice","bob"]`.

Read as a sentence: *pushes, manual runs, scheduled runs, merge-queue runs and pull
requests from people you listed go to faber; everything else, including pull requests
from forks and strangers and Dependabot, stays on GitHub's runners.* Those are the
events faber accepts by default, so a job routed here is never one faber would refuse.
faber checks every job again on its side ([operating.md](operating.md#the-trusted-code-boundary)).

## 6. Run your first job

Commit the workflow change and push it. Then open the dashboard:

```bash
faber dashboard
```

**Check:** the job shows up within about 20 seconds, runs, and its log appears on GitHub
as usual.

If it does not show up, see the next section.

## When something goes wrong

Start with `faber dashboard`, which says why each waiting job waits, and `faber status`,
which lists what ran and what failed in the last 24 hours.

| What you see | Likely cause | What to do |
|---|---|---|
| The job stays queued on GitHub, and faber shows nothing | the repository lacks the `faber` topic, or the token doesn't reach it | the dashboard flags a repo with one but not the other; add the missing one |
| faber shows the job waiting | no runner image yet, or no room on the Mac | the dashboard names the reason; finish step 4, or wait |
| The job runs on GitHub's runner instead | `runs-on` sent it there | check the event and the author against the snippet in step 5 |
| The job fails after about ten minutes with "lost communication with the server" | faber refused the job when it started, or the Mac slept | `faber status` names a refusal and its reason; see [operating.md](operating.md#the-trusted-code-boundary) |
| `faber status` says `standby`, or its `token` line shows no token or an expired one | step 3 is not done, or the token expired | run step 3 again |
| `sudo ... setup` refuses because a directory is writable by someone else | setup never runs a binary that another account could have replaced; `_faber_mac`, the macOS VM account, is in group `staff` | move the folder somewhere only you and root can write, such as the one in step 1, or run `chmod g-w` on it |
| macOS says a faber file "can't be opened" | it was downloaded with a browser | download again with `gh`, as in step 1 |

[operating.md](operating.md#when-something-goes-wrong) goes further: the logs, the audit
trail, and the VM.

## Updating and removing

- **Updating:** [operating.md](operating.md#updating) says how this Mac gets new
  releases, on its own or by hand.
- **Removing:** `sudo faber uninstall` shows what it will remove and asks first. It keeps
  your runner image, because it may be your only copy.

## Building from source

Building from source is for working on faber. `install.sh` installs releases only: it
stops when it is given `--ref`, `--dir`, `FABER_REF`, `FABER_SRC` or `FABER_REPO`, which
it took when it built faber itself. The scripts that build are in a checkout, under
[`deploy/`](../deploy/README.md). A build from source needs Xcode's command-line tools, Rust
and Node, and a fresh Mac also needs the VM launcher and guest agent built from the same
commit, which the source installer does not build yet
([rejifald/faber#65](https://github.com/rejifald/faber/issues/65)). Follow
[manual-update.md](manual-update.md), which builds all of them.

## For AI agents

You are helping a person install or adopt faber on their Mac. This section is your
brief. (If you are changing faber's own code instead, read
[AGENTS.md](../AGENTS.md).)

### What you may do, and what only the person does

| Step | Who | Why |
|---|---|---|
| Run the checks in [Before you start](#before-you-start) and report the results | you | read-only |
| Step 1: download, verify, `chmod`, `--check-vm-runtime` | you, after asking to download | no privileges; downloading needs the person's yes |
| `install.sh` | **the person** | it ends in `sudo … setup`. Do step 1 by hand instead, or give them the command |
| Any command with `sudo`: `setup`, `auth set`, `setup --runner-image-tar`, `uninstall` | **the person** | faber's setup runs only from a terminal the person trusts with admin rights ([ADR-0025](../docs/adrs/0025-faber-runs-as-its-own-accounts.md)). Print the exact command for them; never run it yourself |
| Creating the GitHub token on github.com | **the person** | it grants access to their repositories. Run `faber auth link` and give them the link |
| Typing the token | **the person** | it goes into the hidden prompt of `sudo faber auth set`. Never ask for it, read it, or put it in a file, a command line or the chat |
| Step 4: `docker build` and `docker save` | you | no privileges |
| Step 5: adding the topic | you, after asking | it changes the repository's settings |
| Step 5: editing `runs-on` in a workflow | you, as an ordinary change in that repository | ask who belongs in the trusted list; never guess it |
| Step 6: push and check | you, if the person asked you to push | `faber status` and `faber status --json` need no `sudo` |

### Rules

- **Stop at a failed check.** Every step above ends with one. If it fails, report the
  output and the matching row of [When something goes wrong](#when-something-goes-wrong);
  do not work around it.
- **Never weaken the trust boundary to make a job run.** Do not route
  `pull_request_target`, `workflow_run` or `issue_comment` to faber, do not send fork
  pull requests to it, do not turn on `allow_public_repos`, and do not set `dind = true`
  unless the person asks for a job that builds container images and accepts that such a
  job can take over the Linux VM ([operating.md](operating.md#the-trusted-code-boundary)).
- **Never repair faber by hand.** Do not run `docker prune`, kill a `faber-vm` process,
  restart or edit faber's VM, or delete images. If faber is stuck, collect `faber status`
  and the dashboard's message and report it: that is a bug in faber, and the person
  decides what happens next.
- **Use a release, not a source build,** unless the person asks for one.

### Report back

End with what you verified and how: each check's command and its result, which steps
the person still has to run (with the exact commands), and anything that failed.
