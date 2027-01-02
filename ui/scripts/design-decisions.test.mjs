// The design decision records (docs/design/decisions/), held to the shape the design review reads
// (decisions/README.md): a slug for a file name, the frontmatter, the six sections, an Enforcement
// whose every item names its kind, an accepted record's sweep, and a link from the guidelines to
// every accepted record. The checker is tested on broken records too, so a pass means something.
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';

const ui = join(import.meta.dirname, '..');
const dir = join(ui, '../docs/design/decisions');
const guidelines = readFileSync(join(ui, '../docs/design/guidelines.md'), 'utf8');
const readme = readFileSync(join(dir, 'README.md'), 'utf8');
const files = readdirSync(dir)
  .filter((f) => f !== 'README.md')
  .sort();

const KEYS = ['title', 'type', 'status', 'decided', 'applies-to'];
const SECTIONS = ['Decision', 'Why', 'Considered and not adopted', 'Enforcement', 'Sweep', 'Sources'];
const KINDS = ['gate', 'component', 'review'];
const SWEEP_PARTS = ['Old shape', 'Search', 'Hits'];
const SLUG = /^[a-z]+(-[a-z0-9]+)+\.md$/;

/** The frontmatter's keys and values, or null when the file does not open with one. */
function frontmatter(text) {
  const m = /^---\n([\s\S]*?)\n---\n/.exec(text);
  if (!m) return null;
  return Object.fromEntries(
    m[1]
      .split('\n')
      .map((line) => /^([a-z-]+):\s*(.*)$/.exec(line))
      .filter(Boolean)
      .map(([, key, value]) => [key, value.trim()]),
  );
}

