# The popover as a ledger — anatomy

Reference: [`./reference/*.png`](reference/) (frozen 2026-12-31, 2x) · Decided: 2026-12-31, owner

This is the build contract for the popover's restyle: the same content, in the same order, drawn
as rows between hairlines on one ground. It changes how the popover looks and nothing about what
it shows. [`../../popover.md`](../../popover.md) still decides the content;
[`../anatomy.md`](../anatomy.md) § 5 and § 6 are replaced by this file wherever they describe a
look, and are brought in line with it in the same pull request.

## 1. The screen

The tray popover (`ui/src/screens/Popover.tsx`), opened from the menu-bar icon by the operator of
a faber host. It answers one question, "does faber need me?": attention rows first, then the
gates, the job groups, the virtual machines, other hosts, and Pause or Resume.

- **Data:** the app's snapshot (`Snapshot`, `ui/src/popover/types.ts`), turned into rows by the
  models in `ui/src/popover/` (`attention.ts`, `gauges.ts`, `groups.ts`, `vms.ts`, `peers.ts`).
  No model changes here.
- **Viewport:** the card is 308 px wide (`w-popover`), or 620 px (`w-popover-wide`) while a job
  group shows, with a 280 px left column (`w-gauge-col`; the artboards draw it at 240, see § 8). There is no width between the two. Its
  height follows its content, capped at the window's (`CARD_MAX`, `ui/src/popover/wiring.ts`).
- **Sparsest real data:** a healthy idle host with no VM up: header, the gates, Pause. Before the
  first snapshot: the loading frame. With the daemon unreachable: the offline block.

## 2. Decisions

- **Rows rest on one ground between hairlines; nothing is tinted but a mark.** The card's ground
  is white in light and stays the page's colour in dark. An attention row no longer fills with
  its severity: a round mark carries it.
- **An attention row is a title and a line.** The row's bold head is its title, on its own line
  in strong ink; the rest is a muted line under it.
- **A row that opens carries a chevron** at its end, down while shut and up while open, and an
  open row has no fill. This reverses the owner's 2026-10-17 choice of a fill instead of a
  chevron: state is no longer shown by a fill alone.
- **Words are set in the sans face, values in mono.** Figures, ages and step counts are mono at
  `small`; ages are `--muted`, not `--faint`, which does not hold 4.5:1 as text.
- **Weight separates two facts on a row, not a pipe.** `app Release` is a semibold name and a
  muted word. `Pipe` leaves the popover's rows (it stays in the ⋯ menu's version label and on
  the dashboard).
- **An open job group lists its jobs on a rail**, each job's pip as its node.
- **A row's first action is a quiet filled button, the rest are text buttons**, on the `md` step.
  The popover's one accent-filled button stays Resume (or the offline block's own button).
- Kept from [`colour-on-a-gauge-means-a-job-waits`](../../decisions/colour-on-a-gauge-means-a-job-waits.md):
  the binding gate is strong ink, amber only while a job waits there. The first canvas drew it in
  the accent; the reference images here follow the record.
- Kept from [`a-row-of-buttons-wraps-and-never-shares-equal-widths`](../../decisions/a-row-of-buttons-wraps-and-never-shares-equal-widths.md):
  the offline block's button is as wide as its label. The first canvas stretched it.
- Rejected: a sentence at the top of the card ("Two things need you."). The owner rejected every
  headline wording for this popover on 2026-10-17.
- Rejected: moving `--bg` itself to white. It is the page colour of the dashboard, Settings and
  the daemon's own pages; this restyle is the popover's.
- Rejected: rewording the attention rows into a title and a sentence at the source. A row's words
  are its dismissal identity (§ 3), so the split is done where the row is drawn.
- Diverges from the first canvas, in the reference images too: the card's edge is `--border`, the
  dark quiet fill is `--surface-2`, line heights are the theme's own, a gauge bar keeps its
  1.5 px corners, the offline mark is faber's own (`Mark variant="offline"`) and a peer's name is
  one string in the sans face.
- Open: none.

## 3. Code archaeology

Checked at `39c93f8` plus the design-decision records merged before it on this branch.

- `ui/src/popover/attention.ts` `rowIdent`: a row with no `ident` is remembered by its words
  (`plainText(row.parts)`, digits masked). **`parts` must not change**, or every dismissed row
  comes back. The title and line are cut from `parts` when drawn.
