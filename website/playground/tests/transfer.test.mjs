// Regression test for issue #381: contract buffers must be transferred to
// the worker (detached on the main thread), not structured-cloned, and
// oversized inputs must be rejected before any worker post.
//
// Run with:
//   node website/playground/tests/transfer.test.mjs
//
// The DOM is stubbed like stale-race.test.mjs; the stub worker performs a
// real structuredClone with the transfer list it is given, so detachment
// (byteLength === 0 on the sending side) is genuinely exercised.
import assert from 'node:assert/strict';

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
  return {
    className: '', hidden: false, textContent: '', value: '', innerHTML: '',
    style: {}, dataset: {}, attributes: attrs, children,
    classList: {
      add: (c) => classes.add(c),
      remove: (c) => classes.delete(c),
      contains: (c) => classes.has(c),
    },
    addEventListener: () => {},
    setAttribute: (k, v) => attrs.set(k, v),
    prepend: (child) => children.unshift(child),
    appendChild: (child) => { children.push(child); if (child) child.parent = this; },
    focus: () => {},
    remove: () => {},
    querySelector: find,
  };
}

const els = new Map();
const ids = ['dropzone', 'fileInput', 'urlForm', 'urlInput', 'candidateInput', 'candidateName', 'filebar', 'fname', 'fmeta', 'status',
  'errorBox', 'errorMsg', 'results', 'resetBtn', 'modeChip'];
for (const id of ids) els.set(id, makeEl());

const handlers = new Map();
els.get('dropzone').addEventListener = (type, fn) => { if (type === 'drop') handlers.set('drop', fn); };
els.get('candidateInput').addEventListener = (_, fn) => handlers.set('candidate', fn);

globalThis.document = {
  getElementById: (id) => els.get(id),
  createElement: () => makeEl(),
  createTextNode: (t) => ({ textContent: t }),
  querySelectorAll: () => [],
};

const workers = [];
class StubWorker {
  constructor() {
    this.onmessage = null;
    this.inspects = [];
    this.diffs = [];
    workers.push(this);
  }
  postMessage(msg, transfer = []) {
    if (msg.type === 'ping') {
      queueMicrotask(() => this.onmessage({ data: { id: 'boot', ok: true } }));
      queueMicrotask(() => this.onmessage({ data: { id: msg.id, ok: true, payload: { ready: true } } }));
      return;
    }
    // Capture sender-side buffers before cloning: a real transfer detaches
    // exactly these ArrayBuffers.
    const sent = { id: msg.id, transfer, detached: [] };
    for (const key of ['bytes', 'oldBytes', 'newBytes']) {
      if (msg[key] instanceof Uint8Array) sent[key] = msg[key];
    }
    structuredClone(msg, { transfer });
    for (const key of ['bytes', 'oldBytes', 'newBytes']) {
      if (sent[key]) sent.detached.push(sent[key].buffer.byteLength === 0);
    }
    if (msg.type === 'inspect') this.inspects.push(sent);
    if (msg.type === 'diff') this.diffs.push(sent);
  }
  answerInspect(i, payload) {
    const m = this.inspects[i];
    queueMicrotask(() => this.onmessage({ data: { id: m.id, ok: true, payload } }));
  }
  answerDiff(i, payload) {
    const m = this.diffs[i];
    queueMicrotask(() => this.onmessage({ data: { id: m.id, ok: true, payload } }));
  }
}
globalThis.Worker = StubWorker;
Object.defineProperty(globalThis, 'navigator',
  { value: { clipboard: { writeText: async () => {} } }, configurable: true, writable: true });
globalThis.fetch = () => new Promise(() => {});

function payload() {
  return {
    duration_ms: 1,
    metadata: { hash: 'abc', size_bytes: 3, version: 1, exports: [], imports: [], custom_sections: [] },
    spec: { env_meta: null, custom_types: [], events: [], functions: [] },
    spec_error: null,
  };
}

const tick = async (n = 10) => { for (let i = 0; i < n; i += 1) await new Promise((r) => setTimeout(r, 0)); };
const dropFile = (file) => handlers.get('drop')({ preventDefault() {}, dataTransfer: { files: [file] } });
const makeFile = (name, bytes) => ({
  name, size: bytes.length, type: 'application/wasm',
  arrayBuffer: async () => new Uint8Array(bytes).buffer,
});

await import(new URL('../playground.js', import.meta.url).href);
await tick();
const worker = workers[0];

// 1) Inspection transfers the buffer: detached on the sending side.
dropFile(makeFile('base.wasm', [1, 2, 3]));
await tick();
assert.equal(worker.inspects.length, 1, 'inspect posted');
assert.equal(worker.inspects[0].transfer.length, 1, 'inspect carries a transfer list');
assert.deepEqual(worker.inspects[0].detached, [true], 'inspect buffer detached (byteLength === 0)');
worker.answerInspect(0, payload());
await tick();

// 2) Diff transfers both buffers, re-read from the retained Files (the
//    originals are detached), and both detach.
els.get('candidateInput').files = [makeFile('candidate.wasm', [4, 5, 6, 7])];
handlers.get('candidate')();
await tick();
assert.equal(worker.diffs.length, 1, 'diff posted');
assert.equal(worker.diffs[0].transfer.length, 2, 'diff carries both buffers in the transfer list');
assert.deepEqual(worker.diffs[0].detached, [true, true], 'both diff buffers detached');
worker.answerDiff(0, { compatible: true, breaking_changes: [], non_breaking_changes: [] });
await tick();

// 3) Retry after the transfers still works: re-dropping the base re-reads
//    the File and posts a fresh, again-detached buffer.
dropFile(makeFile('base.wasm', [1, 2, 3]));
await tick();
assert.equal(worker.inspects.length, 2, 'retry inspection posted');
assert.deepEqual(worker.inspects[1].detached, [true], 'retry buffer detached');
worker.answerInspect(1, payload());
await tick();

// 4) Oversized input is rejected with the documented limit, before any post.
const oversized = {
  name: 'huge.wasm', size: 17 * 1024 * 1024, type: 'application/wasm',
  arrayBuffer: async () => { throw new Error('must not be read'); },
};
dropFile(oversized);
await tick();
assert.equal(worker.inspects.length, 2, 'oversized file never reaches the worker');
assert.match(els.get('errorMsg').textContent, /too large/i, 'error names the problem');
assert.match(els.get('errorMsg').textContent, /16\.00 MiB/, 'error names the limit');

// 5) Oversized candidate rejection keeps the base report; a valid candidate
//    afterwards compares, clears the error, and shows results.
els.get('results').classList.remove('hidden');
els.get('candidateInput').files = [oversized];
handlers.get('candidate')();
await tick();
assert.equal(worker.diffs.length, 1, 'oversized candidate never reaches the worker');
assert.match(els.get('errorMsg').textContent, /16\.00 MiB/, 'candidate error names the limit');
assert.equal(els.get('errorBox').hidden, false, 'candidate error visible');
assert.equal(els.get('results').classList.contains('hidden'), false, 'base report stays visible');
els.get('candidateInput').files = [makeFile('candidate2.wasm', [8, 9])];
handlers.get('candidate')();
await tick();
assert.equal(worker.diffs.length, 2, 'valid candidate compares after rejection');
worker.answerDiff(1, { compatible: true, breaking_changes: [], non_breaking_changes: [] });
await tick();
assert.equal(els.get('errorBox').hidden, true, 'successful comparison clears the error');
assert.equal(els.get('results').classList.contains('hidden'), false, 'results visible after comparison');

console.log('transfer.test.mjs: all assertions passed');
