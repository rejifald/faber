---
title: The popover is one ground, ruled by hairlines
type: ddr
status: accepted
decided: 2026-12-31, owner
applies-to: the tray popover (`ui/src/screens/Popover.tsx` and the blocks it composes)
---

# The popover is one ground, ruled by hairlines

## Decision

- **The card is one ground.** Every row of the popover rests on `ground` (white in light, the
  page's darkest tone in dark). No row, band, section or opened row has a fill of its own.
- **A hairline is the only divider.** A full-bleed `border` line parts the card's regions (header,
  attention, the columns, the actions row); an inset one, 16 px from each edge, parts the rows of
  a list. No gap in a darker colour, no box, no shadow inside the card.
- **Severity is a mark, never a band.** An attention row carries a 24 px round mark at its start:
  red, amber or neutral, with a glyph whose shape differs by severity (an octagon for what stops
  jobs, a triangle for a warning). The row itself stays on the ground.
- **A fill is for a control or a mark.** `surface-2` fills a row's one `tonal` action, a neutral
  mark, a bar's track and the offline status block; it is also a row's hover. Nothing else is
  filled.
- **Words are sans, values are mono.** A row's name, its line and its labels are set in the sans
  face; figures, ages, step counts, addresses and commands are mono. Two facts side by side are
  parted by weight (a bold name, a muted word), not by a separator.

The build contract is [`../popover/ledger/anatomy.md`](../popover/ledger/anatomy.md), with the
frozen artboards beside it.

## Why

The card sat on the page's grey `bg`, with its attention rows as full-bleed red and amber bands
and its open rows on a lighter fill. Three kinds of fill carried three meanings (severity, open,
hover), and on a 308 px card they met edge to edge: a red band above an amber one above a lifted
open row. The severity bands also coloured the whole width for a fact one mark states, which is
what [the accent is a mark, never a surface](the-accent-is-a-mark-never-a-surface.md) already
refuses for the accent.

The owner asked for the popover in a white-ground, hairline-ruled look on 2026-12-31 and picked
the rendering: nine artboards of the real states, light and dark, beside today's card.

## Considered and not adopted

- **Moving `bg` itself to white:** `bg` is the page under the dashboard's and Settings' cards, so
  the cards there would lose their edge against it. The popover takes a role of its own,
  `ground`, and those pages are unchanged.
- **Keeping the severity bands on the new ground:** the one tinted surface left on the card
  would be its loudest, and two stacked rows of different severity still meet edge to edge.
- **A card per section:** boxes inside a 308 px box, and each costs 2 px of border and a gap that
  the fold then has to measure.
- **A headline sentence above the rows** ("Two things need you"): the owner refused every headline
  wording for this card on 2026-10-17; the rows say it.

## Enforcement

- **component: `Disclosure`, `RowButton`** (`ui/src/kit/`): a row that opens and a pressed list
  line have no fill at rest or open, and kit parts take no `className`, so a block cannot add one.
- **component: `AttentionRow`** (`ui/src/blocks/AttentionRow.tsx`): the mark's fill and glyph come
  from the row's severity; the row sets no background.
- **gate: `ui/scripts/popover-app.test.mjs`**, "the card is one ground": renders the popover with
  attention rows, an open gate and an open group, and refuses a background class on the card's
  rows other than the mark's, a control's and the hover's.
- **gate: `tests/design_tokens.rs`**: `ground` is a surface, so every text and mark role is
  checked for contrast on it in both schemes.
- **review:** hairline placement (full bleed between regions, inset between rows) is read from the
  rendered stories; no gate fits a layout judgement.

## Sweep

- **Old shape:** a row or band inside the popover card with a fill of its own: a severity tint, an
  open-row fill, or the card on `bg`.
- **Search:** `git grep -n -E "bg-row-hover|bg-row-press|data-panel-open:bg-|bg-(red|amber)-soft|bg-surface-2|(bg|divide|fill)-bg" -- ui/src ':!*.stories.tsx'`,
  at `6199e75`, this change. Run at `39c93f8`, before it, it finds the screen this record came
  from: `ui/src/screens/Popover.tsx` (the card and beak on `bg`, the attention block's
  `divide-bg`), `ui/src/kit/Disclosure.tsx` (the open row's `bg-row-hover`) and
  `ui/src/blocks/AttentionRow.tsx` (the band's tint).
- **Hits:** in the popover:
  - `ui/src/screens/Popover.tsx`, `ui/src/kit/Disclosure.tsx`, `ui/src/kit/RowButton.tsx`,
    `ui/src/kit/ScrollArea.tsx` (its edge fades), `ui/src/blocks/AttentionRow.tsx`: mechanical,
    fixed here.
  - Fills the decision keeps: `ui/src/blocks/AttentionRow.tsx:23` (`FILL`, the mark's own);
    `ui/src/screens/Popover.tsx:321` (the offline status block); `ui/src/screens/Popover.tsx:686`
    and `:687`, `ui/src/blocks/GaugeBar.tsx:82` (loading stubs, where a line and a bar will
    be); `ui/src/kit/Button.tsx:18` (the `tonal` action).
  - Hover and highlight, which the decision keeps: `ui/src/kit/Button.tsx:19` (`ghost`),
    `ui/src/kit/Disclosure.tsx:49`, `ui/src/kit/RowButton.tsx:45`, `ui/src/kit/Menu.tsx:111`
    (the ⋯ menu's items), `ui/src/kit/Stepper.tsx:51` (the Limits view's stepper).
  - `ui/src/blocks/LimitRow.tsx:44`: needs a call,
    [faber#278](https://github.com/rejifald/faber/issues/278). The Limits view tints a whole row red
    when a save fails. The view is outside this change (ledger anatomy § 7); it is listed in the
    guidelines' Needs a look.
  - `ui/src/screens/LimitsView.tsx:229`: needs a call,
    [faber#278](https://github.com/rejifald/faber/issues/278). The Limits view's footer is a grey
    band, outside this change for the same reason and listed with the row.
- **Outside the popover** (not in applies-to, listed so the next reader need not search), all in
  the dashboard and Settings, or in kit parts and variants the popover does not draw:
  `ui/src/blocks/BudgetRail.tsx:108`, `ClassDetail.tsx:123`, `CodeBlock.tsx:15`,
  `ConfirmRow.tsx:24`, `DashboardNav.tsx:60`, `DataTable.tsx:57` and `:111`,
  `ListField.tsx:102`, `MapField.tsx:62`, `Notice.tsx:19` and `:39`, `RawEditor.tsx:47` and
  `:58`, `SettingsNav.tsx:48`, `TrustRow.tsx:33` and `:84`; `ui/src/kit/Button.tsx:16`
  (`secondary`), `Dialog.tsx:34`, `RowDisclosure.tsx:7`, `SegmentedControl.tsx:48`,
  `Select.tsx:60`, `StatusBadge.tsx:7`, `:8` and `:9`, `Tabs.tsx:43`;
  `ui/src/screens/Dashboard.tsx:137`, `:147` and `:171`, `Settings.tsx:227`, `:228`, `:232` and
  `:233`. Whether those pages take this look is a separate decision, noted under Needs a look.

## Sources

- The artboards in [`../popover/ledger/reference/`](../popover/ledger/reference/), picked by the
  owner on 2026-12-31.
- Supersedes, for the popover's look, the fills of the 2026-10-17 restyle
  ([`../popover/anatomy.md`](../popover/anatomy.md) § 2).
