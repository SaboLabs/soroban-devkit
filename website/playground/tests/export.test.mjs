// Tests for exporting the playground inspection report (issue #514):
// Download JSON, Copy JSON, and Copy Markdown summary.
//
// Run with:
//
//   node website/playground/tests/export.test.mjs
//
// Requires Node >= 20. No framework, no network: the DOM, worker, Blob,
// object URLs, and clipboard are stubbed, and every export is asserted
// against the exact payload the stub worker returned.
import assert from 'node:assert/strict';

function makeEl(tagName = 'div') {
  const classes = new Set();
  const attrs = new Map();
  const listeners = new Map();
  const el = {
    tagName: tagName.toUpperCase(),
    hidden: false, textContent: '', value: '', href: '', download: '',
    style: {}, dataset: {}, attributes: attrs, children: [], parent: null,
    clicked: false,
    classList: {
      add: (c) => classes.add(c),
      remove: (c) => classes.delete(c),
      contains: (c) => classes.has(c),
    },
    addEventListener: (type, fn) => listeners.set(type, fn),
    click: () => { el.clicked = true; const fn = listeners.get('click'); if (fn) fn({}); },
    setAttribute: (k, v) => attrs.set(k, v),
    getAttribute: (k) => attrs.get(k),
    prepend: (child) => { el.children.unshift(child); if (child) child.parent = el; },
    appendChild: (child) => { el.children.push(child); if (child) child.parent = el; return child; },
    focus: () => {},
    remove: () => {
      if (el.parent) el.parent.children.splice(el.parent.children.indexOf(el), 1);
      el.parent = null;
    },
    querySelector: (selector) => findIn(el, selector),
  };
  Object.defineProperty(el, 'className', {
    get: () => [...classes].join(' '),
    set: (v) => { classes.clear(); String(v).split(/\s+/).filter(Boolean).forEach((c) => classes.add(c)); },
  });
  // Emulate the browser: assigning innerHTML replaces (here: clears) children.
  Object.defineProperty(el, 'innerHTML', {
    get: () => '',
    set: () => { el.children.length = 0; },
  });
  return el;
}

function matches(el, selector) {
  if (!el || typeof el !== 'object') return false;
  if (selector.startsWith('[')) {
    return el.attributes?.has(selector.slice(1, -1).split('=')[0]);
  }
  const [tag, cls] = selector.split('.');
  if (tag && el.tagName !== tag.toUpperCase()) return false;
  if (cls && !el.classList?.contains(cls)) return false;
  return Boolean(tag || cls);
}

function findIn(root, selector) {
  for (const child of root.children || []) {
    if (matches(child, selector)) return child;
    const nested = child?.querySelector?.(selector);
    if (nested) return nested;
  }
  return null;
}

function treeEls(root) {
  return [root, ...(root.children || []).flatMap((child) =>
    child && typeof child === 'object' ? treeEls(child) : [])];
}

const els = new Map();
const ids = ['dropzone', 'fileInput', 'urlForm', 'urlInput', 'candidateInput', 'candidateName', 'filebar', 'fname', 'fmeta', 'status',
  'errorBox', 'errorMsg', 'results', 'resetBtn', 'modeChip'];
for (const id of ids) els.set(id, makeEl());

const handlers = new Map();
els.get('dropzone').addEventListener = (type, fn) => { if (type === 'drop') handlers.set('drop', fn); };
els.get('candidateInput').addEventListener = (_, fn) => handlers.set('candidate', fn);
els.get('resetBtn').addEventListener = (_, fn) => handlers.set('reset', fn);

const created = [];
const exampleBtns = [
  { dataset: { example: 'us_old' }, addEventListener: (_, fn) => handlers.set('btn:us_old', fn) },
];
globalThis.document = {
  getElementById: (id) => els.get(id),
  createElement: (tag) => { const el = makeEl(tag); created.push(el); return el; },
  createTextNode: (t) => ({ textContent: t }),
  querySelectorAll: (sel) => (sel === '.example-btn' ? exampleBtns : []),
  body: makeEl('body'),
};

const pendingFetches = [];
globalThis.fetch = () => new Promise((resolve) => pendingFetches.push({ resolve }));

