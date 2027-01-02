// A read made on request (the Jobs view, a run's phases) mounted with react-dom in jsdom: it fails
// once, says why with Retry beside it, and Retry reads again
// (docs/design/decisions/every-screen-ships-four-states.md). A story can draw the failed state;
// only a mounted tree can press the button.
import assert from 'node:assert/strict';
import { join } from 'node:path';
import { after, afterEach, before, test } from 'node:test';
import { JSDOM } from 'jsdom';
import { createServer } from 'vite';

const ui = join(import.meta.dirname, '..');
const { window } = new JSDOM('<!doctype html><html><body></body></html>', { pretendToBeVisual: true, url: 'http://localhost/' });
const { document } = window;

// The globals react-dom and Base UI read, set before either loads.
for (const key of [
  'window',
  'document',
  'navigator',
  'Node',
  'Element',
  'HTMLElement',
  'SVGElement',
  'Event',
  'KeyboardEvent',
  'MouseEvent',
  'FocusEvent',
  'MutationObserver',
  'getComputedStyle',
  'requestAnimationFrame',
  'cancelAnimationFrame',
  'DocumentFragment',
  'ShadowRoot',
]) {
  Object.defineProperty(globalThis, key, { value: window[key], configurable: true, writable: true });
}
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
class Observer {
  observe() {}
  unobserve() {}
  disconnect() {}
}
window.ResizeObserver = globalThis.ResizeObserver = Observer;
window.IntersectionObserver = globalThis.IntersectionObserver = Observer;
window.matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {}, addListener() {}, removeListener() {} });
window.PointerEvent ??= window.MouseEvent;
globalThis.PointerEvent = window.PointerEvent;

let server;
let React;
let act;
let createRoot;
let Jobs;
let RunPhases;
let fx;

before(async () => {
  React = await import('react');
  ({ act } = React);
  ({ createRoot } = await import('react-dom/client'));
  server = await createServer({ root: ui, configFile: false, logLevel: 'silent', appType: 'custom', server: { middlewareMode: true, hmr: false } });
  ({ Jobs } = await server.ssrLoadModule('/src/screens/Jobs.tsx'));
  ({ RunPhases } = await server.ssrLoadModule('/src/blocks/RunPhases.tsx'));
  fx = await server.ssrLoadModule('/src/dashboard/fixtures.ts');
});
after(() => server?.close());

let root;
let host;
afterEach(async () => {
  if (root) await act(async () => root.unmount());
  host?.remove();
  root = host = undefined;
});

async function mount(element) {
  host = document.body.appendChild(document.createElement('div'));
  root = createRoot(host);
  await act(async () => root.render(element));
  await act(async () => {});
}
const retry = () => [...host.querySelectorAll('button')].find((b) => b.textContent.trim() === 'Retry');
const press = (el) => act(async () => el.dispatchEvent(new window.MouseEvent('click', { bubbles: true })));
/** A loader that rejects the first `failures` calls and answers `value` after, counting its calls. */
function flaky(value, failures = 1) {
  const calls = { n: 0 };
  const load = async () => {
    calls.n += 1;
    if (calls.n <= failures) throw new Error('faber answered 500');
    return value;
  };
  return { load, calls };
}

test('a failed Jobs read says why, and Retry reads it again', async () => {
  const { load, calls } = flaky(fx.jobsWeek);
  await mount(React.createElement(Jobs, { load }));
  assert.match(host.querySelector('[role="alert"]').textContent, /Could not read the jobs: faber answered 500/);
  assert.ok(retry(), 'the failed read offers Retry');
  assert.equal(host.querySelector('table'), null, 'no table is drawn from a failed read');

  await press(retry());
  await act(async () => {});
  assert.equal(calls.n, 2, 'Retry read again');
  assert.equal(host.querySelector('[role="alert"]'), null, 'the error is gone');
  assert.ok(host.querySelector('table'), 'the classes table is drawn');
});

test('a Jobs read that fails again keeps its error and its Retry', async () => {
  const { load, calls } = flaky(fx.jobsWeek, 2);
  await mount(React.createElement(Jobs, { load }));
  await press(retry());
  await act(async () => {});
  assert.equal(calls.n, 2);
  assert.match(host.querySelector('[role="alert"]').textContent, /faber answered 500/);
  assert.ok(retry());
});

test('a failed read of a run’s phases says why, and Retry reads it again', async () => {
  const { load, calls } = flaky(fx.runFootprint);
  await mount(React.createElement(RunPhases, { runner: 'faber-docker-1', load }));
  assert.match(host.querySelector('[role="alert"]').textContent, /Could not read this run’s phases: faber answered 500/);

  await press(retry());
  await act(async () => {});
  assert.equal(calls.n, 2, 'Retry read again');
  assert.equal(host.querySelector('[role="alert"]'), null, 'the error is gone');
  assert.equal(retry(), undefined, 'a read that answered has nothing to retry');
});
