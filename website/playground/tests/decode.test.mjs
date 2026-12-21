// Tests for the XDR decoder tab in the Web Playground.
//
// Run with:
//   node website/playground/tests/decode.test.mjs
//
// Requires Node >= 20. No framework, no network: the DOM and worker are
// stubbed deterministically.
import assert from 'node:assert/strict';

const VALID_TYPES = new Set([
  'auto',
  'scval',
  'transactionenvelope',
  'transactionresult',
  'transactionmeta',
  'ledgerkey',
  'ledgerentry',
  'contractevent',
]);

const SAMPLE_SCVAL_B64 = 'AAAAAAAAAAIAAAAAAAAABHRlc3Q=';
const SAMPLE_SCVAL_JSON = '{\n  "bool": false\n}';

function makeEl() {
  const classes = new Set();
  const attrs = new Map();
  const children = [];
  const listeners = new Map();
  const el = {
    className: '',
    hidden: false,
    textContent: '',
    value: '',
    innerHTML: '',
    style: {},
    dataset: {},
    attributes: attrs,
    children,
    classList: {
      add: (c) => classes.add(c),
      remove: (c) => classes.delete(c),
      contains: (c) => classes.has(c),
      toggle: (c, force) => {
        if (force === undefined) {
          if (classes.has(c)) classes.delete(c);
          else classes.add(c);
        } else if (force) {
          classes.add(c);
        } else {
          classes.delete(c);
        }
      },
    },
    addEventListener: (type, fn) => {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    trigger: (type, event = { preventDefault() {} }) => {
      for (const fn of listeners.get(type) || []) fn(event);
    },
    setAttribute: (k, v) => attrs.set(k, v),
    removeAttribute: (k) => attrs.delete(k),
    prepend: (child) => children.unshift(child),
    appendChild: (child) => {
      children.push(child);
      if (child) child.parent = el;
    },
    focus: () => {},
    remove: () => {
      if (el.parent) el.parent.children.splice(el.parent.children.indexOf(el), 1);
    },
    querySelector: () => null,
  };
  return el;
}

const els = new Map();
const ids = [
  'dropzone', 'fileInput', 'urlForm', 'urlInput', 'candidateInput', 'candidateName',
  'filebar', 'fname', 'fmeta', 'status', 'errorBox', 'errorMsg', 'results',
  'resetBtn', 'modeChip',
  'navInspector', 'navXdr', 'inspectorSection', 'xdrSection',
  'xdrPayload', 'xdrTypeHint', 'xdrDecodeBtn', 'xdrErrorBox', 'xdrErrorMsg',
  'xdrOutputWrap', 'xdrOutput', 'xdrCopySlot',
];
for (const id of ids) els.set(id, makeEl());
els.get('xdrSection').hidden = true;
els.get('xdrErrorBox').hidden = true;
els.get('xdrOutputWrap').hidden = true;
els.get('xdrTypeHint').value = 'auto';

globalThis.document = {
  getElementById: (id) => els.get(id),
  createElement: () => makeEl(),
  createTextNode: (t) => ({ textContent: t }),
  querySelectorAll: () => [],
};

let copiedText = null;
Object.defineProperty(globalThis, 'navigator', {
  value: {
    clipboard: {
      writeText: async (text) => {
        copiedText = text;
      },
    },
  },
  configurable: true,
  writable: true,
});

const decodeCalls = [];
class StubWorker {
  constructor() {
    this.onmessage = null;
  }
  postMessage(msg) {
    if (msg.type === 'ping') {
      queueMicrotask(() => this.onmessage({ data: { id: 'boot', ok: true } }));
      queueMicrotask(() => this.onmessage({ data: { id: msg.id, ok: true, payload: { ready: true } } }));
      return;
    }
    if (msg.type === 'decode') {
      decodeCalls.push(msg);
      queueMicrotask(() => {
        const hint = msg.typeHint || 'auto';
        if (!VALID_TYPES.has(hint)) {
          this.onmessage({ data: { id: msg.id, ok: false, error: 'Unknown XDR type: ' + hint } });
          return;
        }
        if (msg.payload === SAMPLE_SCVAL_B64) {
          this.onmessage({ data: { id: msg.id, ok: true, payload: SAMPLE_SCVAL_JSON } });
          return;
        }
        this.onmessage({
          data: { id: msg.id, ok: false, error: "XDR parse failed for type 'ScVal': invalid XDR" },
        });
      });
    }
  }
}
globalThis.Worker = StubWorker;

const tick = async (n = 10) => {
  for (let i = 0; i < n; i += 1) await new Promise((r) => setTimeout(r, 0));
};

await import('../playground.js');
await tick();

// 1. Switch to XDR tab via nav link
els.get('navXdr').trigger('click');
assert.equal(els.get('inspectorSection').hidden, true);
assert.equal(els.get('xdrSection').hidden, false);
assert.equal(els.get('navXdr').classList.contains('active'), true);
assert.equal(els.get('navInspector').classList.contains('active'), false);

// 2. Valid ScVal decodes and renders formatted JSON + copy button
els.get('xdrPayload').value = SAMPLE_SCVAL_B64;
els.get('xdrTypeHint').value = 'scval';
els.get('xdrDecodeBtn').trigger('click');
await tick();

assert.equal(decodeCalls.length, 1);
assert.equal(decodeCalls[0].typeHint, 'scval');
assert.equal(els.get('xdrErrorBox').hidden, true);
assert.equal(els.get('xdrOutputWrap').hidden, false);
assert.equal(els.get('xdrOutput').textContent, SAMPLE_SCVAL_JSON);
assert.equal(els.get('xdrCopySlot').children.length, 1);

els.get('xdrCopySlot').children[0].trigger('click');
await tick();
assert.equal(copiedText, SAMPLE_SCVAL_JSON);

// 3. Invalid input surfaces the decoder error
els.get('xdrPayload').value = 'not-valid-xdr';
els.get('xdrTypeHint').value = 'auto';
els.get('xdrDecodeBtn').trigger('click');
await tick();

assert.equal(els.get('xdrOutputWrap').hidden, true);
assert.equal(els.get('xdrErrorBox').hidden, false);
assert.match(els.get('xdrErrorMsg').textContent, /XDR parse failed/);

// 4. Unknown type hint is rejected with a clear message
els.get('xdrPayload').value = SAMPLE_SCVAL_B64;
els.get('xdrTypeHint').value = 'bogus_type';
els.get('xdrDecodeBtn').trigger('click');
await tick();

assert.equal(els.get('xdrOutputWrap').hidden, true);
assert.equal(els.get('xdrErrorBox').hidden, false);
assert.match(els.get('xdrErrorMsg').textContent, /Unknown XDR type: bogus_type/);

console.log('decode.test.mjs: all assertions passed');
