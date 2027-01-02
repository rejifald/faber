// Design decisions held by a scan of the sources (docs/design/decisions/): the cheapest gate for a
// shape that a type check cannot see and no single component owns. Each scan is a function over
// text, tested below on a made-up break, so a pass on the tree means the tree holds.
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join, relative } from 'node:path';
import { test } from 'node:test';

const src = join(import.meta.dirname, '../src');
const walk = (dir) =>
  readdirSync(dir, { withFileTypes: true }).flatMap((e) => (e.isDirectory() ? walk(join(dir, e.name)) : e.name.endsWith('.tsx') ? [join(dir, e.name)] : []));
const files = walk(src).map((path) => ({ name: relative(src, path), text: readFileSync(path, 'utf8') }));
const isStory = (name) => name.endsWith('.stories.tsx');
const hits = (scan, list = files) => list.flatMap((f) => scan(f.text).map((line) => `${f.name}:${line}`));
const indent = (line) => line.length - line.trimStart().length;

/** the-accent-is-a-mark-never-a-surface: the lines that fill a box with the accent wash. */
function accentWashes(text) {
  return text
    .split('\n')
    .map((line, i) => (/\bbg-accent-soft\b/.test(line) ? i + 1 : 0))
    .filter(Boolean);
}
// A badge is a mark the size of its word, not a surface: the one part that may take the wash.
const WASH_ALLOWED = ['kit/StatusBadge.tsx'];

/**
 * a-row-of-buttons-wraps-and-never-shares-equal-widths: the lines that set a flex row which cannot
 * wrap and holds two or more buttons as direct children, or is the slot a caller fills with them.
 */
function unwrappedButtonRows(text) {
  const lines = text.split('\n');
  const out = [];
  lines.forEach((line, i) => {
    const classes = /className=[{"'`]+([^>]*)/.exec(line)?.[1] ?? '';
    if (!/(^|[\s"'`{])flex([\s"'`}]|$)/.test(classes) || /flex-wrap|flex-col/.test(classes)) return;
    if (/>\{actions\}</.test(line)) return void out.push(i + 1);
    // A `className` on a line of its own sits one step inside its tag, whose children start after the `>`.
    const ownTag = /^\s*(\{[^<]*)?</.test(line);
    const at = ownTag ? indent(line) : indent(line) - 2;
    let from = i + 1;
    if (!ownTag) {
      while (from < lines.length && !/^\/?>$/.test(lines[from].trim())) from += 1;
      if (lines[from]?.trim() !== '>') return;
      from += 1;
    }
    let buttons = 0;
    // The last direct child seen: a button one step deeper counts only inside a condition (`{ok && (`).
    let child = '';
    for (const below of lines.slice(from)) {
      if (!below.trim()) continue;
      const depth = indent(below);
      if (depth <= at) break;
      if (depth === at + 2) child = below.trim();
      if (!/^\s*(\{[^<]*)?<(Button|SplitButton)\b/.test(below)) continue;
      if (depth === at + 2 || (depth === at + 4 && /^[{)]/.test(child) && !child.includes('<'))) buttons += 1;
    }
    if (buttons >= 2) out.push(i + 1);
  });
  return out;
}
// The page header's slot holds one control (a search field, a window picker), never a row of buttons.
const SLOT_ALLOWED = ['blocks/PageHeader.tsx'];

/** every-screen-ships-four-states: the lines that report a failed read and offer no Retry. */
function deadEndReads(text) {
  const lines = text.split('\n');
  return lines.map((line, i) => (/Could not read/.test(line) && !lines.slice(i, i + 16).some((l) => /\bRetry\b/.test(l)) ? i + 1 : 0)).filter(Boolean);
}

test('the accent wash fills no row, card or region', () => {
  assert.deepEqual(hits(accentWashes, files.filter((f) => !WASH_ALLOWED.includes(f.name))), []);
  assert.ok(hits(accentWashes).length > 0, 'the scan still finds the badge it allows');
});

test('a row of buttons can wrap', () => {
  assert.deepEqual(hits(unwrappedButtonRows, files.filter((f) => !isStory(f.name) && !SLOT_ALLOWED.includes(f.name))), []);
  assert.deepEqual(hits(unwrappedButtonRows, files.filter((f) => SLOT_ALLOWED.includes(f.name))).length, 1, 'the scan still finds the slot it allows');
});

test('a failed read offers Retry', () => {
  const screens = files.filter((f) => !isStory(f.name));
  assert.deepEqual(hits(deadEndReads, screens), []);
  assert.ok(screens.some((f) => /Could not read/.test(f.text)), 'the scan still finds a failed read');
});

test('the scans name a break', () => {
  assert.deepEqual(accentWashes('<li className="flex bg-accent-soft p-sm">\n<li className="bg-surface-2">'), [1]);
  const row = (classes) => `<div className="${classes}">\n  <Button>Cancel</Button>\n  {ok && <Button variant="primary">Save</Button>}\n</div>`;
  assert.deepEqual(unwrappedButtonRows(row('flex items-center gap-sm')), [1]);
  assert.deepEqual(unwrappedButtonRows(row('flex flex-wrap items-center gap-sm')), []);
  assert.deepEqual(unwrappedButtonRows(row('flex flex-col gap-sm')), []);
  assert.deepEqual(unwrappedButtonRows('<div className="flex items-center">\n  <p>One</p>\n  <Button>Undo</Button>\n</div>'), [], 'one button is not a row of them');
  assert.deepEqual(unwrappedButtonRows('<div className="flex">\n  <div>\n    <Button>A</Button>\n    <Button>B</Button>\n  </div>\n</div>'), [], 'only direct children count');
  assert.deepEqual(unwrappedButtonRows('<div className="flex">\n  {a && (\n    <Button>A</Button>\n  )}\n  {b && (\n    <Button>B</Button>\n  )}\n</div>'), [1], 'a button behind a condition is a direct child');
  assert.deepEqual(unwrappedButtonRows('{actions && <div className="flex justify-end gap-sm">{actions}</div>}'), [1], 'a slot for the caller\'s buttons');
  assert.deepEqual(unwrappedButtonRows('<div\n  role="region"\n  className="flex items-center gap-lg"\n>\n  <p>Two changes</p>\n  <Button>Discard</Button>\n  <Button>Save</Button>\n</div>'), [3], 'a className on its own line');
  assert.deepEqual(deadEndReads('<p role="alert">Could not read the jobs: {e}</p>'), [1]);
  assert.deepEqual(deadEndReads('<p role="alert">Could not read the jobs: {e}</p>\n<Button onClick={retry}>Retry</Button>'), []);
});
