---
title: A row that opens carries a chevron
type: ddr
status: accepted
decided: 2026-12-31, owner
applies-to: every row that opens in place: the popover's gate, job group and virtual machine rows and its fold lines; the dashboard's host cards, table rows and profile rows
---

# A row that opens carries a chevron

## Decision

- **A row that opens in place ends in a chevron:** down while it is shut, turned up while it is
  open. A list's fold line ("Show N more") leads with one, right while shut and down while open.
- **Open is never shown by a fill alone.** The chevron's direction and the content under the row
  say it; the row keeps the ground it had.
- **A row that does not open, beside rows that do, keeps the chevron's width empty**
  (`ChevronGap`), so ages and figures line up down the column.
- The chevron is decorative: the row is a button and its `aria-expanded` carries the state.

## Why

Since 2026-10-17 an open popover row had a lighter fill and no chevron, and a shut one had
nothing: a gate, a job group and a virtual machine row gave no sign they could be pressed until
the pointer was on them, and a tray popover is often read without a pointer near it. The fill
was also the one thing that marked "open", so the state was carried by a shade alone, 2% from
the ground in dark.

The dashboard's rows that open (host cards, table rows, profile rows) already ended in a
chevron; the popover was the exception.

## Considered and not adopted

- **The fill, as it was:** state by shade alone, and no affordance at rest. With the card on one
  ground ([DDR](the-popover-is-one-ground-ruled-by-hairlines.md)) there is no fill left to use.
- **A chevron only on hover:** the popover is read at a glance, mostly without a pointer over it.
- **A leading chevron on every row:** it would take the place of the status marks (the VM's
  state icon, a job's pip) that lead those rows.

## Enforcement

- **component: `DisclosureChevron` and `ChevronGap`** (`ui/src/kit/Disclosure.tsx`): the mark and
  its empty twin, sized on the ladder; the chevron reads the open state of the `Disclosure`
  around it, so a block cannot draw it turned the wrong way.
- **gate: `ui/scripts/popover-app.test.mjs`**, "a row that opens carries a chevron": every
  `aria-expanded` row trigger in the popover's lists contains the chevron, and it turns when the
  row opens.
- **review:** a new row that opens, on any surface, is read for the chevron; the catalogue states
  it in `Disclosure`'s use line.

## Sweep

- **Old shape:** a row that opens in place with no chevron.
- **Search:** `git grep -n -E "aria-expanded|Collapsible\.|<Disclosure|<RowDisclosure" -- ui/src ':!*.stories.tsx'`,
  each hit read for a chevron. Before the change it found the rows this record came from:
  `ui/src/blocks/GateRow.tsx`, `JobGroup.tsx` and `VmRow.tsx`, all through `Disclosure`.
- **Hits:**
  - `ui/src/blocks/GateRow.tsx`, `ui/src/blocks/JobGroup.tsx`, `ui/src/blocks/VmRow.tsx`:
    mechanical, fixed here.
  - `ui/src/blocks/FoldToggle.tsx`, `ui/src/blocks/DismissedList.tsx`,
    `ui/src/blocks/HostCard.tsx`, `ui/src/blocks/ProfileRow.tsx`, `ui/src/kit/RowDisclosure.tsx`
    (the dashboard's `DataTable`): already carried one.
  - `ui/src/blocks/AttentionRow.tsx` and `ui/src/blocks/AttentionCard.tsx` ("Show details"): a
    link button inside a row, not a row that opens; its words change ("Show", "Hide"), so it takes
    no chevron.
  - The ⋯ menu and `SplitButton`: menus, not rows.

## Sources

- The artboards in [`../popover/ledger/reference/`](../popover/ledger/reference/), picked by the
  owner on 2026-12-31.
- Reverses the 2026-10-17 choice recorded in [`../popover/anatomy.md`](../popover/anatomy.md) § 2
  ("An open group gets a `--surface-2` fill instead of a chevron").