- `ui/src/popover/attention.ts`: every row's `parts` starts with one `{ strong }` head. The tail
  starts with ` — `, a space, or nothing, and may hold `{ mono }` and `{ sep }` parts.
- `ui/src/screens/Popover.tsx` constants `MORE_ROW_GUESS`, `COMPACT_GUESS`, `JOBS_PADDING`,
  `FOLD_DIVIDER`, and the `+ 1` after each `offsetHeight` in the fold's layout effect: they are
  the current rows' paddings and the lists' 1 px gap, in px. They feed `fitJobs`
  (`ui/src/popover/wiring.ts`). Change a padding or a gap without them and the jobs column folds
  one row early or late, or flips between two counts.
- `ui/src/screens/Popover.tsx`: the fold reads `[data-group]`, `[data-compact]`, `[data-more]`,
  `[data-folded]`, `[data-gauges]` and `[data-columns]`; tests read them too
  (`ui/scripts/popover-app.test.mjs`). Keep the attributes on the same elements.
- `ui/src/blocks/GaugeBar.tsx:48`: the fit mark under a fill is cut out in the card's colour
  (`stroke-bg`). The card's colour changes, so the cut-out must follow it.
- `ui/scripts/popover.test.mjs`, "a gauge takes colour only while a job waits": pins `fill-fg`,
  `fill-amber` and no `accent` on a gauge.
- `ui/src/kit/Disclosure.tsx` is used only by `GateRow`, `JobGroup` and `VmRow`; `RowButton` only
  by `FoldToggle` and `DismissedList`. `DismissedList` also draws on the dashboard (`card`), and
  `PeerRow` has a `dense` form in the dashboard's `HostCard`: neither of those looks may change.
- `ui/src/blocks/AttentionCard.tsx` and `DismissedList.tsx` import `rowIcons` and `text` from
  `AttentionRow.tsx`. Keep both exports.
- Icon sizes are in `em` of their step's label (`ui/src/theme/theme.css`), so an `Icon` is its
  nominal size only beside text of its own step.
- Kit parts take no `className` (`PassThrough`, `ui/src/kit/ladder.ts`); ESLint refuses arbitrary
  values (`p-[7px]`) and raw colours outside `ui/src/theme/`.
- `desktop/src/tokens.css` is the one colour source; `tests/design_tokens.rs` and
  `ui/scripts/design-tokens.test.mjs` hold every role to both theme blocks and to its contrast.
- `docs/design/catalog.md` is generated (`npm run catalog`); `catalog:check` fails on drift, and
  ADR-0043 wants a story per state (`ui/scripts/stories.test.mjs`).

## 4. Component inventory

| Element on the reference | Component | Status | Import | Fidelity | Artboards |
|---|---|---|---|---|---|
| Card ground and edge | role `--ground` | new | `desktop/src/tokens.css`, `ui/src/theme/theme.css` | as-drawn | all |
| Quiet filled button | `Button` `variant="tonal"` | extend | `ui/src/kit` | as-drawn | waiting |
| Text button | `Button` `variant="link"` | reuse | `ui/src/kit` | as-drawn | waiting, opened |
| Row that opens, its chevron | `Disclosure`, `DisclosureChevron`, `ChevronGap` | extend | `ui/src/kit` | as-drawn | all but offline |
| Fold line | `RowButton` | extend | `ui/src/kit` | as-drawn | waiting |
| Header | in `Popover` | extend | `ui/src/screens/Popover.tsx` | as-drawn | all |
| Attention row | `AttentionRow` | extend | `ui/src/blocks/AttentionRow.tsx` | as-drawn | waiting, paused |
| "Show N more" | `FoldToggle` | extend | `ui/src/blocks/FoldToggle.tsx` | as-drawn | waiting |
| "N dismissed" | `DismissedList` | extend | `ui/src/blocks/DismissedList.tsx` | not drawn, § 5 | none |
| Gate row, its bar | `GateRow`, `GaugeBar` | extend | `ui/src/blocks/` | as-drawn | all but offline |
| Term and value lines | `FactList` | extend | `ui/src/blocks/FactList.tsx` | as-drawn | opened, offline |
| Section label and VM rows | `VmSection`, `VmRow` | extend | `ui/src/blocks/` | as-drawn | running, opened, waiting, idle |
| Peer row | `PeerRow` | extend | `ui/src/blocks/PeerRow.tsx` | diverges, § 2 | running, opened, waiting |
| Job group and its job lines | `JobGroup` | extend | `ui/src/blocks/JobGroup.tsx` | as-drawn | running, opened, waiting, paused |
| Compact job line | `CompactGroup` | extend | `ui/src/blocks/CompactGroup.tsx` | as-drawn | waiting |
| Pips | `PipStrip` | reuse | `ui/src/blocks/PipStrip.tsx` | as-drawn | all with jobs |
| Pause, Resume, Reconcile | `Button`, `IconButton` | reuse | `ui/src/kit` | as-drawn | all but offline |
| Offline block | in `Popover` | extend | `ui/src/screens/Popover.tsx` | diverges, § 2 | offline |
| Logo, offline mark | `Mark` | reuse | `ui/src/kit` | as-drawn | all |
| ⋯ menu, Limits view | `Menu`, `LimitsView` | reuse | `ui/src/kit`, `ui/src/screens/` | not drawn, § 7 | none |

