# Design profile — faber

Where faber keeps its design system. The rules themselves live in
[`docs/design/guidelines.md`](../docs/design/guidelines.md) and are never copied here.

## Tokens

- **Colour:** `desktop/src/tokens.css`, the one source for every surface (ADR-0037). Names are
  roles (`--bg`, `--surface`, `--fg-strong`, `--muted`, `--accent-text` …), each with a light and
  a dark value. A new colour is a new role in both blocks.
- **Scales:** `ui/src/theme/theme.css`: spacing `3xs`–`4xl` (2–32 px), radius `xs`–`lg`, type
  `caption` 11, `small` 12, `body` 13, `title` 15, `display` 20, the control ladder
  (`control-sm|md|lg`, `icon-sm|md|lg`) and named layout sizes (`w-popover`, `w-age` …).
- **A design value becomes a class** of that theme: `text-small text-muted`, `px-xl`, `rounded-md`.
- **Forbidden:** a colour literal outside `tokens.css` (`tests/design_tokens.rs`), an arbitrary
  value such as `p-[7px]`, a raw `<button>`, and `className` on a kit part (ESLint,
  `ui/eslint-rules/`).

## Component libraries

| Path | Scope |
|---|---|
| `ui/src/kit/` (barrel `index.ts`) | controls and primitives on the control ladder |
| `ui/src/blocks/` | parts of a screen, one file each, no barrel |
| `ui/src/screens/` | whole screens: `Popover`, `Dashboard`, `Settings` and their views |
| `ui/src/popover/`, `ui/src/dashboard/`, `ui/src/settings/` | the models screens draw from |

## Where a new component goes

A control any screen could use goes in `kit/` and is exported from its barrel; a part of one
surface goes in `blocks/`. Either gets a `.stories.tsx` with one story per state (ADR-0043), and
`docs/design/catalog.md` is regenerated (`npm run catalog`).

## Test harnesses

Run from `ui/`. `npm ci` first; there is no hook to install.

| Harness | Command | Covers |
|---|---|---|
| unit and render | `npm test` (`node --test scripts/*.test.mjs`) | models, rendered markup, design rules and records |
| types and bundles | `npm run build` | `tsc`, then both entries |
| design lint | `npm run lint` | tokens only, kit only, no arbitrary values |
| catalogue | `npm run catalog:check` | `docs/design/catalog.md` matches the code |
| stories | `npm run storybook:build` | every story builds |
| tokens | `cargo test --test design_tokens` | colour literals and contrast, from the repo root |

There are no visual baselines: a look is checked against reference images by a reviewer.

## Breakpoints and artboard viewports

- The popover card is 308 px, or 620 px while job groups show. Nothing in between.
- The dashboard: `narrow` 640 px, `wide` 1280 px.

## Language and content

English. No `·` or `•` between facts; values in mono. See `guidelines.md` § Copy.

## Design docs home

`docs/design/`: `guidelines.md` (the rules), `decisions/` (one record per design decision),
`<surface>.md` and `<surface>/anatomy.md` (the build contracts), `<surface>/reference/` (frozen
images), `catalog.md` (generated).

## Capturing the current state

`npm run storybook` in `ui/` (port 6006). `Screens/Popover` has a story per state; the toolbar's
Theme switch sets light or dark, or `&globals=scheme:dark` on an `iframe.html?id=…` address.

## Frozen vs free, per surface

| Surface | Frozen | Free |
|---|---|---|
| Popover | content and order (`popover.md`), no headline, the two widths, the amber accent | how rows are drawn |
| Dashboard, Settings | navigation, the four states of a view, the accent as a mark | layout inside a view |
