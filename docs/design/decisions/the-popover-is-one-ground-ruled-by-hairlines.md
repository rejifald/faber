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
- **Search:** `git grep -n -E "bg-row-hover|bg-row-press|data-panel-open:bg-|bg-(red|amber)-soft|\bbg-bg\b" -- ui/src ':!*.stories.tsx'`,
  at `39c93f8` with this change's parent merged. Before the change it found the screen this
  record came from: `ui/src/screens/Popover.tsx` (the card and beak on `bg`, the attention block's
  `divide-bg`), `ui/src/kit/Disclosure.tsx` (the open row's `bg-row-hover`) and
  `ui/src/blocks/AttentionRow.tsx` (the band's tint).
- **Hits:** in the popover:
  - `ui/src/screens/Popover.tsx`, `ui/src/kit/Disclosure.tsx`, `ui/src/kit/RowButton.tsx`,
    `ui/src/kit/ScrollArea.tsx` (its edge fades), `ui/src/blocks/AttentionRow.tsx`: mechanical,
    fixed here.
  - `ui/src/blocks/AttentionRow.tsx` (`FILL`): the mark's own fill, which the decision keeps.
  - `ui/src/blocks/LimitRow.tsx:44`: needs a call. The Limits view tints a whole row red when a
    save fails. The view is outside this change (ledger anatomy § 7); it is listed in the
    guidelines' Needs a look.
- **Outside the popover** (not in applies-to, listed so the next reader need not search):
  `ui/src/blocks/DataTable.tsx:57` and `:111`, `ui/src/kit/RowDisclosure.tsx:7`,
  `ui/src/blocks/Notice.tsx:19`, `ui/src/blocks/ConfirmRow.tsx:24`, `ui/src/blocks/RawEditor.tsx:58`:
  the dashboard's and Settings' table rows, banners and editor lines. Whether those pages take
  this look is a separate decision, noted under Needs a look.

## Sources

- The artboards in [`../popover/ledger/reference/`](../popover/ledger/reference/), picked by the
  owner on 2026-12-31.
- Supersedes, for the popover's look, the fills of the 2026-10-17 restyle
  ([`../popover/anatomy.md`](../popover/anatomy.md) § 2).