## 5. Components

Shared by every entry: no raw value, no `className` on a kit part, no new dependency. A
measurement below is the token's value, given so the reference can be checked.

### Role `--ground`

The ground a floating card's rows rest on.

- **Values:** light `#ffffff`, dark `#0c1014` (the dark value of `--bg`). In both theme blocks of
  `desktop/src/tokens.css`, named in `ui/src/theme/theme.css` as `--color-ground`.
- **Use:** the popover card, its beak, `PopoverFallback`, `StoryCard`, the fit mark's cut-out and
  the mask behind a job's pip on the rail. Nothing on the dashboard reads it.
- **Tests:** `tests/design_tokens.rs` and `ui/scripts/design-tokens.test.mjs` gain the role:
  `--fg`, `--fg-strong`, `--muted`, `--accent-text`, `--red`, `--amber` and `--green` hold 4.5:1
  on it, `--faint` and `--border-control` 3:1, in both themes.

### `Button` `variant="tonal"`

A quiet filled button with no border: a row's one action on the card's ground.

- **Classes:** `bg-surface-2 text-fg-strong hover:bg-border-soft active:bg-border`. Every other
  part of a button is the ladder's.
- **States:** default, hover, pressed, focus-visible, disabled, loading, as every variant.
- **Tests:** a `Tonal` story; `ui/scripts/kit.test.mjs` if it lists variants.

### `Disclosure`, `DisclosureChevron`, `ChevronGap`

A row that opens in place. The chevron is its own part, so a block can put it at the end of its
summary's first line.

- **`Disclosure` props, new:** `density?: 'tight' | 'normal' | 'loose'`, the trigger's vertical
  padding: `py-xs` (6), `py-sm` (8, default), `py-md` (10). The rest is unchanged.
- **Trigger:** `flex w-full flex-col items-stretch gap-xs px-xl text-left text-body text-fg`,
  `hover:bg-surface-2 active:bg-border-soft`, the inset focus ring. **No fill while open.**
- **Panel:** `flex flex-col`, no fill, no padding of its own.
- **`DisclosureChevron`:** a lucide `ChevronDown` in `text-muted`, drawn through `Icon size="sm"`
  inside a `text-caption` box so it is 12 px, `shrink-0`, turned 180° while the panel is open
  (`group-data-panel-open/disclosure:rotate-180`), `transition-transform
  motion-reduce:transition-none`. Decorative: the trigger's `aria-expanded` says the state.
- **`ChevronGap`:** an empty box of the chevron's size, `aria-hidden`, for a row that does not
  open, so ages line up down a column.
- **States:** closed, hover, pressed, open, focus-visible; a story for each density.
- **Tests:** `ui/scripts/kit.test.mjs`; stories.

### `RowButton`

- **Change:** `hover:bg-surface-2 active:bg-border-soft` in place of the row lifts, and its text
  `text-small font-medium text-fg`. Its marks keep their own colours.
- **Props, new:** `density?: 'tight' | 'normal'`: `py-3xs` (2, the default, as today) or `py-xs`
  (6). The popover's fold lines and its dismissed line are `normal`, as the reference draws them;
  `DismissedList` with `card` stays `tight`.
- **Why it is safe on the dashboard:** its only other caller is `DismissedList` in a white card,
  where the old white lift did not show at all.

### `AttentionRow`

One active issue: a round mark for its severity, its title, a line, and its actions.

- **Props, new:** `stacked?: boolean` (default `false`). On the 308 px card the actions sit under
  the line, in the text column; on the 620 px card (`stacked` false) they sit at the row's end.
