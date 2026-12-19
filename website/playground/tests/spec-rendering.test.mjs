// Regression test for the Contract Specification render in the playground.
//
// Issue #505: the worker payload already carries each event's prefix topics,
// ordered parameters (name, type, topic/data location), and data format, plus
// each custom-type member's type(s), but `renderEvents` showed only the event
// name/doc and `renderTypes` showed member names without types. This test
// drives the real render path with a fixture spec and checks the new detail
// renders, while events/types without parameters/members stay bare. Run with:
//
//   node website/playground/tests/spec-rendering.test.mjs
//
// No framework, no network: the DOM, worker, and fetch are stubbed.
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
    setAttribute: (k, v) => attrs.set(k, v), prepend: (child) => children.unshift(child),
    appendChild: (child) => { children.push(child); if (child) child.parent = el; },
    focus: () => {},
    remove: () => { if (el.parent) el.parent.children.splice(el.parent.children.indexOf(el), 1); },
    querySelector: find,
  };
  // Like the real DOM, `childElementCount` counts element children only, so
  // `markIfBare` can tell a bare entry from one with detail rows.
  Object.defineProperty(el, 'childElementCount', {
    get: () => children.filter((c) => c && typeof c === 'object' && 'children' in c).length,
    configurable: true,
  });
  // Assigning `innerHTML = ''` clears the subtree, like the real DOM, so a
  // re-render (results.innerHTML = '') does not leave the previous run behind.
  let html = '';
  Object.defineProperty(el, 'innerHTML', {
    get: () => html,
    set: (value) => { html = value; if (value === '') children.length = 0; },
    configurable: true,
  });
  return el;
}

const els = new Map();
const ids = ['dropzone', 'fileInput', 'urlForm', 'urlInput', 'candidateInput', 'candidateName', 'filebar', 'fname', 'fmeta', 'status',
  'errorBox', 'errorMsg', 'results', 'resetBtn', 'modeChip'];
for (const id of ids) els.set(id, makeEl());

const handlers = new Map();
els.get('dropzone').addEventListener = (type, fn) => { if (type === 'drop') handlers.set('drop', fn); };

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
    workers.push(this);
  }
  postMessage(msg) {
    if (msg.type === 'ping') {
      queueMicrotask(() => this.onmessage({ data: { id: 'boot', ok: true } }));
      queueMicrotask(() => this.onmessage({ data: { id: msg.id, ok: true, payload: { ready: true } } }));
      return;
    }
    if (msg.type === 'inspect') this.inspects.push({ id: msg.id, answered: false });
  }
  answer(i, payload) {
    const m = this.inspects[i];
    assert.ok(m && !m.answered, 'inspect ' + i + ' must exist and be unanswered');
    m.answered = true;
    queueMicrotask(() => this.onmessage({ data: { id: m.id, ok: true, payload } }));
  }
}
globalThis.Worker = StubWorker;
Object.defineProperty(globalThis, 'navigator',
  { value: { clipboard: { writeText: async () => {} } }, configurable: true, writable: true });
globalThis.fetch = () => new Promise(() => {});

const tick = async (n = 10) => { for (let i = 0; i < n; i += 1) await new Promise((r) => setTimeout(r, 0)); };
const dropFile = (name) => handlers.get('drop')({
  preventDefault() {},
  dataTransfer: { files: [{ name, size: 10, type: 'application/wasm', arrayBuffer: async () => new Uint8Array([1, 2, 3]).buffer }] },
});

function treeText(el) {
  return [el.textContent || '', ...(el.children || []).map((child) =>
    typeof child === 'string' ? child : treeText(child))].join(' ');
}

function collect(el, className, out = []) {
  for (const child of el.children || []) {
    if (!child || typeof child !== 'object') continue;
    if (child.className === className) out.push(child);
    collect(child, className, out);
  }
  return out;
}

