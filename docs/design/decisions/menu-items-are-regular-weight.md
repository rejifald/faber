---
title: Menu items are set in regular weight
type: ddr
status: accepted
decided: 2026-12-25, owner
applies-to: every menu drawn by the kit's `Menu` (`ui/src/kit/Menu.tsx`): the popover's ⋯ menu and a `SplitButton`'s menu on the dashboard
---

# Menu items are set in regular weight

## Decision

- **An item in a menu is regular weight**, at its step's label size: `MenuItem` and
  `MenuCheckboxItem` alike. Weight never marks one item among the others.
- **What does mark an item:** `tone="danger"` for an action that stops or removes something, the
  check for one that is on, and the faint shortcut at its end.
- The label line (the version) stays the faint caption it was.

## Why

[`popover.md`](../popover.md) § Header says the ⋯ menu is drawn in the style of a macOS menu,
whose items are regular weight. Every item was semibold, so seven items of equal standing read as
seven headings, in the one weight the card keeps for what it wants read first: a job group's
name and the binding gate's caption.

## Considered and not adopted

- **Semibold, as the kit's buttons, tabs and segments are**: those are controls a surface shows
  at rest, a few at a time. A menu item is a row in a list that opens on request, and a list where
  every row is emphasised has no emphasis.

## Enforcement

- **component: `Menu`** (`ui/src/kit/Menu.tsx`): `itemClass` sets every item, and kit parts take
  no `className`, so a screen cannot restyle one.
- **gate: `ui/scripts/popover-app.test.mjs`**, "menu items are regular weight": opens the ⋯ menu
  and refuses a bold or semibold class on any item. `SplitButton` draws its items with the same
  `MenuItem`, so the one check covers both surfaces above.

## Sweep

- **Old shape:** the items of a list that opens from a control, set semibold.
- **Search:** `git grep -n "font-semibold" -- ui/src/kit ':!*.stories.tsx'`, at `07a7371`. It
  finds `ui/src/kit/Menu.tsx:108`, the menu this record came from.
- **Hits:**
  - `ui/src/kit/Menu.tsx:108`: mechanical, fixed here.
  - The other matches are not items of an opened list: a button's label (`Button.tsx:38`), a
    dialog's and a popover's title (`Dialog.tsx:38`, `Popover.tsx:52`), a field's label
    (`Field.tsx:40`), a segment (`SegmentedControl.tsx:55`), a badge (`StatusBadge.tsx:31`) and a
    tab (`Tabs.tsx:49`). `Select`'s options were already regular weight.

## Sources

- Before and after rendered from the `Screens/Popover` story MenuOpen; the owner picked it on
  2026-12-25.