- **Cutting `parts`:** a helper in `ui/src/popover/attention.ts`, `titleAndLine(parts)`, returns
  `{ title: Part[]; line: Part[] }`. The title is the leading `{ strong }` parts, with a trailing
  `:` removed. The line is the rest, with a leading ` — `, `: ` or space removed from its first
  string, and that string's first letter upper-cased when its first word is plain lower-case
  letters (not when it holds a digit, `/`, `.`, `_` or `(`). An empty line draws nothing. `parts`
  itself is untouched, and the row's hover title stays `plainText(row.parts)`.
- **Row:** `flex items-start gap-md py-md pr-lg pl-xl text-small text-fg`, no fill.
- **Mark:** `flex size-3xl shrink-0 items-center justify-center rounded-full` (24 px), filled and
  coloured by severity: bad `bg-red-soft text-red`, warn `bg-amber-soft text-amber`, info
  `bg-surface-2 text-muted`. Inside, `Icon size="md"` of the row's own glyph. The `alert` glyph is
  `OctagonAlert` on a bad row and `TriangleAlert` on a warn row, so the two differ by shape; the
  fold's tally (`SEVERITY` in `Popover.tsx`) and `DismissedList` draw the same.
- **Text column:** `flex min-w-0 flex-1 flex-col gap-px`. Title: `text-body font-semibold
  text-fg-strong wrap-anywhere`. Line: `line-clamp-3 wrap-anywhere text-muted`; a `{ mono }` part
  in it is `font-mono text-fg`, a `{ sep }` part a space.
- **Actions, not stacked:** `flex shrink-0 items-center gap-3xs self-center`: the first action
  `Button size="md" variant="tonal"`, each later one `variant="link"`; `primary` on the model no
  longer picks a filled accent button.
- **Actions, stacked:** the same buttons in a `flex flex-wrap items-center gap-3xs pt-xs` row at
  the end of the text column.
- **Dismiss:** `IconButton icon={X} size="md"` (ghost) at the row's end, after the actions, top
  aligned when stacked.
- **Action failed:** `role="status"`, `text-caption text-red`, under the line in the text column.
- **Confirming** (an action with `confirm`): the actions and Dismiss give way, as today. In the
  text column under the line, `gap-xs`: the question `font-semibold text-fg-strong`, the
  consequence `text-muted`, then Cancel (`link`, `md`) and the confirmed action (`primary`, `md`).
  Focus, Escape and the return of focus are unchanged.
- **With details:** "Show `<label>`" is a `link` `md` button under the line; open, the lines list
  above it in `text-muted`, `gap-2xs`.
- **A11y:** unchanged roles and names. The mark is decorative; the title says the issue.
- **Content:** the title is one line of up to about 40 characters and wraps when longer; the line
  clamps at three.
- **States:** bad, warn, info, title only, with actions, stacked with actions, action pending,
  action failed, confirming, dismissable, dismiss pending, dismiss failed, with details, details
  open. A story each.
- **Tests:** `ui/scripts/popover.test.mjs`: `titleAndLine` over every row the models make (head
  only, a ` — ` tail, a tail that starts with an identifier, a `Trust widened:` head), and that
  `plainText(parts)` and `rowIdent` are unchanged by it.

### `FoldToggle`

- **Props, new:** `place: 'attention' | 'jobs'`.
- **Both:** the chevron is `ChevronRight`, `text-muted`, turned as today; the label `text-small
  font-medium text-fg`; a tally entry is its mark and its count in `font-mono text-small
  text-muted`, entries `gap-md` apart.
- **`attention`:** the chevron sits centred in a 24 px box (`w-3xl`), the mark's column, so "Show
  2 more" starts where the titles do; the tally ends at the row's end.
- **`jobs`:** the chevron sits at the text column; after the tally come an age-wide gap (`w-age`)
  and a `ChevronGap`, so the counts end where the pips do.
- **States:** as today, for both places.

### `DismissedList`

Not on the reference. On the popover its line and rows take the ledger's grid: the chevron in the
24 px mark column, `gap-md`, a restored row's glyph in a 24 px box in its severity's colour with
no fill, words `text-small text-muted`, Restore a `link` `md` button. With `card` (the dashboard)
it draws exactly as it does today.

### `GaugeBar`, `GateRow`, `FactList`

