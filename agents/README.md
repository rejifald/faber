# Experts for repositories that run on faber

Two agent definitions for an AI coding agent working in a repository whose CI runs, or
should run, on faber. They are for faber's users. An agent changing faber's own code
reads [`../AGENTS.md`](../AGENTS.md) instead.

| Expert | What it does | Changes files |
|---|---|---|
| [`faber-adopter`](faber-adopter.md) | Moves a repository's workflows onto faber: sorts every job into moves, moves with a change, or stays on GitHub's runners; makes the changes; turns on the faber features the workflows can use; and checks a run | yes, in that repository |
| [`faber-workflow-reviewer`](faber-workflow-reviewer.md) | Reviews workflows that already run on faber: features they could use and don't, and where a run's time goes, with a proposal for each cost | no |

Neither installs faber on a machine. That is [`../guide/install.md`](../guide/install.md),
whose last section is the brief for an agent helping with it.

Both work from [`../guide/workflows.md`](../guide/workflows.md), which they read from
this repository at the version the host runs. So the definitions hold no feature list
of their own, and a copy of them does not go stale when faber gains a feature.

## Install

They are Claude Code subagents: a Markdown file with a front-matter header. Copy them
where your agent looks for such files, for one repository or for every one:

```sh
mkdir -p .claude/agents            # or "$HOME/.claude/agents" for every repository
for f in faber-adopter faber-workflow-reviewer; do
  gh api "repos/rejifald/faber/contents/agents/$f.md" \
    -H "Accept: application/vnd.github.raw" > ".claude/agents/$f.md"
done
```

Another agent can use them as they are: the body of each file is a brief that stands on
its own.

## Use

In the repository to adopt or review:

- "Use the faber-adopter agent to move this repository's CI onto faber."
- "Use the faber-workflow-reviewer agent. Our pull request runs take 20 minutes: where
  does the time go?"

Both need the GitHub CLI signed in. They read the host's state without `sudo` when they
run on the host as its operator, and ask for it otherwise. Anything that needs `sudo`,
a token, or a change to faber's config they hand to the operator as commands.