const workers = [];
class StubWorker {
  constructor() {
    this.onmessage = null;
    this.inspects = [];
    this.diffs = [];
    workers.push(this);
  }
  postMessage(msg) {
    if (msg.type === 'ping') {
      queueMicrotask(() => this.onmessage({
        data: { id: 'boot', ok: true, payload: { ready: true, version: '9.9.9' } },
      }));
      queueMicrotask(() => this.onmessage({
        data: { id: msg.id, ok: true, payload: { ready: true, version: '9.9.9' } },
      }));
      return;
    }
    if (msg.type === 'inspect') this.inspects.push({ id: msg.id, answered: false });
    if (msg.type === 'diff') this.diffs.push({ id: msg.id, answered: false });
  }
  answer(i, payload) {
    const m = this.inspects[i];
    assert.ok(m && !m.answered, 'inspect ' + i + ' must exist and be unanswered');
    m.answered = true;
    queueMicrotask(() => this.onmessage({ data: { id: m.id, ok: true, payload } }));
  }
  answerError(i, error) {
    const m = this.inspects[i];
    assert.ok(m && !m.answered, 'inspect ' + i + ' must exist and be unanswered');
    m.answered = true;
    queueMicrotask(() => this.onmessage({ data: { id: m.id, ok: false, error } }));
  }
  answerDiff(i, payload) {
    const m = this.diffs[i];
    assert.ok(m && !m.answered, 'diff ' + i + ' must exist and be unanswered');
    m.answered = true;
    queueMicrotask(() => this.onmessage({ data: { id: m.id, ok: true, payload } }));
  }
}
globalThis.Worker = StubWorker;

const clipboardWrites = [];
Object.defineProperty(globalThis, 'navigator', {
  value: { clipboard: { writeText: async (text) => { clipboardWrites.push(text); } } },
  configurable: true, writable: true,
});

const blobs = [];
globalThis.Blob = class StubBlob {
  constructor(parts, options) {
    this.parts = parts;
    this.type = options?.type;
    blobs.push(this);
  }
};
const revokedUrls = [];
URL.createObjectURL = () => 'blob:stub-export';
URL.revokeObjectURL = (url) => revokedUrls.push(url);

const payload = {
  duration_ms: 3.5,
  metadata: {
    hash: 'a'.repeat(64), size_bytes: 1234, version: 1,
    exports: [{ kind: 'function', name: 'transfer' }],
    imports: [], custom_sections: ['contractspecv0'],
    section_sizes: [{ name: 'code', size_bytes: 1000 }],
    contract_meta: [{ key: 'rsver', value: '1.88.0' }],
  },
  spec: {
    env_meta: { interface_version: 23 },
    functions: [
      { name: 'transfer', parameters: [{ name: 'to', type_: { name: 'address' } }], outputs: [] },
      { name: 'mint', parameters: [], outputs: [] },
    ],
    custom_types: [{ name: 'Point', kind: 'struct', members: [{ name: 'x' }] }],
    events: [{ name: 'Transfer' }],
  },
  spec_error: null,
};

const tick = async (n = 10) => { for (let i = 0; i < n; i += 1) await new Promise((r) => setTimeout(r, 0)); };
const dropFile = (name) => handlers.get('drop')({
  preventDefault() {},
  dataTransfer: {
    files: [{
      name, size: 1234, type: 'application/wasm',
      arrayBuffer: async () => new Uint8Array([1, 2, 3]).buffer,
    }],
  },
});
const exportButtons = () => treeEls(els.get('results'))
  .filter((el) => el.tagName === 'BUTTON' && el.classList?.contains('export-btn'));
const buttonByLabel = (label) => exportButtons().find((b) => b.textContent === label);

await import(new URL('../playground.js', import.meta.url).href);
await tick();
const worker = workers[0];

// 1) No export buttons before any inspection.
assert.deepEqual(exportButtons(), [], 'export buttons must be absent before inspection');

// 2) A successful inspection shows all three buttons.
dropFile('us_old.wasm');
await tick();
assert.equal(worker.inspects.length, 1, 'drop starts an inspection');
worker.answer(0, payload);
await tick();
assert.deepEqual(
  exportButtons().map((b) => b.textContent),
  ['Download JSON', 'Copy JSON', 'Copy Markdown summary'],
  'all three export buttons appear after a successful inspection',
);

// 3) Download JSON: the file parses and equals the worker payload plus the
//    file name, the sdkt version reported by the worker, and generated_by.
buttonByLabel('Download JSON').click();
await tick();
assert.equal(blobs.length, 1, 'download creates exactly one Blob');
assert.equal(blobs[0].type, 'application/json', 'download Blob is JSON');
const downloadedText = blobs[0].parts.join('');
const expectedExport = {
  ...payload,
  file_name: 'us_old.wasm',
  sdkt_version: '9.9.9',
  generated_by: 'Soroban DevKit Web Playground',
};
assert.deepEqual(JSON.parse(downloadedText), expectedExport,
  'downloaded JSON equals the worker payload plus file name, version, generated_by');