- **`GaugeBar` props, new:** `end?: ReactNode`, drawn after the value on the caption line.
- **Caption line:** `flex items-center gap-sm`. Caption `text-body`: plain gate `font-medium
  text-fg-strong`; binding `font-semibold text-fg-strong`; binding while a job waits
  `font-semibold text-amber`; not gated `font-medium text-muted`. Value `font-mono text-small
  whitespace-nowrap`, `text-fg-strong`, or `text-muted` when not gated. Caption to bar: `gap-xs`.
- **Bar:** unchanged geometry and fills (`fill-muted`, `fill-fg`, `fill-amber`, `fill-faint`,
  track `fill-border`). The fit mark under a fill is cut out in `stroke-ground`.
- **`GateRow`:** `Disclosure density="normal"` with `GaugeBar end={<DisclosureChevron />}`. Open:
  `FactList`, then each wait line (`px-xl pt-2xs text-small font-medium text-amber truncate`),
  then Adjust limits (`link`, `md`) in `flex px-sm pt-2xs pb-xs`, so its label starts on the text
  column.
- **`FactList`:** `flex flex-col gap-2xs px-xl pt-xs text-small`; term `text-muted`; a figure
  `font-mono text-small tabular-nums text-fg-strong`; a word `text-fg`. New prop `flush?:
  boolean`: no side padding, for the offline block. When `flush`, a word value may wrap: its term
  keeps its width (`shrink-0`) and the value is `min-w-0 text-right wrap-anywhere`, so a long
  error from the daemon never runs past the card. A figure never wraps.
- **Loading frame:** the placeholder caption `text-body text-muted`; the rest as today.
- **States and tests:** as today; the gauge-colour test keeps passing unchanged.

### `VmSection`, `VmRow`, `PeerRow`

- **Section label** (also "Other hosts" in `Popover.tsx`): `px-xl pt-md pb-2xs text-small
  font-semibold text-muted`; "as of" beside it `font-mono text-small text-muted`.
- **`VmRow`:** `Disclosure density="tight"`. Summary `flex items-center gap-sm`: the status icon
  (`Icon size="md"`, neutral tone `text-muted`), the kind `font-medium text-fg-strong`, what it
  serves `text-small text-muted` after `pl-xs` and no pipe, the age `w-age shrink-0 text-right
  font-mono text-small text-muted`, then `DisclosureChevron`. A row with no facts is not a
  disclosure and ends in `ChevronGap`. Open: `FactList` with `pb-xs` under it.
- **`PeerRow`, not dense:** `flex items-center gap-sm px-xl py-xs text-body`: the name
  `font-medium text-fg-strong` (`text-amber` when stale), the pips or `not seen` / `no runners`
  in `text-small` (`text-amber` stale, else `text-muted`), the age as a VM row's (`text-amber`
  when stale), `ChevronGap`. The dense form is untouched.

### `JobGroup`, `CompactGroup`