/** Each `## ` section's body by its heading, in the order written. */
function sections(text) {
  const parts = text.split(/^## /m).slice(1);
  return new Map(parts.map((p) => [p.slice(0, p.indexOf('\n')).trim(), p.slice(p.indexOf('\n') + 1).trim()]));
}

/** A link to a record, as the guidelines write it. */
const linked = (file, from) => from.includes(`](decisions/${file})`);

/** What is wrong with one record, a sentence each; empty when it holds. */
function problems(file, text, { all = files, from = guidelines } = {}) {
  const out = [];
  if (!SLUG.test(file)) out.push('the file name is a slug that states the decision, with no number');

  const fm = frontmatter(text);
  if (!fm) return [...out, 'it opens with frontmatter'];
  for (const key of KEYS) if (!fm[key]) out.push(`frontmatter has \`${key}\``);
  if (fm.type !== 'ddr') out.push('`type` is `ddr`');
  if (fm.decided && !/^\d{4}-\d{2}-\d{2}, \S/.test(fm.decided)) out.push('`decided` is a date, then who decided');

  const status = fm.status ?? '';
  const successor = /^superseded by ([a-z0-9-]+)$/.exec(status)?.[1];
  if (status !== 'proposed' && status !== 'accepted' && !successor) {
    out.push('`status` is `proposed`, `accepted` or `superseded by <slug>`');
  }
  if (successor && (`${successor}.md` === file || !all.includes(`${successor}.md`))) {
    out.push('the record it is superseded by exists');
  }

  const h1 = /^# (.+)$/m.exec(text)?.[1].trim();
  if (fm.title && h1 !== fm.title) out.push('the heading repeats the title');

  const body = sections(text);
  const found = [...body.keys()].filter((name) => SECTIONS.includes(name));
  for (const name of SECTIONS) {
    if (!body.get(name)) out.push(`it has a \`## ${name}\` section with something in it`);
  }
  if (found.join('|') !== SECTIONS.filter((name) => body.has(name)).join('|')) out.push('its sections keep their order');

  const items = (body.get('Enforcement') ?? '').split('\n').filter((line) => line.startsWith('- '));
  if (body.get('Enforcement') && items.length === 0) out.push('Enforcement lists at least one item');
  for (const item of items) {
    if (!KINDS.some((kind) => item.startsWith(`- **${kind}:`))) {
      out.push(`an Enforcement item names its kind (${KINDS.join(', ')}): ${item.slice(0, 48)}`);
    }
  }

  if (status === 'accepted') {
    const sweep = body.get('Sweep') ?? '';
    for (const part of SWEEP_PARTS) {
      if (!sweep.includes(`**${part}:**`)) out.push(`an accepted record's Sweep gives its ${part.toLowerCase()}`);
    }
    if (!/\*\*Search:\*\*[^\n]*`[^`]+`/.test(sweep)) out.push("an accepted record's Sweep quotes the search it ran");
    if (!linked(file, from)) out.push('the guidelines link an accepted record');
  }
  return out;
}

test('every design decision record holds the shape the design review reads', () => {
  assert.ok(files.length > 0, 'the folder holds records');
  for (const file of files) {
    assert.deepEqual(problems(file, readFileSync(join(dir, file), 'utf8')), [], file);
  }
});

test('every record the guidelines link exists', () => {
  const links = [...guidelines.matchAll(/\]\(decisions\/([^)#]+)/g)].map((m) => m[1]);
  assert.ok(links.length > 0, 'the guidelines link records');
  for (const link of links) assert.ok(link === 'README.md' || files.includes(link), link);
});

test('the folder page links no record: the listing is the index', () => {
  for (const file of files) assert.ok(!readme.includes(`](${file})`), file);
});

// A record that holds, and one break at a time: the checker must name each.
const GOOD = `---
title: Rows open on a press
type: ddr
status: accepted
decided: 2026-01-01, owner
applies-to: the dashboard's lists
---

# Rows open on a press

## Decision

A row opens on a press.

## Why

A trailing button was missed.

## Considered and not adopted

- **A trailing button**: it was missed.

## Enforcement

- **component: \`Row\`**: the one row.

## Sweep

- **Old shape:** a row with a trailing button.
- **Search:** \`git grep -n "RowButton"\`, across the dashboard.
- **Hits:** none left.

## Sources

- The owner, 2026-01-01.
`;
const NAME = 'rows-open-on-a-press.md';
const where = { all: [NAME, 'other-rule.md'], from: `([DDR](decisions/${NAME}))` };
const broken = (change, file = NAME, ctx = where) => problems(file, change(GOOD), ctx).join('\n');

test('the checker passes a record that holds', () => {
  assert.deepEqual(problems(NAME, GOOD, where), []);
});

test('the checker names a numbered or one-word file name', () => {
  assert.match(broken((t) => t, '0004-rows.md'), /file name/);
  assert.match(broken((t) => t, 'rows.md'), /file name/);
});

test('the checker names missing or wrong frontmatter', () => {
  assert.match(broken((t) => t.replace(/^---\n/, '')), /opens with frontmatter/);
  assert.match(broken((t) => t.replace("applies-to: the dashboard's lists\n", '')), /`applies-to`/);
  assert.match(broken((t) => t.replace('type: ddr', 'type: adr')), /`type` is `ddr`/);
  assert.match(broken((t) => t.replace('decided: 2026-01-01, owner', 'decided: last week')), /`decided`/);
  assert.match(broken((t) => t.replace('status: accepted', 'status: done')), /`status`/);
  assert.match(broken((t) => t.replace('# Rows open on a press', '# Rows')), /heading repeats/);
});

test('the checker follows a superseded record to its successor', () => {
  const superseded = (slug) => (t) => t.replace('status: accepted', `status: superseded by ${slug}`);
  assert.equal(broken(superseded('other-rule')), '');
  assert.match(broken(superseded('no-such-rule')), /superseded by exists/);
  assert.match(broken(superseded('rows-open-on-a-press')), /superseded by exists/);
});

test('the checker names a missing, empty or misplaced section', () => {
  assert.match(broken((t) => t.replace('## Why\n\nA trailing button was missed.\n\n', '')), /`## Why`/);
  assert.match(broken((t) => t.replace('A trailing button was missed.\n', '')), /`## Why`/);
  assert.match(
    broken((t) => t.replace('## Why\n\nA trailing button was missed.\n\n', '').replace('## Sources', '## Why\n\nA trailing button was missed.\n\n## Sources')),
    /keep their order/,
  );
});

test('the checker names an Enforcement item with no kind', () => {
  assert.match(broken((t) => t.replace('- **component: `Row`**', '- `Row`')), /names its kind/);
  assert.match(broken((t) => t.replace('- **component: `Row`**: the one row.', 'The one row.')), /at least one item/);
});

test('the checker holds an accepted record to its sweep and its link, and a proposed one to neither', () => {
  assert.match(broken((t) => t.replace('- **Hits:** none left.\n', '')), /gives its hits/);
  assert.match(broken((t) => t.replace('`git grep -n "RowButton"`', 'a grep')), /quotes the search/);
  assert.match(broken((t) => t, NAME, { ...where, from: '' }), /guidelines link/);
  const proposed = (t) => t.replace('status: accepted', 'status: proposed').replace(/- \*\*Search:.*\n/, '');
  assert.equal(broken(proposed, NAME, { ...where, from: '' }), '');
});
