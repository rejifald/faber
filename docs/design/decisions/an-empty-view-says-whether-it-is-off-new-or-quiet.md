---
title: An empty view says whether it is off, new or quiet
type: ddr
status: accepted
decided: 2026-12-25, owner
applies-to: every table, list and panel on the dashboard and in Settings that can be empty
---

# An empty view says whether it is off, new or quiet

## Decision

- **An empty table or list says why it is empty, in a sentence with a verb**, and the reason is
  one of three:
  - **off**: the thing that would fill it is turned off, and the line says so and where to turn
    it on;
  - **new**: nothing has happened yet, and the line says what will show here and when ("A job
    appears here the moment faber admits it.");
  - **quiet**: nothing in the range or filter asked for, and the line names that range or filter
    and what to try ("No run finished in the last 7 days. A longer window may show earlier
    ones.").
- **A filter that matches nothing says it is the filter** ("No events match."), never the words
  of an empty source.
- **A view that cannot tell new from quiet says what it knows.** The Jobs view's answer carries
  its window and nothing about earlier runs, so its line is the quiet one, and at the longest
  window it says when rows arrive. Telling the two apart there needs a field from the daemon,
  which this record does not ask for.

## Why

"No run finished in the last 7 days." left an operator on a new host unable to tell a host that
has run nothing from a window that is too short, and gave them nothing to try. Every other empty
line on the dashboard already named its reason, so Jobs was the one that read as a fault.

## Considered and not adopted

- **An illustration and a button in each empty panel**: an empty panel on this dashboard is
  usually the healthy case. A sentence is the right weight for it.
- **A daemon field that says whether any run was ever recorded**, to tell new from quiet in
  Jobs: a wire change for one sentence. The line names the window instead; the field can come
  with a later change to that answer.

## Enforcement

- **component: `emptyRuns`** (`ui/src/dashboard/jobs.ts`): the Jobs view's two tables take their
  empty line from it.
- **gate: `ui/scripts/jobs.test.mjs`**, "an empty Jobs table says where to look next, and at the
  longest window when rows arrive".
- **review:** a new table's `empty` line is read against the three reasons. No gate fits the
  rule in general: whether a sentence gives a reason is a reading, not a pattern.

## Sweep

- **Old shape:** an empty line that states the absence and stops.
- **Search:** `git grep -n -E "empty=|>No [a-z ]+\.<|'No [a-z ]+\.'|Nothing (is|has)" -- ui/src/screens ui/src/blocks ':!*.stories.tsx'`,
  at `07a7371`.
- **Hits:**
  - `ui/src/screens/Jobs.tsx:268` and `:295`: mechanical, fixed here.
  - Already in the shape, no hit: Overview's "Nothing is running. A job appears here the moment
    faber admits it." (`Overview.tsx:192`) and its activity lines (`:217`), Activity's "Nothing
    has happened since this daemon started." and "No events match." (`Activity.tsx:121`),
    Memory's "No classes match this filter." (`Memory.tsx:260`), the mirror's "No job has
    installed an npm package through the mirror yet." (`MirrorSection.tsx:24`, and its Git LFS
    twin at `:17`, which the pattern misses for its capitals), and a class's "No peaks recorded
    yet." and "No runs yet." (`ClassDetail.tsx:135`, `:144`).
  - "No repository is held." (`Maintenance.tsx:299`): quiet, and the healthy case; it has
    nothing to try, so it stays.
  - "No jobs have been parked." (`Memory.tsx:309`): its panel is drawn only when a gate has
    parked a job, so the line cannot show.

## Sources

- The owner's record of the same slug in another product, adapted: faber's Jobs view cannot
  tell new from quiet.
- Before and after rendered from the `Screens/Jobs` story Empty; the owner picked it on
  2026-12-25.