const anchor = created.filter((el) => el.tagName === 'A').at(-1);
assert.equal(anchor.download, 'us_old-inspection.json', 'download file name derives from the inspected file');
assert.equal(anchor.href, 'blob:stub-export', 'download anchor points at the Blob URL');
assert.equal(anchor.clicked, true, 'download anchor is clicked');
assert.deepEqual(revokedUrls, ['blob:stub-export'], 'object URL is revoked after download');

// 4) Copy JSON puts the identical JSON text on the clipboard.
buttonByLabel('Copy JSON').click();
await tick();
assert.equal(clipboardWrites.length, 1, 'copy JSON writes once');
assert.equal(clipboardWrites[0], downloadedText, 'copied JSON matches downloaded JSON exactly');

// 5) Copy Markdown summary before any comparison: file, hash, size, version,
//    and function/type/event counts with names; no verdict line yet.
exportButtons()[2].click(); // Copy Markdown summary (label is in feedback state)
await tick();
assert.equal(clipboardWrites.length, 2, 'copy Markdown writes once');
const summary = clipboardWrites[1];
for (const expected of [
  'us_old.wasm', 'a'.repeat(64), '1234 bytes', '9.9.9',
  'Functions (2)', 'transfer', 'mint',
  'Custom types (1)', 'Point',
  'Events (1)', 'Transfer',
]) {
  assert.ok(summary.includes(expected), 'Markdown summary must contain: ' + expected);
}
assert.ok(!/verdict/i.test(summary), 'no upgrade verdict line before a candidate is compared');

// 6) After a candidate comparison the summary carries the verdict line, and
//    the JSON export still equals the inspection payload (no verdict mixed in).
els.get('candidateInput').files = [{
  name: 'us_new.wasm', size: 3, type: 'application/wasm',
  arrayBuffer: async () => new Uint8Array([4, 5, 6]).buffer,
}];
handlers.get('candidate')();
await tick();
assert.equal(worker.diffs.length, 1, 'candidate selection starts a comparison');
worker.answerDiff(0, {
  compatible: false,
  breaking_changes: [{ kind: 'removed_function', name: 'mint' }],
  non_breaking_changes: [{ kind: 'added_function', name: 'hello' }],
});
await tick();
exportButtons()[2].click();
await tick();
const verdictSummary = clipboardWrites.at(-1);
assert.match(verdictSummary, /Upgrade verdict: breaking/,
  'Markdown summary includes the upgrade verdict line after a comparison');
exportButtons()[1].click(); // Copy JSON
await tick();
assert.equal(clipboardWrites.at(-1), downloadedText,
  'JSON export is unchanged by the upgrade comparison');

// 7) Selecting a replacement candidate clears the old verdict immediately,
//    while the candidate file is still being read.
let resolveCandidateRead;
els.get('candidateInput').files = [{
  name: 'replacement.wasm', size: 3, type: 'application/wasm',
  arrayBuffer: () => new Promise((resolve) => { resolveCandidateRead = resolve; }),
}];
handlers.get('candidate')();
await tick();
exportButtons()[2].click();
await tick();
assert.ok(!/verdict/i.test(clipboardWrites.at(-1)),
  'Markdown summary drops the previous verdict as soon as a replacement candidate is selected');
resolveCandidateRead(new Uint8Array([7, 8, 9]).buffer);
await tick();
assert.equal(worker.diffs.length, 2, 'replacement candidate starts a new comparison');
worker.answerDiff(1, { compatible: true, breaking_changes: [], non_breaking_changes: [] });
await tick();
exportButtons()[2].click();
await tick();
assert.match(clipboardWrites.at(-1), /Upgrade verdict: compatible/,
  'Markdown summary carries the new verdict once the comparison lands');

// 8) Loading a base example removes the previous report (and its export
//    buttons) immediately, before the example fetch resolves.
handlers.get('btn:us_old')();
await tick();
assert.deepEqual(exportButtons(), [],
  'export buttons are removed as soon as a base example starts loading');
pendingFetches.at(-1).resolve({
  ok: true, status: 200,
  arrayBuffer: async () => new Uint8Array([1, 2, 3]).buffer,
});
await tick();
assert.equal(worker.inspects.length, 2, 'example load starts a fresh inspection');
worker.answer(1, payload);
await tick();
assert.equal(exportButtons().length, 3, 'export buttons return after the example inspection');

// 9) Reset removes all three buttons.
handlers.get('reset')({});
await tick();
assert.deepEqual(exportButtons(), [], 'export buttons must be absent after reset');
assert.equal(els.get('results').classList.contains('hidden'), true, 'reset hides results');

// 10) A failed inspection does not resurrect export buttons.
dropFile('broken.wasm');
await tick();
worker.answerError(2, 'not a wasm file');
await tick();
assert.deepEqual(exportButtons(), [], 'export buttons stay absent after a failed inspection');

console.log('export tests: OK');
