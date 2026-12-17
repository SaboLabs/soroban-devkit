// Tests for deep-linking bundled examples with ?example=<name> (issue #517).
//
// Opening the playground with ?example=us_old loads that example without a
// click; an unknown or missing value loads nothing and shows no error.
// Clicking an example button updates the URL via history.replaceState, and
// uploading a file (or loading one from a URL) or pressing reset clears the
// parameter so a shared URL never claims to show a file it does not. Run:
//
//   node website/playground/tests/deep-link.test.mjs
//
// Requires Node >= 20 (uses the global `File` constructor in loadExample). No
// framework, no network: the DOM, worker, fetch, location, and history are
// stubbed. playground.js is a classic script with no exports, so each
// scenario re-runs it via node:vm against a fresh stub page (an import would
// be cached after the first load) to simulate separate page loads.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const playgroundSource = readFileSync(new URL('../playground.js', import.meta.url), 'utf8');

function makeEl() {
  const classes = new Set();
  const attrs = new Map();
  const children = [];
  const find = (selector) => {
    const attrName = selector.startsWith('[') ? selector.slice(1, -1).split('=')[0] : selector;
    for (const child of children) {
      if (child && child.attributes?.has(attrName)) return child;
      const nested = child?.querySelector?.(selector);
      if (nested) return nested;
    }
    return null;
  };
  const el = {
    className: '', hidden: false, textContent: '', value: '',
    style: {}, dataset: {},
    attributes: attrs, children,
    classList: {
      add: (c) => classes.add(c),
      remove: (c) => classes.delete(c),
      contains: (c) => classes.has(c),
    },
    addEventListener: () => {},
    setAttribute: (k, v) => attrs.set(k, v),
    prepend: (child) => children.unshift(child),
    appendChild: (child) => { children.push(child); if (child) child.parent = el; },
    focus: () => {},
    remove: () => { if (el.parent) el.parent.children.splice(el.parent.children.indexOf(el), 1); },
    querySelector: find,
  };
  let html = '';
  Object.defineProperty(el, 'innerHTML', {
    get: () => html,
    set: (value) => { html = value; if (value === '') children.length = 0; },
  });
  return el;
}

const tick = async (n = 10) => { for (let i = 0; i < n; i += 1) await new Promise((r) => setTimeout(r, 0)); };

// Fresh stub page at the given query string, then load playground.js into it.
async function loadPage(search) {
  const ids = ['dropzone', 'fileInput', 'urlForm', 'urlInput', 'candidateInput', 'candidateName',
    'filebar', 'fname', 'fmeta', 'status', 'errorBox', 'errorMsg', 'results', 'resetBtn', 'modeChip'];
  const els = new Map(ids.map((id) => [id, makeEl()]));
  els.get('errorBox').hidden = true;
  els.get('results').classList.add('hidden');

  const handlers = new Map();
  els.get('fileInput').addEventListener = (_, fn) => handlers.set('fileInput', fn);
  els.get('urlForm').addEventListener = (type, fn) => { if (type === 'submit') handlers.set('submitUrl', fn); };
  els.get('resetBtn').addEventListener = (_, fn) => handlers.set('reset', fn);
  const exampleBtns = ['us_old', 'us_new'].map((key) => ({
    dataset: { example: key },
    addEventListener: (_, fn) => handlers.set('btn:' + key, fn),
  }));

  globalThis.document = {
    getElementById: (id) => els.get(id),
    createElement: () => makeEl(),
    createTextNode: (t) => ({ textContent: t }),
    querySelectorAll: (sel) => (sel === '.example-btn' ? exampleBtns : []),
  };
  Object.defineProperty(globalThis, 'navigator',
    { value: { clipboard: { writeText: async () => {} } }, configurable: true, writable: true });

  const location = { href: 'https://example.test/playground/' + search };
  Object.defineProperty(location, 'search', { get: () => new URL(location.href).search });
  globalThis.location = location;
  const replaceCalls = [];
  globalThis.history = {
    replaceState: (state, title, url) => { replaceCalls.push(String(url)); location.href = String(url); },
  };

  const workers = [];
  class StubWorker {
    constructor() { this.onmessage = null; this.inspects = []; workers.push(this); }
    postMessage(msg) {
      if (msg.type === 'ping') {
        queueMicrotask(() => this.onmessage({ data: { id: 'boot', ok: true } }));
        queueMicrotask(() => this.onmessage({ data: { id: msg.id, ok: true, payload: { ready: true } } }));
      } else if (msg.type === 'inspect') {
        this.inspects.push({ id: msg.id, bytes: msg.bytes });
      }
    }
    answer(i) {
      const m = this.inspects[i];
      assert.ok(m, 'inspect ' + i + ' must exist');
      queueMicrotask(() => this.onmessage({
        data: {
          id: m.id, ok: true,
          payload: {
            duration_ms: 1,
            metadata: { hash: 'abc', size_bytes: 3, version: 1, exports: [], imports: [], custom_sections: [] },
            spec: null, spec_error: 'No `contractspecv0` section found.',
          },
        },
      }));
    }
  }
  globalThis.Worker = StubWorker;

  const fetches = [];
  globalThis.fetch = (url) => new Promise((resolve) => fetches.push({ url, resolve }));

  vm.runInThisContext(playgroundSource, { filename: 'playground.js' });
  await tick();

  return {
    els, handlers, location, replaceCalls, fetches,
    worker: workers[0],
    href: () => location.href,
    fname: () => els.get('fname').textContent,
    status: () => els.get('status').textContent,
    errorHidden: () => els.get('errorBox').hidden,
    clickExample: (key) => handlers.get('btn:' + key)(),
    reset: () => handlers.get('reset')({}),
    upload: (name) => {
      els.get('fileInput').files = [{
        name, size: 3, type: 'application/wasm',
        arrayBuffer: async () => new Uint8Array([4, 5, 6]).buffer,
      }];
      handlers.get('fileInput')();
    },
    submitUrl: (url) => {
      els.get('urlInput').value = url;
      handlers.get('submitUrl')({ preventDefault() {} });
    },
    // Resolve fetch i and answer the inspection it starts.
    async settleFetch(i, inspectIndex) {
      const exact = new Uint8Array([1, 2, 3]);
      fetches[i].resolve({ ok: true, status: 200, arrayBuffer: async () => exact.buffer });
      await tick();
      assert.equal(this.worker.inspects.length, inspectIndex + 1, 'fetch starts an inspection');
      this.worker.answer(inspectIndex);
      await tick();
      assert.ok(this.status().startsWith('inspection complete'), 'inspection completes');
    },
  };
}

