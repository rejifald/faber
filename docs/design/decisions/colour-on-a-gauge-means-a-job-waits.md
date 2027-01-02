---
title: Colour on a gauge means a job waits
type: ddr
status: accepted
decided: 2026-12-25, owner
applies-to: the tray popover's gauges (`ui/src/blocks/GaugeBar.tsx`, drawn through `GateRow` in `ui/src/screens/Popover.tsx`)
---

# Colour on a gauge means a job waits

## Decision

- **The binding gate is marked in strong ink.** The gate that limits the next job keeps its name
  with "binds" after it, semibold in `--fg-strong`, and its bar fills in `--fg`.
- **Amber only while a claim is parked there.** Then the caption and the fill are `--amber`. It
  is the only colour a gauge takes.
- **No gauge takes the accent.** A gate that does not bind stays `--muted`, and a CPU gate that
  is not gated stays `--faint`.
- **The fit mark shows on any fill.** The 2 px tick is `--fg-strong` over the track and is cut
  out of the fill in `--bg` once the fill passes it.

## Why

The binding gate used to take the accent while nothing waited and amber while something did.
faber's accent is amber, so the two were one hue: `--accent-text` `#9c5d07` against `--amber`
`#936200` in light (1.00:1), `--accent` `#f5a524` against `--amber` `#e3a72f` in dark (1.05:1).
Rendered side by side, the `Screens/Popover` stories Running and Waiting could not be told apart
by their gauges, and whether something waits is what the gauges are opened for.

On a healthy idle card "Memory binds" at `0.0 / 8.0 GiB` was the only coloured thing, and it read
as a warning. A healthy popover is calm ([guidelines](../guidelines.md) § Layouts).

The tick was `--fg-strong` on every fill. In dark that is 1.88:1 on the accent fill and 1.97:1 on
amber, under the 3:1 a UI mark needs, and on the new `--fg` fill in light it would be 1.18:1. Cut
out in `--bg` it holds 3.09:1 or more on every fill in both themes (the lowest is the not-gated
`--faint` fill in light).

## Considered and not adopted

- **Keep the accent, and mark the binding gate only while jobs run**: idle becomes calm, but
  running and waiting still share a hue.
- **A second hue for waiting**: red means faber's own fault
  ([anatomy](../popover/anatomy.md) § 2, amended 2026-11-01), and any other colour is a new role
  in both theme blocks for one mark.
- **Mark the binding gate by its caption alone**, its bar `--muted` like the rest: the bar is
  what a glance lands on, and it would no longer say which gate binds.

## Enforcement

- **component: `GaugeBar`** (`ui/src/blocks/GaugeBar.tsx`): `fillTone` and `captionTone` choose
  every gauge's tone from its `GaugeModel`. A screen passes the model and cannot set a colour.
- **gate: `ui/scripts/popover.test.mjs`**, "a gauge takes colour only while a job waits": renders
  the bar for a plain, a binding and a waiting gate, and refuses the accent on all three and
  amber on the first two. Its scope is the one component above.
- **review:** a new mark on the popover that has a binding state is asked "does colour here mean
  a job waits?".

## Sweep

- **Old shape:** a gauge's binding state drawn in the accent (`fill-accent` or
  `text-accent-text` chosen by `bind`).
- **Search:** `git grep -n -E "fill-accent|text-accent-text" -- ui/src/blocks ui/src/screens ui/src/kit ':!*.stories.tsx'`
  and `git grep -n "bind ===" -- ui/src`, at `07a7371`. They find `ui/src/blocks/GaugeBar.tsx:9`
  and `:11`, the gauge this record came from.
- **Hits:**
  - `ui/src/blocks/GaugeBar.tsx:9`, `:11`: mechanical, fixed here.
  - `ui/src/blocks/GaugeBar.stories.tsx:30`, [`popover.md`](../popover.md) § Hero,
    [`popover/anatomy.md`](../popover/anatomy.md) § 5 Gauge bar and
    [guidelines](../guidelines.md) § Colour, which described the accent: mechanical, fixed here.
  - No other match is a gauge's binding state: the rest are links, selection marks, the changed
    and unsaved notes in Settings, a run's setup phase (`ui/src/kit/PhaseBar.tsx:31`) and the
    Memory view's rail (`ui/src/blocks/BudgetRail.tsx:72`, `:75`), which fills what jobs reserve
    in the accent and has no binding state. This record does not bind them.

## Sources

- Before and after rendered from the `Screens/Popover` stories Idle with a VM up, Running and
  Waiting, light and dark; the owner picked it on 2026-12-25.
- [`popover.md`](../popover.md) § Hero: how the binding gate is chosen, unchanged.
