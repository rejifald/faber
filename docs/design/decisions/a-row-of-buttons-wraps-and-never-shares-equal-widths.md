---
title: A row of buttons wraps and never shares equal widths
type: ddr
status: accepted
decided: 2026-12-25, owner
applies-to: every row that holds two or more buttons, on the tray popover, the dashboard and Settings: confirmation rows, a dialog's and a notice's actions, the save bar, a card's and a table row's actions
---

# A row of buttons wraps and never shares equal widths

## Decision

- **A row of buttons can wrap.** When its buttons do not fit on one line, the last ones move to
  the next line inside the row's own box. A label is never cut, squeezed or pushed past its
  card's edge.
- **Each button keeps the width of its own label.** Buttons in a row are never stretched to
  equal widths or to fill the row.
- **The row keeps its alignment when it wraps**: a row set to the trailing edge wraps to the
  trailing edge.
- A slot that holds one control (the page header's search field or window picker) is not a row
  of buttons.

## Why

A confirmation in the popover's attention row sets **Cancel** beside the action's own label.
With a label longer than today's, the second button ran past the card's edge, because the row
could not wrap: drawn in the `Blocks/AttentionRow` story ConfirmingLongLabel. Today's labels
fit, so this is a guard for the next one, and the popover is 308 px wide in its narrow states.

## Considered and not adopted

- **Shorten every label to fit**: the labels are verb-led and name what they act on, as the
  guidelines ask. A layout that needs short labels pushes them back to "OK".
- **Equal widths, so a row reads as a set**: equal boxes give a two-word label and a one-word
  label the same weight and waste the row's width.
- **Stack the buttons in a column on narrow surfaces**: wrapping does that when it is needed and
  keeps one line when it is not.

## Enforcement

- **gate: `ui/scripts/design-rules.test.mjs`**, "a row of buttons can wrap": scans every `.tsx`
  under `ui/src` outside the stories for a flex row that cannot wrap and holds two or more
  buttons, or is the slot a caller fills with them. Its scope is the whole React tree. It allows
  one file by name, the page header, for the reason in the Decision's last point.
- **review:** equal widths have no gate, because none exist to search for; a reviewer refuses
  `flex-1` or a grid on a button.

## Sweep

- **Old shape:** a flex row of two or more buttons with no `flex-wrap`.
- **Search:** the gate's own scan, run as `node --test scripts/design-rules.test.mjs` in `ui/`
  with each row below put back to its shape at `07a7371`; it named all eleven. By hand,
  `git grep -n -E 'className="flex (items-(center|start) |justify-end )gap-sm"' -- ui/src ':!*.stories.tsx'`
  finds nine of them, the popover's confirmation row included.
- **Hits:** eleven rows, all mechanical and fixed here, and no row of equal widths:
  - `ui/src/blocks/AttentionRow.tsx:106`, the popover's confirmation row, which this record
    came from.
  - `ui/src/blocks/AttentionCard.tsx:126`, the dashboard's confirmation row.
  - `ui/src/blocks/ConfirmRow.tsx:27`, `ui/src/blocks/ClassDetail.tsx:178`,
    `ui/src/blocks/TrustRow.tsx:85`, `ui/src/blocks/UpdateCard.tsx:40`,
    `ui/src/blocks/SaveBar.tsx:60`.
  - The slots: `ui/src/kit/Dialog.tsx:49`, `ui/src/blocks/Notice.tsx:40`,
    `ui/src/screens/Maintenance.tsx:50`.
  - `ui/src/screens/Popover.tsx:676`, the "could not draw" state's two buttons.
  - No row shares equal widths: `git grep -n "grid-cols-2" -- ui/src/blocks ui/src/screens`
    finds grids of tiles and figures, none of buttons.

## Sources

- The owner's record of the same slug in another product.
- Before and after rendered from the `Blocks/AttentionRow` story ConfirmingLongLabel; the owner
  picked it on 2026-12-25.
