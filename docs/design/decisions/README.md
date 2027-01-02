# Design decision records

A design decision record (DDR) is the record of one decision about how faber looks or behaves on
screen: what was decided, why, what else was considered, and what holds the line. It is the design
counterpart of an [ADR](../../adrs/), and the two do not overlap:

- **A DDR** decides a visual or interaction rule: a pattern, a state, a mark, a layout, a copy
  shape. It binds every surface it names: the tray popover, the dashboard, the daemon's own pages.
- **An ADR** decides structure: where code lives, what talks to what, a data or wire contract, the
  stack the UI is built on. A DDR that needs a structural change links the ADR for it instead of
  deciding it.
- **[`../guidelines.md`](../guidelines.md)** states each rule in force in a line or two and links
  its DDR. Someone applying a rule reads the guidelines; someone wanting to change one reads the
  DDR first.
- **A spec or anatomy** (`../popover.md`, `../<surface>/anatomy.md`) is the detailed contract a
  build follows: tokens, sizes, props. A DDR names it and does not repeat it.

Design decisions taken before DDRs existed stay where they are: ADR-0037 to ADR-0045, and the
owner decisions dated inside the guidelines, `popover.md` and the anatomies. A DDR is written for
one when it is next changed, or when a surface needs its reasoning in one place.

## The design review reads them

The design review reads a UI pull request against the guidelines and against every accepted DDR
whose **applies-to** names a surface the pull request touches. An accepted DDR binds like a
guideline: a pull request whose UI visibly contradicts one fails, unless the same pull request
changes or supersedes that DDR. Changing a design decision is the owner's call, never a
reviewer's default.

## Writing one

- **File name:** a slug that states the decision, with no number:
  `colour-on-a-gauge-means-a-job-waits.md`, not `0004-gauges.md`. Slugs cannot collide between
  branches, and a link reads as the rule it points to.
- **English, and short.** One decision per record; a record that needs a table of contents is a
  spec.
- **Status:** `proposed` (in a pull request, not yet binding), `accepted`, or
  `superseded by <slug>`. A superseded record stays, with the link, so the history reads.
- **Link it from the guidelines** in the same pull request, from the rule it decides, as
  `([DDR](decisions/<slug>.md))`. There is no list of records to add it to: see
  [Finding one](#finding-one).
- **Accept it with its sweep.** The pull request that accepts or changes a DDR fills its
  **Sweep** section: the old shape by mechanism (component, class set, copy pattern), the search,
  run across every surface in **applies-to**, which must find the screen the DDR was written
  from, and every hit as `file:line`, _mechanical_ (fixed in that pull request or a linked
  follow-up) or _needs a call_ (a linked owner decision or issue). The design review fails a DDR
  without one: a search that cannot find the screen it came from proves nothing.
- **Name each Enforcement item's kind:** _gate_ (a lint rule, test or catalogue check; its scope
  must cover every path in **applies-to**), _component_ (one kit part or block owns the shape,
  and the sweep searches for hand-written bypasses), or _review_ (needs screens read or
  rendered). A review-only DDR also names the cheapest follow-up gate, or says why none fits.

```markdown
---
title: <the decision, as a sentence>
type: ddr
status: accepted
decided: <YYYY-MM-DD>, <who>
applies-to: <surfaces and components>
---

# <the decision, as a sentence>

## Decision

<The rule, in one paragraph or a short list a reviewer can check a diff against.>

## Why

<The problem it solves, and the evidence: a measurement, a capture, a bug.>

## Considered and not adopted

- **<option>**: <why not>.

## Enforcement

- **<gate | component | review>: <the gate, test, lint rule or component>**: <what it checks;
  for a gate, that its scope covers every surface above>.

## Sweep

- **Old shape:** <by mechanism, not by screen>.
- **Search:** `<command>`, across <surfaces>. It finds <the screen this DDR came from>.
- **Hits:** `<file:line>`: mechanical, fixed here | mechanical, <follow-up pull request> |
  needs a call, <decision or issue>.

## Sources

- <spec, anatomy, capture, issue or pull request>
```

## Adopting a record from another product

The owner keeps design decision records in other products too, and a rule decided there is not
decided again here. When one fits faber, it is adopted with a record of faber's own: the same
slug where the decision is the same, the decision restated in faber's terms, what faber adapts,
and its own Enforcement and Sweep over faber's surfaces. Reviewers read only this folder, so a
link alone binds nothing.

Under **Sources** such a record says "the owner's record of the same slug in another product",
with the date it was decided there. It never names that product, quotes its screens or copies
its examples ([`AGENTS.md`](../../../AGENTS.md) § Never publish).

## Finding one

This folder's listing is the index; nothing else lists the records, so a new record edits no file
another record's pull request edits, apart from the one rule it decides in the guidelines. A
record's file name states its decision, and its frontmatter gives the title, the status and where
it applies. `ui/scripts/design-decisions.test.mjs` checks the file names, the frontmatter and the
sections the design review reads, that the guidelines link every accepted record, and that this
page links none.