// Fixture spec in the exact shape `inspect_wasm` returns (see
// crates/sdkt-wasm/src/spec.rs): ContractEvent / EventParam / ContractType /
// TypeMember, with `type_` and `types[].name` carrying the type names.
function payload() {
  return {
    duration_ms: 1,
    metadata: {
      hash: 'abc', size_bytes: 530, version: 1,
      exports: [], imports: [], custom_sections: ['contractspecv0'],
      contract_meta: [],
    },
    spec: {
      functions: [],
      custom_types: [
        {
          name: 'Point', kind: 'struct', doc: '',
          members: [
            { name: 'x', doc: '', types: [{ name: 'u64' }] },
            { name: 'label', doc: '', types: [{ name: 'string' }] },
          ],
        },
        {
          name: 'Choice', kind: 'union', doc: '',
          members: [
            { name: 'Pair', doc: '', types: [{ name: 'u32' }, { name: 'bool' }] },
            { name: 'Empty', doc: '', types: [] },
          ],
        },
        { name: 'Marker', kind: 'struct', doc: '', members: [] },
      ],
      events: [
        {
          name: 'Transfer', doc: '',
          prefix_topics: ['TOKEN', 'transfer'],
          params: [
            { name: 'from', doc: '', type_: { name: 'address' }, location: 'topic_list' },
            { name: 'amount', doc: '', type_: { name: 'i128' }, location: 'data' },
          ],
          data_format: 'single_value',
        },
        { name: 'Ping', doc: '', prefix_topics: [], params: [], data_format: 'single_value' },
      ],
    },
    spec_error: null,
  };
}

await import(new URL('../playground.js', import.meta.url).href);
await tick();
const worker = workers[0];

dropFile('fixture.wasm');
await tick();
worker.answer(0, payload());
await tick();

const rendered = treeText(els.get('results')).replace(/\s+/g, ' ');

// Event detail: prefix topics, each parameter's name/type/location, and the
// data format all render.
assert.match(rendered, /Transfer/, 'event name renders');
assert.match(rendered, /prefix topics TOKEN, transfer/, 'prefix topics render');
assert.match(rendered, /from address \(topic_list\)/, 'topic parameter renders with type and location');
assert.match(rendered, /amount i128 \(data\)/, 'data parameter renders with type and location');
assert.match(rendered, /data format single_value/, 'data format renders');

// Custom-type members render their type(s) next to the member name; a member
// without types (void union case) stays name-only.
assert.match(rendered, /x: u64/, 'struct field renders its type');
assert.match(rendered, /label: string/, 'second struct field renders its type');
assert.match(rendered, /Pair: u32, bool/, 'union tuple case renders all its types');
assert.doesNotMatch(rendered, /Empty:/, 'member without types renders name only');

// Bare entries keep the flat treatment: Ping (no params/prefix topics) and
// Marker (no members) get no detail rows and stay `is-bare`, while Transfer
// and Point do not.
const items = collect(els.get('results'), 'spec-item');
const byName = new Map(items.map((item) => [treeText(item).trim().split(' ')[0], item]));
assert.equal(byName.get('Ping').childElementCount, 1, 'event without parameters has no detail rows');
assert.ok(byName.get('Ping').classList.contains('is-bare'), 'bare event keeps is-bare');
assert.equal(byName.get('Marker').childElementCount, 1, 'type without members has no detail rows');
assert.ok(byName.get('Marker').classList.contains('is-bare'), 'bare type keeps is-bare');
assert.ok(!byName.get('Transfer').classList.contains('is-bare'), 'event with detail is not bare');
assert.ok(!byName.get('Point').classList.contains('is-bare'), 'type with members is not bare');

console.log('--- rendered Contract Specification (fixture spec) ---');
const specSection = els.get('results').children.find(
  (child) => child && child.children?.[0]?.textContent === 'Contract Specification');
console.log(treeText(specSection).replace(/\s+/g, ' ').trim());

console.log('spec-rendering tests: OK');
