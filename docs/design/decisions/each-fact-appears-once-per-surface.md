---
title: Each fact appears once per surface
type: ddr
status: accepted
decided: 2026-12-25, owner
applies-to: the dashboard: its shell (the sidebar's host card, nav and update card) and the five views drawn inside it
---

# Each fact appears once per surface

## Decision

- **A screen states a fact once and offers an action once.** When the shell and the view inside
  it would both show the same thing, the view keeps it, because it has the room for the full
  form, and the shell drops it for as long as that view shows it.
- **The update offer.** A ready update is offered by Maintenance's Updates tile and by Overview's
  "Update staged" alarm. On a view that offers it, the sidebar's update card is not drawn. On
  Activity, Jobs and Memory, which do not, the card is. A dismissed alarm
  ([ADR-0064](../../adrs/0064-a-warning-that-does-not-stop-jobs-can-be-dismissed.md)) no longer
  offers it, so on Overview the card returns.
- **A nav count is the way to a fact, not a second copy of it.** The count or word beside a
  view's name ("22%", "2 faults", "update") stays on every view, the one it points to included.

## Why

With an update ready, Maintenance drew **Install now** and **Skip** twice, in the Updates tile
and in the sidebar card a few hundred pixels to its left. Overview drew them twice too, in the
alarm and in the card, both filled with the accent, against "One filled primary per place"
([guidelines](../guidelines.md) § General rules). Two buttons for one action make an operator
check whether they differ, and the second copy takes the place of nothing.

## Considered and not adopted

- **Keep the card on every view, as a link only where the view offers the update**: the fact is
  still stated twice, and on Maintenance the link leads to the page already open.
- **Drop the alarm on Overview and keep the card**: the alarm list is where every active issue
  shows as its own row ([guidelines](../guidelines.md) § States). Taking one out to keep a card
  breaks that list's promise.
- **A fixed list of views that never show the card**: with the alarm dismissed, Overview would
  offer the update nowhere while Activity still did.

## Enforcement

- **component: `viewOffersUpdate`** (`ui/src/screens/Dashboard.tsx`): the one place that decides
  whether the card shows, from what the view on screen draws.
- **gate: `ui/scripts/dashboard.test.mjs`**, "a screen offers a ready update once": draws the
  shell on each of the five views with an update ready and counts **Install now**, which must be
  one; then again on Overview with the alarm dismissed. Its scope is every view the shell routes
  to.
- **review:** anything new in the shell is asked "does a view already show this?". No gate fits
  the rule in general: that two things on a screen say the same fact is not something a search
  can see. The cheapest follow-up gate is one test per fact the shell gains, as the update has.

## Sweep

- **Old shape:** the same fact or action drawn by the shell and by the view inside it.
- **Search:** `git grep -n "Install now" -- ui/src ':!*.stories.tsx' ':!*fixtures*'`, at
  `07a7371`. It finds the three places that offer the update: the card
  (`ui/src/blocks/UpdateCard.tsx:42`), the alarm (`ui/src/popover/attention.ts:458`) and the
  tile (`ui/src/screens/Maintenance.tsx:266`). The shell's other parts were read against each
  view by eye, from the `Screens/Dashboard` stories.
- **Hits:**
  - `ui/src/screens/Dashboard.tsx:171`, the card beside Maintenance's tile: mechanical, fixed
    here.
  - The same line, the card beside Overview's alarm: mechanical, fixed here.
  - The host card (name, state, peers) against Overview's Host panel (Docker, disk, memory
    pressure, uptime): different facts, no hit.
  - The nav's counts against the views they point to: not bound, by the third point of the
    Decision.

## Sources

- The owner's record of the same slug in another product, restated for faber's dashboard.
- Before and after rendered from the `Screens/Dashboard` and `Screens/Maintenance` stories with
  an update ready; the owner picked it on 2026-12-25.