- **`JobGroup`:** `Disclosure density="loose"`. First line `flex items-center gap-sm`: the name
  `min-w-0 flex-1 truncate font-semibold text-fg-strong`, its workflow inside it as `pl-xs
  font-normal text-muted` with no pipe, `PipStrip`, the age (as a VM row's), `DisclosureChevron`.
  The note under it: `truncate text-small font-medium`, `text-amber` or `text-red`.
- **Job lines (the panel):** a `relative flex flex-col px-xl pb-sm` box. The rail is a 1 px
  `bg-border` line, `absolute`, at the centre of the pip column, from the first pip's centre to
  the last one's (`top-lg bottom-2xl`). Each line is `relative flex items-center gap-sm py-2xs`:
  the job's pip (a one-pip `PipStrip`, `still` never forced) in a `flex bg-ground py-3xs` box that
  masks the rail around it; the name `min-w-0 flex-1 truncate pl-2xs text-small text-fg`; the
  status; the age; `ChevronGap`. The pip is the job's status: `step` running, `waiting`,
  `frozen`, `fault`, `done`.
- **Status:** a step `font-mono text-small text-muted`; waiting and frozen `text-small
  font-medium text-amber`; a fault `text-small font-medium text-red`; done `text-small
  text-muted`.
- **`CompactGroup`:** `flex items-center gap-sm px-xl py-2xs text-small`: the name `text-muted`
  with its workflow after a space and no pipe, its one pip, the age, `ChevronGap`.
- **States:** as today. **Tests:** the group and fold tests in `ui/scripts/popover*.test.mjs`.

## 6. Composition

`Popover.tsx`, top to bottom. The card: `rounded-lg border border-border bg-ground shadow-floating`,
its beak filled with `fill-ground`.

1. **Header:** as today, plus `border-b border-border`, in every state but the Limits view.
2. **Attention block,** when a row or a dismissed row shows: rows in a column with an inset
   hairline (`<hr className="mx-xl border-border" />`) between two rows and before the fold line
   and the dismissed line; `border-b border-border` under the block. `AttentionRow stacked` when
   the card is 308 px.
3. **Wide (620 px):** two columns, no rule above them. Left, `w-gauge-col shrink-0 border-r
   border-border`: the gates in a `flex flex-col py-2xs` box, then, each after an inset hairline,
   the VM section and Other hosts. Right: the job groups, a full-bleed column with no padding of
   its own, an inset hairline after each group but the last row of the column; the compact lines
   in a `flex flex-col py-2xs` box; then the fold line.
4. **Narrow (308 px):** the gates, the VM section and Other hosts as the left column draws them.
5. **Actions row:** as today (`border-t border-border`, Pause a ghost on the text column, Resume
   filled, Reconcile at the end when not idle).
6. **Offline:** `flex flex-col gap-lg p-xl`: a status block (`flex items-center gap-lg rounded-md
   bg-surface-2 p-lg`) holding the offline mark in a 32 px `bg-ground` disc (`flex size-4xl
   items-center justify-center rounded-full text-muted`), "Daemon offline" (`text-body
   font-semibold text-fg-strong`) and its line (`text-small text-muted`); then a `FactList flush`
   with `Tried` (the address, a figure) and `Answer` (the error, a word), each only when the
   snapshot has it; then the primary `lg` button at its label's width, left aligned.
7. **Loading and `PopoverFallback`:** on the ground, laid out as today.
8. **The fold** (§ 3): after the paddings above, re-derive the four constants and the per-row gap
   from the classes, with a comment that names each class they stand for, and keep the two
   existing fold stories (`Folded`, `BusyBeyondCap`) folding at a stable count.

Nothing sits between the two widths. Enlarged text grows every row; nothing is cut.

## 7. Out of scope

- What the popover shows, its order and its words (`popover.md`).
- The ⋯ menu and the Limits view: both keep their look and only gain the card's ground.
- The dashboard, Settings and the daemon's own pages: they keep `--bg` and their cards.
- The tray icon, the popover's window size and its beak's position (`desktop/src-tauri`).
- A sentence at the top of the card.

## 8. Where the build departs from the reference images

The artboards were drawn by hand before the build. Acceptance on 2026-12-31 compared every state
with them; a review should not flag the build for these, each decided there:

- **The gauge column is 280 px, not 240.** At the drawn type sizes (a 13 px name, a 12 px mono
  figure, the chevron) the 240 px column cut the binding gate to "Mem… binds" and lost the name
  of a CPU gate that is not in force ("3.0 / 8.0 cores, not gated"). The words are `popover.md`'s
  and the sizes are the design's, so the column gave way: `--width-gauge-col` is 280 px and the
  jobs column 340, which is still wider than the 308 px card that already draws job groups.
- **Leading is the theme's.** The artboards set tighter line heights than the type scale has
  (an attention row is 52 px there and 59.5 built; a gate 44 and 47.5; a VM row 28 and 31.5; a
  fact line 20 and 22.5; a job line 24 and 26). The build uses the scale's own, and no leading
  token was added for one surface.
- **The header is today's:** a 16 px logo and the ⋯ button in `fg`. The artboards drew a 20 px
  logo and a muted ⋯; § 6 keeps the header as it was but for its hairline. Dismiss is the kit's
  ghost icon button, in `fg`, where the artboards drew it muted.
- **A group's pips, age and chevron stay on its name's line** when a note line follows, so ages
  line up down the column (§ 5). The artboards centred them across both lines.
- **A finished job line reads "done"**, the product's word; the artboards wrote "passed".
- **The product's name keeps its lower case** at the start of a line ("faber 0.3.13 installs when
  idle"): `titleAndLine` capitalises a plain first word, and `faber` is the exception.
- **A text button under a line of text starts on the text column** ("Adjust limits", "Show
  changes", Cancel, "Restore all"): its wrapper takes `-ml-md` against the button's own padding.
- **Stories use the product's fixtures,** so names and figures differ from the artboards' data.
