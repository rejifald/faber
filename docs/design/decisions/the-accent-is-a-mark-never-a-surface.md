---
title: The accent is a mark, never a surface
type: ddr
status: accepted
decided: 2026-12-25, owner
applies-to: every surface drawn from `ui/src`: the tray popover, the dashboard and Settings; the kit's `ToggleRow` and `StatusBadge`
---

# The accent is a mark, never a surface

## Decision

- **The accent marks one small thing**: a word, an icon, a link, a focus ring, a tab's
  underline, a checkbox, a bar's fill, and the one filled primary of a place. **It never fills a
  row, a card or a region.** No selected row, changed row or banner rests on the accent wash
  (`--accent-soft`).
- **A row that is selected, on, or changed and not yet saved rests on a neutral fill**, and may
  carry the accent on a mark inside it:
  - the dashboard nav's selected row: `--border` under strong, semibold ink, its icon in
    `--accent-text`;
  - an on filter row (`ToggleRow`): the same fill and ink, and semibold, so that it differs from
    an off row under the pointer;
  - an unsaved row in Settings (a narrowed trust value, a removed or added list or map entry):
    `--surface-2`, with its word ("Unsaved.", "Removed", "Added") in `--accent-text`;
  - a changed line in the raw editor: `--surface-2`, with its line number in `--accent-text`;
  - a selected table row, as `DataTable` already drew it: the pressed wash (`--row-press`) with
    an accent bar at its lead edge.
- **A count on a neutral fill takes the ink** (`--fg`), whatever its tone: faint holds 2.67:1 on
  `--border` in light and 2.60:1 in dark, under its 3:1 floor.
- **Not bound:** a severity wash (`--red-soft`, `--amber-soft`), which says a state and not the
  brand; the filled primary, one per place; a `StatusBadge` of tone `accent`, which is a mark
  the size of its word (a release being checked, downloaded or verified).

## Why

faber's accent is amber, and so is its warning tone. A row filled with the accent wash reads as
a row that warns: the dashboard's selected nav row was washed in the hue of the amber counts
beside it, and Settings drew a value being *narrowed*, the safe direction, in the colour of a
caution. With the accent kept to marks, a tinted row on any faber surface means a state, red or
amber, and nothing else. It is the same reasoning as
[colour on a gauge means a job waits](colour-on-a-gauge-means-a-job-waits.md).

The neutral fills hold contrast in both themes: on `--border`, strong ink 15.3:1 light and
12.8:1 dark, and the accent icon 4.18:1 and 6.80:1 against the 3:1 a mark needs; on
`--surface-2`, accent text 4.70:1 and 8.02:1 against 4.5:1.

## Considered and not adopted

- **The accent wash for "you are here"**, as the dashboard's O11 had it
  ([`dashboard/anatomy.md`](../dashboard/anatomy.md)), so that the main nav is louder than
  Settings' sub-nav: this record reverses it. The main nav stays the louder one by its accent
  icon and its darker fill; Settings' sub-nav keeps `--surface`.
- **An accent bar at the lead edge of the nav's selected row**, as a selected table row has:
  the nav row already carries the accent on its icon, and a bar beside an icon is two marks for
  one state.
- **A new token for a selected row**: `--border` is already the kit's neutral fill for a row
  under the pointer and a pressed secondary button; one more role would name the same colour.
- **No fill on an unsaved row, only its word**: a removed entry among kept ones is found by its
  row, not by reading every row's end.

## Enforcement

- **gate: `ui/scripts/design-rules.test.mjs`**, "the accent wash fills no row, card or region":
  refuses `bg-accent-soft` in every `.tsx` under `ui/src`, stories included, outside
  `kit/StatusBadge.tsx`. Its scope is the whole React tree, so every surface above.
- **gate: `tests/design_tokens.rs`**: strong ink and ink on `--border` at the text tier, and
  `--accent-text` on it as a mark, in both themes; accent text on `--surface-2` was already held.
- **component: `ToggleRow` and `DashboardNav`** own the on and selected fills; kit parts take no
  `className`, so a screen cannot tint one.
- **review:** a solid `bg-accent` under anything but the primary's label, and a hand-written
  tint, are read for; the lint already bans a raw colour.

## Sweep

- **Old shape:** a row, card or region filled with `bg-accent-soft`.
- **Search:** `git grep -n "bg-accent-soft" -- ui/src ':!*.stories.tsx'`, at `07a7371`. It finds
  `ui/src/blocks/DashboardNav.tsx:96`, the selected nav row this record came from.
- **Hits:**
  - `ui/src/blocks/DashboardNav.tsx:96`: mechanical, fixed here.
  - `ui/src/blocks/TrustRow.tsx:84`, a narrowing not yet saved: mechanical, fixed here.
  - `ui/src/blocks/ListField.tsx:102` and `ui/src/blocks/MapField.tsx:62`, a removed or added
    entry: mechanical, fixed here.
  - `ui/src/blocks/RawEditor.tsx:55`, a changed line: fixed here, with the accent moved to the
    line's number so the change still has a mark.
  - `ui/src/kit/ToggleRow.tsx:36`, an on filter row: fixed here, and made semibold, because the
    neutral fill alone is what an off row shows under the pointer.
  - `ui/src/kit/StatusBadge.tsx:10`: not bound, a badge.
  - `ui/src/blocks/DataTable.tsx:106`, a selected row's lead bar, is `bg-accent` on a bar, a
    mark: already in the shape.
  - The popover has no accent wash: its rows tint by severity only.

## Sources

- The owner's record of the same rule in another product, restated for faber's amber accent.
- Before and after rendered from the `Screens/Dashboard` and `Blocks/TrustRow` stories; the
  owner picked it on 2026-12-25.