// 1) Valid deep link: ?example=us_old loads and inspects without any click.
{
  const page = await loadPage('?example=us_old');
  assert.equal(page.fetches.length, 1, 'deep link fetches the bundled example');
  assert.equal(page.fetches[0].url, 'examples/us_old.wasm');
  assert.equal(page.href(), 'https://example.test/playground/?example=us_old');
  await page.settleFetch(0, 0);
  assert.equal(page.fname(), 'example: us_old.wasm (bundled)');
  assert.equal(page.errorHidden(), true, 'no error for a valid deep link');
}

// 2) Unknown value: loads nothing and shows no error. Inherited property
//    names are not example keys either.
for (const search of ['?example=does-not-exist', '?example=constructor']) {
  const page = await loadPage(search);
  assert.equal(page.fetches.length, 0, search + ' fetches nothing');
  assert.equal(page.worker.inspects.length, 0, search + ' inspects nothing');
  assert.equal(page.errorHidden(), true, search + ' shows no error');
  assert.equal(page.status(), '', search + ' leaves status untouched');
}

// 3) Missing value loads nothing; clicking an example updates the URL via
//    replaceState (preserving other params/hash), and upload / reset /
//    URL-load clear the parameter again.
{
  const page = await loadPage('?foo=bar#section');
  assert.equal(page.fetches.length, 0, 'no example param fetches nothing');

  page.clickExample('us_old');
  assert.equal(page.href(), 'https://example.test/playground/?foo=bar&example=us_old#section',
    'clicking an example writes ?example=<name> to the address bar');
  assert.ok(page.replaceCalls.length > 0, 'URL updated via history.replaceState');
  assert.equal(page.fetches[0].url, 'examples/us_old.wasm');
  await page.settleFetch(0, 0);

  page.upload('own.wasm');
  assert.equal(page.href(), 'https://example.test/playground/?foo=bar#section',
    'uploading a file clears the example parameter');
  await tick();
  page.worker.answer(1);
  await tick();
  assert.equal(page.fname(), 'own.wasm');

  page.reset();
  page.clickExample('us_new');
  assert.equal(page.href(), 'https://example.test/playground/?foo=bar&example=us_new#section');
  await page.settleFetch(1, 2);
  assert.equal(page.fname(), 'example: us_new.wasm (bundled)');

  page.reset();
  assert.equal(page.href(), 'https://example.test/playground/?foo=bar#section',
    'reset clears the example parameter');
  assert.equal(page.els.get('results').classList.contains('hidden'), true, 'reset hides results');

  page.clickExample('us_old');
  await page.settleFetch(2, 3);
  page.submitUrl('https://example.com/contracts/c.wasm');
  assert.equal(page.href(), 'https://example.test/playground/?foo=bar#section',
    'loading from a URL clears the example parameter');
  await page.settleFetch(3, 4);
  assert.equal(page.fname(), 'c.wasm (from URL)');
}

console.log('deep-link tests: OK');
