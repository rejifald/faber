---
title: Every screen ships four states
type: ddr
status: accepted
decided: 2026-12-25, owner
applies-to: every view and block that reads data: the dashboard's views, a run's phases in Activity, Settings' loads, and the tray popover's card
---

# Every screen ships four states

## Decision

- **A view that reads data draws four states: loading, ready, empty and failed**, and each has a
  story.
- **Loading is a line that says what is being read** ("Reading the audit log…"), in the place the
  answer will take. faber draws no skeleton: the daemon is local and answers before one would
  settle ([`dashboard/screens.md`](../dashboard/screens.md) § States per view).
- **Failed says what could not be read, in the daemon's own words, with Retry beside it.** A
  failed read is never a dead end. Retry is a tool button, as Settings already has it.
- **A view drawn from the polled state has no failed read of its own.** The shell's connecting,
  stale and session-ended states are its loading and failed states, and the next poll is its
  retry. The popover's offline card is the same case.
- **Empty is its own state, with its own words**: see
  [an empty view says whether it is off, new or quiet](an-empty-view-says-whether-it-is-off-new-or-quiet.md).

## Why

The Jobs view's failed read drew one red line, "Could not read the jobs", and nothing to press.
The ways out were to change the window and change it back, or to reload the page. A run's phases
in Activity failed the same way. Settings, built later, already offered Retry and Reload, so the
dashboard had two answers to one question.

## Considered and not adopted

- **Skeletons while loading**, as the record this one restates has them: a skeleton promises a
  layout, and it would flash for a few milliseconds against a local daemon. The text line says
  what is happening and cannot be mistaken for content.
- **Retrying on a timer**: the polled views do that already. A read made on request that failed
  for a reason would fail again, unseen, and the reason would scroll away.
- **"Try again" as the label**: Settings and the popover's Limits view already say Retry.

## Enforcement

- **gate: `ui/scripts/design-rules.test.mjs`**, "a failed read offers Retry": every "Could not
  read" under `ui/src` has Retry in the same block. Its scope is the whole React tree, so every
  surface above.
- **gate: `ui/scripts/reads.test.mjs`**: mounts the Jobs view and a run's phases over a read
  that fails once, presses Retry, and expects a second read and the answer drawn; a read that
  fails again keeps its error and its Retry.
- **gate: the catalogue check** (`npm run catalog:check`): each state in a part's `@states` has a
  story, and Jobs and RunPhases list loading, empty (or not recorded) and failed.
- **review:** a new view that reads on request lists its four states in `@states`. A failed read
  worded another way than "Could not read" escapes the scan, so a reviewer checks the wording.

## Sweep

- **Old shape:** a failed read drawn as an error line with nothing to press.
- **Search:** `git grep -n "Could not read" -- ui/src ':!*.stories.tsx'`, at `07a7371`.
- **Hits:**
  - `ui/src/screens/Jobs.tsx:288`: mechanical, fixed here.
  - `ui/src/blocks/RunPhases.tsx:43`: mechanical, fixed here.
  - Settings' failed loads (`ui/src/screens/Settings.tsx:655`, `:673`) already offer Retry and
    Reload: no hit.
  - Overview, Activity, Memory and Maintenance, and the popover's card, are drawn from the
    polled state: not bound to a Retry, by the fourth point of the Decision.

## Sources

- The owner's record of the same slug in another product, adapted: faber keeps loading as text.
- Before and after rendered from the `Screens/Jobs` story Failed; the owner picked it on
  2026-12-25.
