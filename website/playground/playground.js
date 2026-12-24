/* Soroban DevKit Web Playground — main thread.
 *
 * Responsibilities:
 *   - file picker + dropzone (client-side validation only)
 *   - hand bytes to the worker (inspection runs off the UI thread)
 *   - render the structured result returned by the Rust inspector
 *   - reset / re-upload
 *
 * Contract bytes selected from disk or fetched directly from a user-provided
 * URL exist only on this thread; they are transferred into the worker for
 * inspection and are never uploaded anywhere.
 */
'use strict';

(function () {
  const worker = new Worker('worker.js', { type: 'module' });

  const $ = (id) => document.getElementById(id);
  const dropzone = $('dropzone');
  const fileInput = $('fileInput');
  const urlForm = $('urlForm');
  const urlInput = $('urlInput');
  const candidateInput = $('candidateInput');
  const candidateName = $('candidateName');
  const filebar = $('filebar');
  const fname = $('fname');
  const fmeta = $('fmeta');
  const status = $('status');
  const errorBox = $('errorBox');
  const errorMsg = $('errorMsg');
  const results = $('results');
  const resetBtn = $('resetBtn');
  const modeChip = $('modeChip');
  const navInspector = $('navInspector');
  const navXdr = $('navXdr');
  const inspectorSection = $('inspectorSection');
  const xdrSection = $('xdrSection');
  const xdrPayload = $('xdrPayload');
  const xdrTypeHint = $('xdrTypeHint');
  const xdrDecodeBtn = $('xdrDecodeBtn');
  const xdrErrorBox = $('xdrErrorBox');
  const xdrErrorMsg = $('xdrErrorMsg');
  const xdrOutputWrap = $('xdrOutputWrap');
  const xdrOutput = $('xdrOutput');
  const xdrCopySlot = $('xdrCopySlot');

  // Future network capability placeholder. Group 2 (RPC reads) and Group 3
  // (transactions) will plug in here; the local inspector never touches it.
  const networkProvider = { mode: 'local', supported: ['local'] };

  const REQUEST_TIMEOUT_MS = 30000;  // 30 seconds — timeout for worker requests

  // Maximum contract size accepted for inspection. Soroban contracts are
  // far smaller than this on-chain; 16 MiB leaves generous headroom for
  // unstripped builds while keeping a dropped artifact from cloning
  // hundreds of megabytes into the worker and freezing the page.
  const MAX_WASM_BYTES = 16 * 1024 * 1024;

  let nextId = 1;
  const pending = new Map();
  // Only File references are retained: posted byte buffers are transferred
  // to the worker (detached here), so bytes are re-read from the File
  // whenever they are needed again (retry, diff).
  let currentFile = null;
  let candidateFile = null;
  let inspected = false;
  // Last successful inspection, kept for report export (issue #514). Cleared
  // whenever a new selection starts, inspection fails, or the page resets, so
  // an export can never describe a file that is no longer on screen.
  let lastInspection = null;  // { data, fileName }
  let lastVerdict = null;     // upgrade-safety verdict for lastInspection
  let sdktVersion = null;     // reported by the worker (boot / ping)

  // Monotonic selection generation. Every user selection (upload or example)
  // claims a fresh token; any async work that resolves under a stale token is
  // discarded, so an older fetch/inspection can never overwrite a newer one.
  let selection = 0;
  let xdrRequestGen = 0;

  // Bundled example contracts, shipped as static assets next to this page.
  const EXAMPLES = {
    us_old: {
      asset: 'examples/us_old.wasm',
      label: 'example: us_old.wasm (bundled)',
    },
    us_new: {
      asset: 'examples/us_new.wasm',
      label: 'example: us_new.wasm (bundled)',
    },
  };

  /* ---------- helpers ---------- */

  function fmtSize(bytes) {
    if (bytes < 1024) return bytes + ' B';
    if (bytes < 1048576) return (bytes / 1024).toFixed(1) + ' KiB';
    return (bytes / 1048576).toFixed(2) + ' MiB';
  }

  function tooLargeMessage(size) {
    return 'File is too large: ' + fmtSize(size) + ' exceeds the playground limit of ' +
      fmtSize(MAX_WASM_BYTES) + '. Choose a smaller .wasm file.';
  }

  function setStatus(kind, text) {
    status.className = 'status';
    if (kind) status.classList.add(kind);
    status.textContent = text || '';
    if (kind === 'loading') {
      const s = document.createElement('span');
      s.className = 'spinner';
      s.setAttribute('aria-hidden', 'true');
      status.prepend(s);
    }
  }

  function clearInspection() {
    lastInspection = null;
    lastVerdict = null;
  }

  function showError(msg) {
    errorMsg.textContent = msg;
    errorBox.hidden = false;
    results.classList.add('hidden');
    results.innerHTML = '';
    clearInspection();
    inspected = false;
  }

  function clearError() { errorBox.hidden = true; }

  // Candidate-side rejection: the inspected base report stays on screen and
  // exportable — only the candidate was refused, so unlike showError this
  // must not clear results or the last inspection.
  function showCandidateError(msg) {
    errorMsg.textContent = msg;
    errorBox.hidden = false;
  }

  function beginSelection() { return ++selection; }
  function isCurrent(gen) { return gen === selection; }

  // Deep link for bundled examples (?example=us_old): only the example key
  // ever goes in the URL — never contract bytes or inspection payloads.
  // No-op where location/history are unavailable (e.g. stub-DOM tests), and
  // a replaceState failure (e.g. file://) must not break loading.
  function setExampleParam(key) {
    const loc = globalThis.location;
    const hist = globalThis.history;
    if (!loc || !hist || typeof hist.replaceState !== 'function') return;
    try {
      const url = new URL(loc.href);
      if (key) url.searchParams.set('example', key);
      else url.searchParams.delete('example');
      hist.replaceState(null, '', url);
    } catch { /* deep-linking is cosmetic; loading must not fail */ }
  }

  function post(msg) {
    return new Promise((resolve, reject) => {
      const id = nextId++;
      let timeoutHandle = null;
      const cleanup = () => {
        if (timeoutHandle !== null) clearTimeout(timeoutHandle);
        pending.delete(id);
      };
      const resolve_ = (value) => { cleanup(); resolve(value); };
      const reject_ = (error) => { cleanup(); reject(error); };
      
      // Set up the timeout. If it fires, reject the promise and clean up.
      timeoutHandle = setTimeout(() => {
        pending.delete(id);
        const operationName = msg.type || 'unknown operation';
        reject_(new Error(operationName + ' timed out after ' + REQUEST_TIMEOUT_MS + ' ms'));
      }, REQUEST_TIMEOUT_MS);
      
      pending.set(id, { resolve: resolve_, reject: reject_ });
      // Transfer (do not clone) each posted Uint8Array's buffer: ownership
      // moves to the worker and the sender's buffer is detached, so the
      // main thread never holds a second copy of the contract bytes.
      const transfer = [];
      for (const key of ['bytes', 'oldBytes', 'newBytes']) {
        const value = msg[key];
        if (value instanceof Uint8Array) transfer.push(value.buffer);
      }
      worker.postMessage(Object.assign({ id }, msg), transfer);
    });
  }

  function copyBtn(value) {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'copy-btn';
    b.textContent = 'copy';
    b.addEventListener('click', () => {
      navigator.clipboard.writeText(value).then(() => {
        b.textContent = 'copied';
        setTimeout(() => { b.textContent = 'copy'; }, 1200);
      }).catch(() => { b.textContent = 'copy'; });
    });
    return b;
  }

  /* ---------- report export (issue #514) ---------- */

  const GENERATED_BY = 'Soroban DevKit Web Playground';

  // The worker payload verbatim, plus exactly three markers. No field is
  // re-derived or re-formatted and the export adds no timestamp of its own.
  function exportObject() {
    if (!lastInspection) return null;
    return Object.assign({}, lastInspection.data, {
      file_name: lastInspection.fileName,
      sdkt_version: sdktVersion || 'unknown',
      generated_by: GENERATED_BY,
    });
  }

  function exportJsonText() {
    const obj = exportObject();
    return obj ? JSON.stringify(obj, null, 2) + '\n' : null;
  }

  // Contract/file names are untrusted text in a Markdown document: keep them
  // on one line and unable to break out of their code span.
  function mdText(value) {
    return String(value).replace(/[`\r\n]+/g, ' ').trim() || '?';
  }

  function markdownSummary() {
    if (!lastInspection) return null;
    const data = lastInspection.data;
    const meta = data.metadata || {};
    const spec = data.spec || {};
    const lines = [
      '# Soroban contract inspection',
      '',
      '- File: `' + mdText(lastInspection.fileName) + '`',
      '- SHA-256: `' + mdText(meta.hash || 'unknown') + '`',
      '- Size: ' + (typeof meta.size_bytes === 'number'
        ? fmtSize(meta.size_bytes) + ' (' + meta.size_bytes + ' bytes)' : 'unknown'),
      '- sdkt version: ' + (sdktVersion || 'unknown'),
    ];
    if (meta.version !== undefined && meta.version !== null) lines.push('- WASM version: ' + meta.version);
    if (lastVerdict) {
      lines.push('- Upgrade verdict: ' + (lastVerdict.compatible ? 'compatible' : 'breaking') +
        ' (' + (lastVerdict.breaking_changes || []).length + ' breaking, ' +
        (lastVerdict.non_breaking_changes || []).length + ' non-breaking changes)');
    }
    const group = (title, items) => {
      lines.push('', '## ' + title + ' (' + items.length + ')', '');
      if (!items.length) lines.push('- none');
      items.forEach((item) => lines.push('- `' + mdText(item.name || '?') + '`'));
    };
    group('Functions', spec.functions || []);
    group('Custom types', spec.custom_types || []);
    group('Events', spec.events || []);
    lines.push('', 'Generated by ' + GENERATED_BY + '.', '');
    return lines.join('\n');
  }

  function downloadJson() {
    const text = exportJsonText();
    if (text === null) throw new Error('no inspection to export');
    const base = lastInspection.fileName.replace(/\.[^.]*$/, '')
      .replace(/[^A-Za-z0-9._-]+/g, '-').replace(/^[.-]+|[.-]+$/g, '') || 'contract';
    const url = URL.createObjectURL(new Blob([text], { type: 'application/json' }));
    const a = document.createElement('a');
    a.href = url;
    a.download = base + '-inspection.json';
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
  }

  // Same feedback pattern as copyBtn: confirm in place, then restore the label.
  function exportBtn(label, doneLabel, action) {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'export-btn';
    b.textContent = label;
    b.addEventListener('click', () => {
      Promise.resolve().then(action).then(() => {
        b.textContent = doneLabel;
        setTimeout(() => { b.textContent = label; }, 1200);
      }).catch(() => { b.textContent = label; });
    });
    return b;
  }

  // Rendered only from render(), i.e. only after a successful inspection;
  // reset/error/new-selection clear the results area, removing the buttons.
  function exportBar() {
    const bar = document.createElement('div');
    bar.className = 'export-bar';
    bar.appendChild(exportBtn('Download JSON', 'downloaded', downloadJson));
    bar.appendChild(exportBtn('Copy JSON', 'copied', () => {
      const text = exportJsonText();
      if (text === null) throw new Error('no inspection to export');
      return navigator.clipboard.writeText(text);
    }));
    bar.appendChild(exportBtn('Copy Markdown summary', 'copied', () => {
      const text = markdownSummary();
      if (text === null) throw new Error('no inspection to export');
      return navigator.clipboard.writeText(text);
    }));
    return bar;
  }

  /* ---------- rendering ---------- */

  function section(title, countLabel) {
    const sec = document.createElement('section');
    sec.className = 'result-section';
    const h = document.createElement('h2');
    h.textContent = title;
    if (countLabel) {
      const c = document.createElement('span');
      c.className = 'count';
      c.textContent = countLabel;
      h.appendChild(c);
    }
    sec.appendChild(h);
    return sec;
  }

  // rows: [label, value] or [label, value, valueClass]. `valueClass` lets a
  // single cell opt into different wrapping (the SHA-256 digest).
  function kvTable(rows) {
    const t = document.createElement('table');
    t.className = 'r-table';
    const body = document.createElement('tbody');
    for (const [k, v, cls] of rows) {
      const tr = document.createElement('tr');
      const th = document.createElement('th');
      th.scope = 'row';
      th.textContent = k;
      const td = document.createElement('td');
      if (cls) td.className = cls;
      td.textContent = v;
      tr.appendChild(th); tr.appendChild(td);
      body.appendChild(tr);
    }
    t.appendChild(body);
    return t;
  }

  function kvChips(items) {
    const wrap = document.createElement('div');
    wrap.className = 'kv-row';
    for (const { k, v } of items) {
      const chip = document.createElement('span');
      chip.className = 'kv';
      const key = document.createElement('span');
      key.className = 'k';
      key.textContent = k + ': ';
      chip.appendChild(key);
      chip.appendChild(document.createTextNode(v));
      wrap.appendChild(chip);
    }
    return wrap;
  }

  /* ---------- contract-spec rendering ---------- */

  // A titled group inside the Contract Specification section. The count uses the
  // same `.count` badge treatment as the top-level section headings, so the two
  // heading levels read consistently.
  function specGroup(title, count) {
    const g = document.createElement('div');
    g.className = 'spec-group';
    const h = document.createElement('h3');
    h.textContent = title;
    const c = document.createElement('span');
    c.className = 'count';
    c.textContent = count + (count === 1 ? ' item' : ' items');
    h.appendChild(c);
    g.appendChild(h);
    return g;
  }

  function specNone(label) {
    const p = document.createElement('p');
    p.className = 'spec-none';
    p.textContent = label;
    return p;
  }

  // One "name: type" row. `meta` mutes the value (used for return types).
  function paramRow(name, value, meta) {
    const row = document.createElement('div');
    row.className = 'param' + (meta ? ' is-meta' : '');
    const dt = document.createElement('dt');
    dt.textContent = name;
    const dd = document.createElement('dd');
    dd.textContent = value;
    row.appendChild(dt);
    row.appendChild(dd);
    return row;
  }

  function specDoc(text) {
    const p = document.createElement('p');
    p.className = 'spec-doc';
    p.textContent = text;
    return p;
  }

  // <article> per entry: bold name, optional kind badge, then detail rows.
  function specItem(name, kind) {
    const item = document.createElement('article');
    item.className = 'spec-item';
    const head = document.createElement('div');
    const strong = document.createElement('strong');
    strong.className = 'spec-name';
    strong.textContent = name || '?';
    head.appendChild(strong);
    if (kind) {
      // Explicit whitespace so the name and kind stay separate for text
      // extraction / screen readers, not just visually via margin.
      head.appendChild(document.createTextNode(' '));
      const k = document.createElement('span');
      k.className = 'spec-kind';
      k.textContent = kind;
      head.appendChild(k);
    }
    item.appendChild(head);
    return item;
  }

  function specList() {
    const l = document.createElement('div');
    l.className = 'spec-list';
    return l;
  }

  // An entry with no doc, parameters, or members carries no detail rows, so a
  // full bordered card is pure chrome. Mark it for the flat treatment.
  function markIfBare(item) {
    if (item.childElementCount <= 1) item.classList.add('is-bare');
    return item;
  }

  function renderFunctions(fns) {
    const g = specGroup('Functions', fns.length);
    if (!fns.length) { g.appendChild(specNone('none')); return g; }
    const list = specList();
    fns.forEach((f) => {
      const item = specItem(f.name);
      if (f.doc) item.appendChild(specDoc(f.doc));
      const params = f.parameters || [];
      const outputs = f.outputs || [];
      if (params.length || outputs.length) {
        const dl = document.createElement('dl');
        dl.className = 'params';
        params.forEach((p) => {
          dl.appendChild(paramRow(
            p.name || '?',
            (p.type_ && p.type_.name) || '?',
            false
          ));
          if (p.doc) {
            // Indented under its own parameter so ownership is unambiguous.
            const d = specDoc(p.doc);
            d.classList.add('param-doc');
            dl.appendChild(d);
          }
        });
        outputs.forEach((o) => {
          dl.appendChild(paramRow('returns', o.name || '?', true));
        });
        item.appendChild(dl);
      }
      list.appendChild(markIfBare(item));
    });
    g.appendChild(list);
    return g;
  }

  function renderTypes(types) {
    const g = specGroup('Custom Types', types.length);
    if (!types.length) { g.appendChild(specNone('none')); return g; }
    const list = specList();
    types.forEach((t) => {
      const item = specItem(t.name, t.kind || '');
      if (t.doc) item.appendChild(specDoc(t.doc));
      const members = t.members || [];
      if (members.length) {
        const ul = document.createElement('ul');
        ul.className = 'params spec-members';
        members.forEach((m) => {
          const li = document.createElement('li');
          // Same "name: type" treatment as function parameters. A union
          // tuple case carries one type per element; void/enum cases carry
          // none and stay name-only.
          const memberTypes = (m.types || []).map((ty) => ty.name || '?');
          li.textContent = (m.name || '?') +
            (memberTypes.length ? ': ' + memberTypes.join(', ') : '');
          if (m.doc) li.title = m.doc;
          ul.appendChild(li);
        });
        item.appendChild(ul);
      }
      list.appendChild(markIfBare(item));
    });
    g.appendChild(list);
    return g;
  }

  function renderEvents(events) {
    const g = specGroup('Events', events.length);
    if (!events.length) { g.appendChild(specNone('none')); return g; }
    const list = specList();
    events.forEach((ev) => {
      const item = specItem(ev.name);
      if (ev.doc) item.appendChild(specDoc(ev.doc));
      const prefixTopics = ev.prefix_topics || [];
      const params = ev.params || [];
      // Detail rows only when the event declares topics/parameters, so a
      // bare event renders exactly as before (no empty rows); the data
      // format rides along with that detail when present.
      if (prefixTopics.length || params.length) {
        const dl = document.createElement('dl');
        dl.className = 'params';
        if (prefixTopics.length) {
          dl.appendChild(paramRow('prefix topics', prefixTopics.join(', '), false));
        }
        params.forEach((p) => {
          dl.appendChild(paramRow(
            p.name || '?',
            ((p.type_ && p.type_.name) || '?') +
              (p.location ? ' (' + p.location + ')' : ''),
            false
          ));
          if (p.doc) {
            const d = specDoc(p.doc);
            d.classList.add('param-doc');
            dl.appendChild(d);
          }
        });
        if (ev.data_format) {
          dl.appendChild(paramRow('data format', ev.data_format, false));
        }
        item.appendChild(dl);
      }
      list.appendChild(markIfBare(item));
    });
    g.appendChild(list);
    return g;
  }

  function render(data) {
    results.innerHTML = '';
    clearError();
    lastInspection = { data, fileName: currentFile ? currentFile.name : 'contract.wasm' };
    lastVerdict = null;
    results.appendChild(exportBar());

    const meta = data.metadata || {};
    const spec = data.spec || null;

    // 1. Metadata
    const metaSec = section('Metadata', '');
    const metaRows = [
      ['File', currentFile ? currentFile.name : '—'],
      ['SHA-256', meta.hash || '—', 'hash'],
      ['Size', (meta.size_bytes !== undefined ? fmtSize(meta.size_bytes) : '—') +
        (meta.size_bytes !== undefined ? ' (' + meta.size_bytes + ' bytes)' : '')],
      ['Version', meta.version !== undefined ? String(meta.version) : '—'],
    ];
    if (spec && spec.env_meta && spec.env_meta.interface_version !== undefined) {
      metaRows.push(['Interface version', String(spec.env_meta.interface_version)]);
    }
    if (data.duration_ms !== undefined) {
      metaRows.push(['Inspection time', data.duration_ms + ' ms']);
    }
    const structureFields = ['function_count', 'table_count', 'global_count', 'data_segment_count'];
    if (structureFields.some((key) => meta[key] !== undefined) || meta.memory !== undefined) {
      metaRows.push(['Functions', meta.function_count !== undefined ? String(meta.function_count) : '—']);
      metaRows.push(['Tables', meta.table_count !== undefined ? String(meta.table_count) : '—']);
      metaRows.push(['Globals', meta.global_count !== undefined ? String(meta.global_count) : '—']);
      metaRows.push(['Data segments', meta.data_segment_count !== undefined ? String(meta.data_segment_count) : '—']);
      if (meta.memory) {
        metaRows.push(['Memory', String(meta.memory.initial_pages) + ' initial pages' +
          (meta.memory.maximum_pages == null ? '' : ' · ' + meta.memory.maximum_pages + ' maximum')]);
      }
    }
    const metaTable = kvTable(metaRows);
    // Copy button for the hash (the one value developers actually copy).
    if (meta.hash) {
      const hashCell = metaTable.querySelector('td.hash');
      if (hashCell) hashCell.appendChild(copyBtn(meta.hash));
    }
    metaSec.appendChild(metaTable);
    results.appendChild(metaSec);

    // 1a. Size breakdown (issue #516): one horizontal bar per section, in
    // file order, with name, bytes, and percentage of the total — the same
    // `metadata.section_sizes` array the CLI prints in `wasm inspect`.
    // Payloads serialized before the field existed have no `section_sizes`
    // (serde default), so the section degrades to an explicit empty state.
    const sizes = (meta.section_sizes || []).slice();
    const sbSec = section('Size breakdown',
      sizes.length + (sizes.length === 1 ? ' section' : ' sections'));
    if (sizes.length && meta.size_bytes) {
      const wrap = document.createElement('div');
      wrap.className = 'size-breakdown';
      sizes.forEach((s) => {
        const pct = (s.size_bytes / meta.size_bytes) * 100;
        const row = document.createElement('div');
        row.className = 'size-bar-row';
        const label = document.createElement('span');
        label.className = 'size-bar-label';
        label.textContent = s.name;
        const track = document.createElement('div');
        track.className = 'size-bar-track';
        const fill = document.createElement('div');
        fill.className = 'size-bar-fill';
        fill.style.width = Math.max(pct, 0) + '%';
        track.appendChild(fill);
        const value = document.createElement('span');
        value.className = 'size-bar-value';
        value.textContent = fmtSize(s.size_bytes) + ' (' + s.size_bytes +
          ' bytes, ' + pct.toFixed(1) + '%)';
        row.appendChild(label);
        row.appendChild(track);
        row.appendChild(value);
        wrap.appendChild(row);
      });
      sbSec.appendChild(wrap);
    } else {
      sbSec.appendChild(kvTable([['Sections', 'none']]));
    }
    results.appendChild(sbSec);

    // 1b. Contract metadata (contractmetav0). Rendered verbatim from the
    // decoded `SCMetaV0` entries — the same `metadata.contract_meta` array the
    // CLI prints as `Contract Metadata (n):`, in section order, duplicates and
    // unknown keys preserved. No vocabulary is assumed in JS.
    const contractMeta = (meta.contract_meta || []).slice();
    const cmSec = section('Contract Metadata',
      contractMeta.length + (contractMeta.length === 1 ? ' item' : ' items'));
    if (contractMeta.length) {
      cmSec.appendChild(kvTable(contractMeta.map((e) => [e.key, e.value])));
    } else {
      cmSec.appendChild(kvTable([['Entries', 'none']]));
    }
    results.appendChild(cmSec);

    // 2. Exports
    const exps = (meta.exports || []).slice();
    const expSec = section('Exports', exps.length + (exps.length === 1 ? ' item' : ' items'));
    if (exps.length) {
      expSec.appendChild(kvChips(exps.map((e) => ({ k: e.kind, v: e.name }))));
    } else {
      expSec.appendChild(kvTable([['Exports', 'none']]));
    }
    results.appendChild(expSec);

    // 3. Imports
    const imps = (meta.imports || []).slice();
    const impSec = section('Imports', imps.length + (imps.length === 1 ? ' item' : ' items'));
    if (imps.length) {
      impSec.appendChild(kvChips(imps.map((i) => ({ k: i.module, v: i.name + ' [' + i.kind + ']' }))));
    } else {
      impSec.appendChild(kvTable([['Imports', 'none']]));
    }
    results.appendChild(impSec);

    // 4. Custom sections
    const customs = (meta.custom_sections || []).slice();
    const csSec = section('Custom Sections', customs.length + (customs.length === 1 ? ' item' : ' items'));
    if (customs.length) {
      csSec.appendChild(kvChips(customs.map((n) => ({ k: 'name', v: n }))));
    } else {
      csSec.appendChild(kvTable([['Sections', 'none']]));
    }
    results.appendChild(csSec);

    // 5. Structural metrics (present in newer metadata payloads).
    const metricsSec = section('Structural Metrics', 'WASM structure');
    const memory = meta.memory || null;
    const memoryValue = memory
      ? String(memory.initial_pages ?? 0) + ' pages (max: ' +
        (memory.maximum_pages === null || memory.maximum_pages === undefined
          ? 'unbounded' : String(memory.maximum_pages) + ' pages') + ')'
      : 'none';
    metricsSec.appendChild(kvTable([
      ['Functions (declared)', String(meta.function_count ?? 0)],
      ['Memory', memoryValue],
      ['Tables', String(meta.table_count ?? 0)],
      ['Globals', String(meta.global_count ?? 0)],
      ['Data Segments', String(meta.data_segment_count ?? 0)],
    ]));
    results.appendChild(metricsSec);

    // 6. Contract specification (optional)
    const specSec = section('Contract Specification', spec ? 'available' : 'not present');
    if (spec) {
      specSec.appendChild(renderFunctions(spec.functions || []));
      specSec.appendChild(renderTypes(spec.custom_types || []));
      specSec.appendChild(renderEvents(spec.events || []));
    } else {
      const note = document.createElement('div');
      note.style.padding = '0.7rem 1rem';
      const p = document.createElement('p');
      p.style.color = 'var(--muted)';
      p.style.fontSize = '0.84rem';
      p.style.margin = '0';
      p.textContent = data.spec_error || 'No contract spec was produced by the inspector.';
      note.appendChild(p);
      specSec.appendChild(note);
    }
    results.appendChild(specSec);
    renderUpgrade(null);

    results.classList.remove('hidden');
    inspected = true;
  }

  function changeLabel(change) {
    const labels = {
      removed_function: 'Removed function', changed_signature: 'Changed signature',
      removed_event: 'Removed event', removed_type: 'Removed type',
      added_function: 'Added function', added_event: 'Added event', added_type: 'Added type',
      changed_event: 'Changed event', changed_type_definition: 'Changed type definition',
    };
    const label = labels[change.kind] || change.kind;
    const suffix = ['removed_function', 'changed_signature', 'added_function'].includes(change.kind) ? '()' : '';
    return label + ': ' + (change.name || '') + suffix;
  }

  function renderUpgrade(verdict) {
    lastVerdict = verdict || null;
    const previous = results.querySelector('[data-upgrade-safety]');
    if (previous) previous.remove();
    const sec = section('Upgrade Safety', verdict ? (verdict.compatible ? 'compatible' : 'breaking') : 'waiting');
    sec.setAttribute('data-upgrade-safety', 'true');
    if (!verdict) {
      sec.appendChild(kvTable([['Status', 'Load a candidate WASM to compare it with the inspected base.']]));
      results.appendChild(sec);
      return;
    }
    const rows = [['Compatible', verdict.compatible ? 'yes' : 'no']];
    sec.appendChild(kvTable(rows));
    const appendChangeGroup = (label, attr, changes) => {
      const group = document.createElement('div');
      group.className = 'upgrade-change-group';
      group.setAttribute(attr, 'true');
      const heading = document.createElement('h3');
      heading.textContent = label;
      group.appendChild(heading);
      if (changes.length) {
        group.appendChild(kvChips(changes.map((change) => ({
          k: change.kind,
          v: change.detail ? changeLabel(change) + ' — ' + change.detail : changeLabel(change),
        }))));
      } else {
        const empty = document.createElement('p');
        empty.className = 'empty-state';
        empty.textContent = 'None';
        group.appendChild(empty);
      }
      sec.appendChild(group);
    };
    appendChangeGroup('Breaking changes', 'data-breaking-changes', verdict.breaking_changes || []);
    appendChangeGroup('Non-breaking changes', 'data-non-breaking-changes', verdict.non_breaking_changes || []);
    results.appendChild(sec);
  }

  function compareFiles(gen) {
    if (!currentFile || !candidateFile) return;
    lastVerdict = null;
    setStatus('loading', 'comparing…');
    // Both buffers were detached when first posted, so re-read the bytes
    // from the retained Files and transfer the fresh buffers.
    Promise.all([currentFile.arrayBuffer(), candidateFile.arrayBuffer()])
      .then(([oldBuf, newBuf]) => {
        if (!isCurrent(gen)) return null;
        if (oldBuf.byteLength > MAX_WASM_BYTES) throw new Error(tooLargeMessage(oldBuf.byteLength));
        if (newBuf.byteLength > MAX_WASM_BYTES) throw new Error(tooLargeMessage(newBuf.byteLength));
        return post({
          type: 'diff',
          oldBytes: new Uint8Array(oldBuf),
          newBytes: new Uint8Array(newBuf),
        });
      })
      .then((verdict) => {
        if (!verdict || !isCurrent(gen)) return;
        clearError();
        results.classList.remove('hidden');
        renderUpgrade(verdict);
        setStatus('ok', verdict.compatible ? 'upgrade is compatible' : 'breaking changes detected');
      }).catch((err) => {
        if (!isCurrent(gen)) return;
        const errMsg = String(err && err.message ? err.message : err);
        const isTimeout = errMsg.includes('timed out');
        setStatus('err', isTimeout ? 'comparison timed out' : 'comparison failed');
        renderUpgrade(null);
        const sec = results.querySelector('[data-upgrade-safety]');
        if (sec) {
          if (isTimeout) {
            sec.appendChild(kvTable([['Error', errMsg + '. The comparison timed out; the file may be too large or complex. Reload and try again.']]));
          } else {
            sec.appendChild(kvTable([['Error', errMsg]]));
          }
        }
      });
  }

  /* ---------- file flow ---------- */

  function acceptFile(file, gen) {
    if (!file) return;
    // A call without a token (direct upload path) claims a fresh selection.
    const g = gen !== undefined ? gen : beginSelection();
    // A direct upload replaces any deep-linked example, so the URL must not
    // keep claiming that example is on screen.
    if (gen === undefined) setExampleParam(null);
    // Extension + content validation happens in inspect() after read; the
    // picker is restricted to .wasm already, but drops can bypass that.
    if (file.size > MAX_WASM_BYTES) {
      setStatus('err', 'file too large');
      showError(tooLargeMessage(file.size));
      return;
    }
    currentFile = file;
    candidateFile = null;
    candidateInput.value = '';
    candidateName.textContent = 'No candidate loaded';
    filebar.hidden = false;
    fname.textContent = file.name;
    fmeta.textContent = fmtSize(file.size) + ' · ' + (file.type || 'application/octet-stream');
    clearError();
    results.classList.add('hidden');
    results.innerHTML = '';
    clearInspection();
    inspected = false;
    setStatus('loading', 'inspecting…');
    inspectFile(file, g);
  }

  function inspectFile(file, gen) {
    file.arrayBuffer().then((buf) => {
      if (!isCurrent(gen)) return;
      if (buf.byteLength > MAX_WASM_BYTES) throw new Error(tooLargeMessage(buf.byteLength));
      // Transferred by post(): this thread's buffer detaches, and a retry
      // re-reads the retained File instead of touching a detached buffer.
      return post({ type: 'inspect', bytes: new Uint8Array(buf) });
    }).then((result) => {
      if (!isCurrent(gen)) return;
      const dur = (result && result.duration_ms !== undefined)
        ? ' · ' + result.duration_ms + ' ms' : '';
      setStatus('ok', 'inspection complete' + dur);
      render(result);
      compareFiles(gen);
    }).catch((err) => {
      if (!isCurrent(gen)) return;
      const errMsg = String(err && err.message ? err.message : err);
      const isTimeout = errMsg.includes('timed out');
      setStatus('err', isTimeout ? 'inspection timed out' : 'inspection failed');
      if (isTimeout) {
        showError('The inspection timed out (' + errMsg + '). ' +
          'The file may be too large or complex to process. ' +
          'You can reload the playground and try again, or try a smaller file.');
      } else {
        showError(errMsg);
      }
    });
  }

  function loadExample(key) {
    // Own-key check: inherited names (?example=constructor) are not examples
    // and are ignored silently, like any unknown deep-link value.
    if (!Object.prototype.hasOwnProperty.call(EXAMPLES, key)) return;
    const ex = EXAMPLES[key];
    setExampleParam(key);
    // Claim the selection slot now so a later click invalidates this fetch.
    const gen = beginSelection();
    if (key === 'us_new' && currentFile) {
      // Candidate example: the previous verdict no longer describes the
      // candidate being loaded, so it must leave the export immediately.
      lastVerdict = null;
    } else {
      // Base example: the previous report must not stay exportable while
      // the new base is still loading.
      clearInspection();
      results.classList.add('hidden');
      results.innerHTML = '';
    }
    setStatus('loading', 'loading example…');
    fetch(ex.asset, { cache: 'force-cache' })
      .then((res) => {
        if (!res.ok) throw new Error('HTTP ' + res.status);
        return res.arrayBuffer();
      })
      .then((buf) => {
        if (!isCurrent(gen)) return;
        const file = new File([new Uint8Array(buf)], ex.label, { type: 'application/wasm' });
        if (key === 'us_new' && currentFile) {
          if (file.size > MAX_WASM_BYTES) {
            setStatus('err', 'file too large');
            showCandidateError(tooLargeMessage(file.size));
            return;
          }
          candidateFile = file;
          candidateName.textContent = file.name;
          compareFiles(gen);
        } else {
          acceptFile(file, gen);
        }
      })
      .catch((err) => {
        if (!isCurrent(gen)) return;
        setStatus('err', 'example load failed');
        showError('Could not load the bundled example (' +
          (err && err.message ? err.message : err) + '). ' +
          'This only affects the examples — uploading your own .wasm still works.');
      });
  }

  function loadUrl(url) {
    const gen = beginSelection();
    currentFile = null;
    candidateFile = null;
    candidateInput.value = '';
    fileInput.value = '';
    candidateName.textContent = 'No candidate loaded';
    filebar.hidden = true;
    results.classList.add('hidden');
    results.innerHTML = '';
    clearInspection();
    inspected = false;
    clearError();

    if (!url) {
      setStatus('err', 'URL required');
      showError('Enter a URL to load a WASM contract.');
      return;
    }

    // A user-supplied URL is not the deep-linked example; clear the param.
    setExampleParam(null);
    setStatus('loading', 'loading URL…');
    fetch(url).catch((err) => {
      throw new Error('Fetch failed (' + (err && err.message ? err.message : err) +
        '). The host must allow cross-origin reads (CORS).');
    }).then((res) => {
      if (!res.ok) throw new Error('HTTP ' + res.status);
      return res.arrayBuffer();
    }).then((buf) => {
      if (!isCurrent(gen)) return;
      const bytes = new Uint8Array(buf);
      if (!bytes.length) throw new Error('The response was empty.');
      const fileName = url.split(/[?#]/, 1)[0].split('/').pop() || 'contract.wasm';
      const file = new File([bytes], fileName + ' (from URL)', { type: 'application/wasm' });
      acceptFile(file, gen);
    }).catch((err) => {
      if (!isCurrent(gen)) return;
      setStatus('err', 'URL load failed');
      showError('Could not load the contract URL (' +
        (err && err.message ? err.message : err) + ').');
    });
  }

  function reset() {
    // Invalidate any in-flight fetch/inspection so it cannot re-render after reset.
    beginSelection();
    setExampleParam(null);
    currentFile = null;
    candidateFile = null;
    candidateName.textContent = 'No candidate loaded';
    clearInspection();
    inspected = false;
    fileInput.value = '';
    candidateInput.value = '';
    filebar.hidden = true;
    results.classList.add('hidden');
    results.innerHTML = '';
    clearError();
    setStatus('', '');
    dropzone.focus();
  }

  /* ---------- events ---------- */

  fileInput.addEventListener('change', () => {
    if (fileInput.files && fileInput.files[0]) acceptFile(fileInput.files[0]);
  });

  urlForm.addEventListener('submit', (e) => {
    e.preventDefault();
    loadUrl(urlInput.value.trim());
  });

  candidateInput.addEventListener('change', () => {
    const file = candidateInput.files && candidateInput.files[0];
    if (!file || !currentFile) {
      candidateInput.value = '';
      if (!currentFile) showError('Inspect a base WASM before choosing a candidate.');
      return;
    }
    const gen = beginSelection();
    // Clear the previous verdict now, not in compareFiles: while the new
    // candidate is still being read, the export must not carry its verdict.
    lastVerdict = null;
    if (file.size > MAX_WASM_BYTES) {
      setStatus('err', 'file too large');
      showCandidateError(tooLargeMessage(file.size));
      return;
    }
    candidateFile = file;
    candidateName.textContent = file.name;
    compareFiles(gen);
  });

  ['dragenter', 'dragover'].forEach((evt) =>
    dropzone.addEventListener(evt, (e) => { e.preventDefault(); dropzone.classList.add('drag'); }));

  ['dragleave', 'drop'].forEach((evt) =>
    dropzone.addEventListener(evt, (e) => { e.preventDefault(); dropzone.classList.remove('drag'); }));

  dropzone.addEventListener('drop', (e) => {
    e.preventDefault();
    const files = e.dataTransfer && e.dataTransfer.files;
    if (files && files[0]) acceptFile(files[0]);
  });

  dropzone.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      fileInput.click();
    }
  });

  resetBtn.addEventListener('click', reset);

  function switchTab(tab) {
    const isXdr = tab === 'xdr';
    if (inspectorSection) inspectorSection.hidden = isXdr;
    if (xdrSection) xdrSection.hidden = !isXdr;
    if (navInspector) {
      navInspector.classList.toggle('active', !isXdr);
      if (isXdr) navInspector.removeAttribute?.('aria-current');
      else navInspector.setAttribute('aria-current', 'page');
    }
    if (navXdr) {
      navXdr.classList.toggle('active', isXdr);
      if (isXdr) navXdr.setAttribute('aria-current', 'page');
      else navXdr.removeAttribute?.('aria-current');
    }
  }

  function decodeXdr() {
    if (!xdrPayload) return Promise.resolve();
    const gen = ++xdrRequestGen;
    const payload = xdrPayload.value || '';
    const typeHint = xdrTypeHint ? xdrTypeHint.value : 'auto';

    if (xdrErrorBox) xdrErrorBox.hidden = true;
    if (xdrOutputWrap) xdrOutputWrap.hidden = true;

    return post({ type: 'decode', payload, typeHint }).then((jsonText) => {
      if (gen !== xdrRequestGen) return;
      if (xdrOutput) xdrOutput.textContent = jsonText;
      if (xdrCopySlot) {
        xdrCopySlot.innerHTML = '';
        xdrCopySlot.appendChild(copyBtn(jsonText));
      }
      if (xdrOutputWrap) xdrOutputWrap.hidden = false;
    }).catch((err) => {
      if (gen !== xdrRequestGen) return;
      if (xdrErrorMsg) xdrErrorMsg.textContent = err && err.message ? err.message : String(err);
      if (xdrErrorBox) xdrErrorBox.hidden = false;
    });
  }

  document.querySelectorAll('.example-btn').forEach((btn) => {
    btn.addEventListener('click', () => loadExample(btn.dataset.example));
  });

  if (navInspector) {
    navInspector.addEventListener('click', (e) => {
      e.preventDefault();
      switchTab('inspector');
    });
  }

  if (navXdr) {
    navXdr.addEventListener('click', (e) => {
      e.preventDefault();
      switchTab('xdr');
    });
  }

  if (xdrDecodeBtn) {
    xdrDecodeBtn.addEventListener('click', () => { decodeXdr(); });
  }

  /* ---------- worker responses ---------- */

  worker.onmessage = (e) => {
    const msg = e.data || {};
    const id = msg.id;
    if (id === 'boot') {
      if (msg.ok) {
        if (msg.payload && msg.payload.version) sdktVersion = msg.payload.version;
        modeChip.textContent = 'Local analysis — no RPC required';
      } else {
        // WASM runtime failed to load; keep the UI usable with a clear note.
        modeChip.textContent = 'WASM runtime unavailable';
        setStatus('err', 'WASM runtime failed to load');
        showError('The WASM runtime could not be initialised. Reload the page or check that the playground assets (wasm/*.wasm) are deployed next to this page.');
      }
      return;
    }
    const p = pending.get(id);
    if (!p) return;
    pending.delete(id);
    if (msg.ok) p.resolve(msg.payload);
    else p.reject(new Error(msg.error));
  };

  worker.onerror = (e) => {
    e.preventDefault();
    if (!pending.size) return;
    // Surface as a rejection so a hung/broken worker does not leave the UI
    // spinning forever.
    for (const [, p] of pending) p.reject(new Error('Worker error: ' + (e.message || 'unknown')));
    pending.clear();
    setStatus('err', 'worker error');
  };

  /* ---------- init ---------- */

  // Warm up WASM in the background so the first inspect is fast.
  post({ type: 'ping' }).then((payload) => {
    if (payload && payload.version) sdktVersion = payload.version;
  }).catch(() => {});

  // Deep link: ?example=us_old loads that bundled example without a click.
  // Missing or unknown values load nothing and show no error (loadExample
  // validates the key against EXAMPLES).
  const deepLinkExample =
    new URLSearchParams(globalThis.location?.search || '').get('example');
  if (deepLinkExample) loadExample(deepLinkExample);
  else if (globalThis.location?.hash === '#xdr') switchTab('xdr');
})();
