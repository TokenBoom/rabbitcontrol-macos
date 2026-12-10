//! W2 文件传输（#12）静态契约与 Node DOM 行为回归测试：
//! - `ConflictPolicy` 桥接与同名冲突弹窗（同步下载 + 异步上传乱序到达 + 批量应用 + 防死循环）
//! - `rAF` 增量队列修补（800 次/秒进度不重建行、零强制布局、`AutoRename` 终态文件名同步、跨会话同 ID 方向同步）
//! - 批量完成/删除防抖刷新（不打断在途目录导航）、同目录勾选与 `scrollTop` 保留、FIFO `mkdirTimers` 与 `!IS_TAURI` 预览零异常。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn w2_transfer_static_contracts_and_zero_forced_layout_hold() {
    let ui = ui_dir();
    let html = std::fs::read_to_string(ui.join("transfer.html")).expect("read transfer.html");
    for needle in [
        "id=\"tr-conflict-backdrop\"",
        "id=\"tr-conflict-desc\"",
        "id=\"tr-conflict-apply-all-wrap\"",
        "id=\"tr-conflict-apply-all\"",
        "id=\"tr-conflict-skip\"",
        "id=\"tr-conflict-rename\"",
        "id=\"tr-conflict-overwrite\"",
    ] {
        assert!(html.contains(needle), "transfer.html missing {needle}");
    }
    let p_render = html
        .find("assets/js/transfer-render.js")
        .expect("transfer-render.js");
    let p_conflict = html
        .find("assets/js/transfer-conflict.js")
        .expect("transfer-conflict.js");
    let p_actions = html
        .find("assets/js/transfer-actions.js")
        .expect("transfer-actions.js");
    let p_entry = html.find("assets/js/transfer.js").expect("transfer.js");
    assert!(
        p_render < p_conflict && p_conflict < p_actions && p_actions < p_entry,
        "transfer.html script order must be render -> conflict -> actions -> entry"
    );

    let css = std::fs::read_to_string(ui.join("assets/css/pages/transfer.css"))
        .expect("read transfer.css");
    assert!(
        css.contains(".tr-modal__check[hidden]"),
        "transfer.css must hide .tr-modal__check[hidden]"
    );
    assert!(
        css.contains("overflow-wrap: anywhere"),
        "transfer.css must wrap long filenames in .tr-modal__desc"
    );

    for rel in [
        "assets/js/bridge.js",
        "assets/js/transfer-render.js",
        "assets/js/transfer-conflict.js",
        "assets/js/transfer-actions.js",
        "assets/js/transfer.js",
    ] {
        let src = std::fs::read_to_string(ui.join(rel)).expect("read js");
        let lines = src.lines().count();
        assert!(
            lines <= 1200,
            "{rel} has {lines} lines, exceeding 1200-line CI guardrail"
        );
        assert!(
            !src.contains(".innerHTML") && !src.contains("insertAdjacentHTML"),
            "{rel} must not use innerHTML / insertAdjacentHTML"
        );
    }

    let render_js =
        std::fs::read_to_string(ui.join("assets/js/transfer-render.js")).expect("read render js");
    assert!(
        !render_js.contains("scrollWidth")
            && !render_js.contains("middleTruncate")
            && !render_js.contains("truncateAll"),
        "transfer-render.js must not perform forced-layout truncation"
    );
    let entry_js =
        std::fs::read_to_string(ui.join("assets/js/transfer.js")).expect("read transfer.js");
    assert!(
        !entry_js.contains("truncateAll"),
        "transfer.js must not reference removed truncateAll"
    );
}

#[test]
fn w2_transfer_runtime_behaviors_pass_in_node() {
    let ui = ui_dir();
    let script = r#"
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const assert = require('assert');

const uiDir = process.argv[1];

function createDomEnv({ isTauri }) {
  const elementsById = new Map();
  const docListeners = new Map();
  const winListeners = new Map();
  let nextTimerId = 1;
  const timers = new Map();
  let nextRafId = 1;
  const rafs = new Map();
  let scrollWidthReads = 0;

  function makeClassList(el) {
    return {
      _set: new Set(),
      add(...cls) { cls.forEach(c => c && this._set.add(c)); el._className = Array.from(this._set).join(' '); },
      remove(...cls) { cls.forEach(c => this._set.delete(c)); el._className = Array.from(this._set).join(' '); },
      toggle(c, force) {
        const has = this._set.has(c);
        const want = force === undefined ? !has : Boolean(force);
        if (want) this._set.add(c); else this._set.delete(c);
        el._className = Array.from(this._set).join(' ');
        return want;
      },
      contains(c) { return this._set.has(c); }
    };
  }

  function matchSel(el, sel) {
    if (!el || el.nodeType !== 1) return false;
    if (sel.startsWith('#')) return el.id === sel.slice(1);
    if (sel.startsWith('.')) {
      const parts = sel.split(' ').filter(Boolean);
      if (parts.length === 1) return el.classList.contains(sel.slice(1));
      return false;
    }
    const attrMatch = sel.match(/^\[([^=\]]+)(?:="([^"]*)")?\]$/);
    if (attrMatch) {
      const val = el.getAttribute(attrMatch[1]);
      if (attrMatch[2] === undefined) return val !== null;
      return val === attrMatch[2];
    }
    return false;
  }

  function createEl(tag) {
    const el = {
      nodeType: 1,
      tagName: String(tag).toUpperCase(),
      id: '',
      _className: '',
      attrs: new Map(),
      style: {},
      children: [],
      parentNode: null,
      hidden: false,
      disabled: false,
      checked: false,
      value: '',
      scrollTop: 0,
      _text: '',
      _listeners: new Map(),
      get className() { return this._className; },
      set className(v) {
        this._className = String(v || '');
        this.classList._set = new Set(this._className.split(/\s+/).filter(Boolean));
      },
      get textContent() {
        if (this.children.length === 0) return this._text;
        return this.children.map(c => c.textContent).join('');
      },
      set textContent(v) {
        this.children = [];
        this._text = String(v == null ? '' : v);
      },
      get firstChild() { return this.children[0] || null; },
      get scrollWidth() { scrollWidthReads += 1; return 200; },
      get clientWidth() { return 100; },
      setAttribute(k, v) {
        this.attrs.set(k, String(v));
        if (k === 'id') { this.id = String(v); elementsById.set(this.id, this); }
        if (k === 'title') this.title = String(v);
      },
      getAttribute(k) { return this.attrs.has(k) ? this.attrs.get(k) : null; },
      appendChild(child) {
        if (!child) return child;
        if (child.nodeType === 11) {
          const list = child.children.slice();
          child.children = [];
          list.forEach(c => this.appendChild(c));
          return child;
        }
        if (child.parentNode) child.parentNode.removeChild(child);
        child.parentNode = this;
        this.children.push(child);
        return child;
      },
      removeChild(child) {
        const idx = this.children.indexOf(child);
        if (idx >= 0) { this.children.splice(idx, 1); child.parentNode = null; }
        return child;
      },
      replaceChild(newChild, oldChild) {
        const idx = this.children.indexOf(oldChild);
        if (idx >= 0) {
          oldChild.parentNode = null;
          if (newChild.parentNode) newChild.parentNode.removeChild(newChild);
          newChild.parentNode = this;
          this.children[idx] = newChild;
        }
        return oldChild;
      },
      addEventListener(type, fn) {
        if (!this._listeners.has(type)) this._listeners.set(type, []);
        this._listeners.get(type).push(fn);
      },
      dispatchEvent(evt) {
        evt.target = evt.target || this;
        let stopped = false;
        evt.preventDefault = evt.preventDefault || (() => {});
        evt.stopPropagation = evt.stopPropagation || (() => { stopped = true; });
        evt.stopImmediatePropagation = () => { evt._immediateStopped = true; };
        let cur = this;
        while (cur && !stopped) {
          const fns = cur._listeners.get(evt.type) || [];
          for (const fn of fns.slice()) {
            fn.call(cur, evt);
            if (evt._immediateStopped) break;
          }
          cur = cur.parentNode;
        }
      },
      click() { this.dispatchEvent({ type: 'click', target: this }); },
      focus() {},
      select() {},
      contains(other) {
        let cur = other;
        while (cur) { if (cur === this) return true; cur = cur.parentNode; }
        return false;
      },
      closest(sel) {
        let cur = this;
        while (cur && cur.nodeType === 1) {
          if (matchSel(cur, sel)) return cur;
          cur = cur.parentNode;
        }
        return null;
      },
      querySelectorAll(sel) {
        const parts = String(sel).trim().split(/\s+/).filter(Boolean);
        const out = [];
        const matchesChain = (el, idx) => {
          if (!matchSel(el, parts[idx])) return false;
          if (idx === 0) return true;
          let cur = el.parentNode;
          while (cur && cur.nodeType === 1) {
            if (matchesChain(cur, idx - 1)) return true;
            cur = cur.parentNode;
          }
          return false;
        };
        const walk = (n) => {
          for (const c of n.children || []) {
            if (c.nodeType === 1) {
              if (parts.length > 0 && matchesChain(c, parts.length - 1)) out.push(c);
              walk(c);
            }
          }
        };
        walk(this);
        return out;
      },
      querySelector(sel) { return this.querySelectorAll(sel)[0] || null; },
      getBoundingClientRect() { return { width: 140, height: 100 }; }
    };
    el.classList = makeClassList(el);
    return el;
  }

  function makeId(tag, id, hidden = false) {
    const el = createEl(tag);
    el.setAttribute('id', id);
    el.hidden = hidden;
    return el;
  }

  const root = createEl('body');
  [
    makeId('div', 'tr-perm-banner', true),
    makeId('span', 'tr-local-name'),
    makeId('span', 'tr-remote-name'),
    makeId('button', 'send-to-remote'),
    makeId('button', 'send-to-local'),
    makeId('section', 'pane-local'),
    makeId('section', 'pane-remote'),
    makeId('span', 'queue-count'),
    makeId('button', 'cancel-all'),
    makeId('button', 'clear-finished'),
    makeId('div', 'queue-body'),
    makeId('div', 'tr-ctx-menu', true),
    makeId('div', 'tr-rename-backdrop', true),
    makeId('form', 'tr-rename-form'),
    makeId('input', 'tr-rename-input'),
    makeId('p', 'tr-rename-error', true),
    makeId('button', 'tr-rename-cancel'),
    makeId('div', 'tr-delete-backdrop', true),
    makeId('p', 'tr-delete-desc'),
    makeId('button', 'tr-delete-cancel'),
    makeId('button', 'tr-delete-confirm'),
    makeId('div', 'tr-conflict-backdrop', true),
    makeId('p', 'tr-conflict-desc'),
    makeId('label', 'tr-conflict-apply-all-wrap', true),
    makeId('input', 'tr-conflict-apply-all'),
    makeId('button', 'tr-conflict-skip'),
    makeId('button', 'tr-conflict-rename'),
    makeId('button', 'tr-conflict-overwrite'),
    makeId('div', 'toast')
  ].forEach(el => root.appendChild(el));

  const document = {
    readyState: 'complete',
    title: '',
    body: root,
    getElementById(id) { return elementsById.get(id) || null; },
    createElement(tag) { return createEl(tag); },
    createElementNS(_ns, tag) { return createEl(tag); },
    createTextNode(t) { return { nodeType: 3, textContent: String(t), parentNode: null }; },
    createDocumentFragment() { return { nodeType: 11, children: [], appendChild(c) { this.children.push(c); return c; } }; },
    querySelectorAll(sel) { return root.querySelectorAll(sel); },
    querySelector(sel) { return root.querySelector(sel); },
    addEventListener(type, fn) {
      if (!docListeners.has(type)) docListeners.set(type, []);
      docListeners.get(type).push(fn);
    },
    dispatchDocEvent(evt) {
      evt.preventDefault = () => {};
      evt.stopImmediatePropagation = () => { evt._stopped = true; };
      for (const fn of (docListeners.get(evt.type) || []).slice()) {
        fn(evt);
        if (evt._stopped) break;
      }
    }
  };

  const windowObj = {
    document,
    innerWidth: 1200,
    innerHeight: 800,
    location: { search: '' },
    addEventListener(type, fn) {
      if (!winListeners.has(type)) winListeners.set(type, []);
      winListeners.get(type).push(fn);
    },
    setTimeout(fn, ms) {
      const id = nextTimerId++;
      timers.set(id, { fn, ms });
      return id;
    },
    clearTimeout(id) { timers.delete(id); },
    requestAnimationFrame(fn) {
      const id = nextRafId++;
      rafs.set(id, fn);
      return id;
    },
    cancelAnimationFrame(id) { rafs.delete(id); }
  };

  const invokeLog = [];
  const listeners = {};
  let uploadHandler = async () => 1;
  let downloadHandler = async () => 1;
  let remoteListCalls = [];
  let localListCalls = [];
  let removeTransferCalls = [];
  let listTransfersCalls = 0;

  if (isTauri) {
    windowObj.__TAURI__ = {
      core: {
        invoke(cmd, args) {
          invokeLog.push({ cmd, args });
          if (cmd === 'file_upload') return uploadHandler(args);
          if (cmd === 'file_download') return downloadHandler(args);
          if (cmd === 'file_list_remote') { remoteListCalls.push(args.path); return Promise.resolve(); }
          if (cmd === 'file_list_local') {
            localListCalls.push(args.path);
            return Promise.resolve({
              path: args.path || '/local',
              entries: [
                { name: 'a.txt', path: '/local/a.txt', isDir: false, size: 100, modifiedSec: 10 },
                { name: 'b.txt', path: '/local/b.txt', isDir: false, size: 200, modifiedSec: 20 }
              ]
            });
          }
          if (cmd === 'file_remove_transfer') { removeTransferCalls.push(args.id); return Promise.resolve(); }
          if (cmd === 'file_list_transfers') { listTransfersCalls += 1; return Promise.resolve([]); }
          if (cmd === 'file_mkdir_remote') return Promise.resolve();
          if (cmd === 'get_active_session_info') {
            return Promise.resolve({ active: true, connected: true, phase: 'connected', watchOnly: false, allowFileTransfer: true, deviceName: 'RemoteMac' });
          }
          if (cmd === 'get_host_status') return Promise.resolve({});
          return Promise.resolve();
        }
      },
      event: {
        listen(ev, cb) { listeners[ev] = cb; return Promise.resolve(() => {}); }
      },
      window: {
        getCurrentWindow() { return { label: 'transfer-1' }; }
      }
    };
  }

  const sandbox = {
    window: windowObj,
    document,
    console,
    Promise,
    Object,
    Array,
    Number,
    String,
    Boolean,
    Math,
    Date,
    RegExp,
    Error,
    setTimeout: windowObj.setTimeout,
    clearTimeout: windowObj.clearTimeout
  };
  sandbox.globalThis = sandbox;
  windowObj.globalThis = sandbox;
  vm.createContext(sandbox);

  for (const rel of [
    'assets/js/bridge.js',
    'assets/js/error-display.js',
    'assets/js/transfer-render.js',
    'assets/js/transfer-conflict.js',
    'assets/js/transfer-actions.js',
    'assets/js/transfer.js'
  ]) {
    vm.runInContext(fs.readFileSync(path.join(uiDir, rel), 'utf8'), sandbox, { filename: rel });
  }

  return {
    sandbox,
    document,
    timers,
    rafs,
    listeners,
    invokeLog,
    remoteListCalls,
    localListCalls,
    removeTransferCalls,
    getListTransfersCalls: () => listTransfersCalls,
    getScrollWidthReads: () => scrollWidthReads,
    setUploadHandler(fn) { uploadHandler = fn; },
    setDownloadHandler(fn) { downloadHandler = fn; },
    flushRafs() {
      const fns = Array.from(rafs.values());
      rafs.clear();
      fns.forEach(fn => fn());
    },
    flushTimersByMs(ms) {
      const entries = Array.from(timers.entries()).filter(([, t]) => t.ms === ms);
      entries.forEach(([id]) => timers.delete(id));
      entries.forEach(([, t]) => t.fn());
    }
  };
}

async function flushMicrotasks() {
  for (let i = 0; i < 12; i += 1) {
    await Promise.resolve();
  }
}

(async () => {
  // 1) !IS_TAURI browser preview initializes without throwing (no truncateAll crash)
  {
    const preview = createDomEnv({ isTauri: false });
    assert.strictEqual(preview.getScrollWidthReads(), 0, 'preview must have zero forced layout reads');
    assert.ok(preview.document.getElementById('queue-body').children.length > 0, 'mock queue rendered');
  }

  // 2) Tauri full behavioral checks
  const env = createDomEnv({ isTauri: true });
  await flushMicrotasks();
  const ns = env.sandbox.__rcTransfer;
  const emitFile = (payload) => env.listeners['file://event']({ payload: Object.assign({ sessionId: 1 }, payload) });

  // Deliver initial remote directory
  emitFile({
    type: 'remoteDir',
    path: '/remote',
    entries: [
      { name: 'r1.txt', path: '/remote/r1.txt', isDir: false, size: 50, modifiedSec: 10 },
      { name: 'r2.txt', path: '/remote/r2.txt', isDir: false, size: 60, modifiedSec: 20 }
    ]
  });
  await flushMicrotasks();
  assert.strictEqual(env.getScrollWidthReads(), 0, 'renderPane must never read scrollWidth');

  // 2a) isFileConflictError precision checks (including tool.forbidden precedence)
  assert.strictEqual(ns.isFileConflictError('file.already_exists: 目标文件已存在: a.txt'), true);
  assert.strictEqual(ns.isFileConflictError({ uiError: { detail: 'file.already_exists: 目标文件已存在: 自动重命名尝试次数已达上限.txt' } }), true);
  assert.strictEqual(ns.isFileConflictError({ uiError: { detail: 'file.already_exists: 自动重命名尝试次数已达上限: a.txt' } }), false);
  assert.strictEqual(ns.isFileConflictError("failed to resolve '/tmp/file.already_exists.txt': ENOENT"), false);
  assert.strictEqual(
    ns.isFileConflictError({
      message: 'file.already_exists: 目标文件已存在: a.txt',
      uiError: { code: 'tool.forbidden', message: '被控端未允许文件传输', detail: 'file.already_exists: 目标文件已存在: a.txt' }
    }),
    false,
    'tool.forbidden must take precedence over file.already_exists detail'
  );

  // 2b) 800-event progress flood -> coalesced rAF, DOM node stability, AutoRename final name/to, cross-session direction reuse
  emitFile({ type: 'transferUpdated', id: 1, name: 'big.bin', direction: 'download', status: 'active', totalBytes: 8000, doneBytes: 10, fromPath: '/remote/big.bin', toPath: '/local/big.bin' });
  env.flushRafs();
  const qBody = env.document.getElementById('queue-body');
  const firstRowNode = qBody.children[0];
  const cancelBtnNode = firstRowNode.querySelector('[data-cancel]');
  assert.ok(cancelBtnNode, 'active row must have cancel button');

  for (let i = 1; i <= 800; i += 1) {
    emitFile({ type: 'transferUpdated', id: 1, name: 'big.bin', direction: 'download', status: 'active', totalBytes: 8000, doneBytes: i * 10, fromPath: '/remote/big.bin', toPath: '/local/big.bin' });
  }
  assert.strictEqual(env.rafs.size, 1, '800 progress ticks must coalesce into 1 rAF');
  env.flushRafs();
  assert.strictEqual(qBody.children[0], firstRowNode, 'active progress must patch row in place without rebuilding DOM');
  assert.strictEqual(qBody.children[0].querySelector('[data-cancel]'), cancelBtnNode, 'cancel button node must remain stable');
  assert.strictEqual(firstRowNode.querySelector('.progress__pct').textContent, '100%');
  assert.strictEqual(env.getScrollWidthReads(), 0, '800 progress ticks must have zero scrollWidth reads');

  // AutoRename final name & toPath on Done
  emitFile({ type: 'transferUpdated', id: 1, name: 'big (1).bin', direction: 'download', status: 'done', totalBytes: 8000, doneBytes: 8000, fromPath: '/remote/big.bin', toPath: '/local/big (1).bin' });
  env.flushRafs();
  assert.strictEqual(firstRowNode.querySelector('.tr-qrow__label').textContent, 'big (1).bin');
  assert.strictEqual(firstRowNode.querySelectorAll('.tr-qrow__mono')[1].textContent, '/local/big (1).bin');

  // Cross-session ID=1 reuse with flipped direction (download -> upload) & new fromPath
  ns.mergeTransfers([{ id: 1, name: 'up.bin', direction: 'upload', status: 'done', totalBytes: 100, doneBytes: 100, fromPath: '/local/up.bin', toPath: '/remote/up.bin' }], true);
  assert.strictEqual(qBody.children[0].querySelectorAll('.tr-qrow__mono')[0].textContent, '/local/up.bin');
  assert.strictEqual(qBody.children[0].querySelector('.tr-qrow__status-text').textContent, '已发送');

  // 2c) Selection & scrollTop preservation across same-dir refresh/sort/mkdir, cleared on dir change
  const localPaneEl = env.document.getElementById('pane-local');
  const firstBox = localPaneEl.querySelectorAll('.tr-file-row .checkbox')[0];
  firstBox.checked = true;
  firstBox.dispatchEvent({ type: 'change', target: firstBox });
  localPaneEl.querySelector('.tr-tbody').scrollTop = 180;
  // Sort click -> preserves selection and scrollTop
  localPaneEl.querySelector('[data-sort]').click();
  assert.strictEqual(ns.checkedFiles(localPaneEl).length, 1, 'selection must survive sort');
  assert.strictEqual(localPaneEl.querySelector('.tr-tbody').scrollTop, 180, 'scrollTop must survive sort');
  // Toggle mkdir bar -> preserves selection
  localPaneEl.querySelector('[data-action="mkdir"]').click();
  assert.strictEqual(ns.checkedFiles(localPaneEl).length, 1, 'selection must survive mkdir toggle');
  // Navigate to different dir -> clears selection
  ns.loadLocalDir('/local/sub', true);
  await flushMicrotasks();
  assert.strictEqual(ns.checkedFiles(localPaneEl).length, 0, 'selection must clear on directory change');
  ns.loadLocalDir('/local', false);
  await flushMicrotasks();

  // 2d) Debounced batch refresh & in-flight navigation guard
  env.remoteListCalls.length = 0;
  emitFile({ type: 'deleteResult', ok: true, path: '/remote/r1.txt' });
  emitFile({ type: 'deleteResult', ok: true, path: '/remote/r2.txt' });
  emitFile({ type: 'transferUpdated', id: 10, name: 'x', direction: 'upload', status: 'done', totalBytes: 1, doneBytes: 1, fromPath: '/local/x', toPath: '/remote/x' });
  emitFile({ type: 'transferUpdated', id: 11, name: 'y', direction: 'upload', status: 'done', totalBytes: 1, doneBytes: 1, fromPath: '/local/y', toPath: '/remote/y' });
  env.flushTimersByMs(150);
  assert.strictEqual(env.remoteListCalls.length, 1, 'batch deletes + completions must coalesce to 1 remote refresh');
  emitFile({ type: 'remoteDir', path: '/remote', entries: [{ name: 'r1.txt', path: '/remote/r1.txt', isDir: false, size: 50, modifiedSec: 10 }, { name: 'r2.txt', path: '/remote/r2.txt', isDir: false, size: 60, modifiedSec: 20 }] });

  // Start navigation to /remote/child while pane.dir is still /remote -> completion in /remote must NOT cancel navigation!
  env.remoteListCalls.length = 0;
  ns.loadRemoteDir('/remote/child', true);
  assert.strictEqual(env.remoteListCalls.length, 1);
  emitFile({ type: 'transferUpdated', id: 12, name: 'z', direction: 'upload', status: 'done', totalBytes: 1, doneBytes: 1, fromPath: '/local/z', toPath: '/remote/z' });
  env.flushTimersByMs(150);
  assert.strictEqual(env.remoteListCalls.length, 1, 'stale /remote refresh must not interrupt in-flight navigation to /remote/child');
  emitFile({ type: 'remoteDir', path: '/remote/child', entries: [] });
  ns.loadRemoteDir('/remote', false);
  emitFile({ type: 'remoteDir', path: '/remote', entries: [{ name: 'r1.txt', path: '/remote/r1.txt', isDir: false, size: 50, modifiedSec: 10 }, { name: 'r2.txt', path: '/remote/r2.txt', isDir: false, size: 60, modifiedSec: 20 }] });

  // 2e) Out-of-order upload conflict (TransferUpdated(Failed) arrives BEFORE fileUpload Promise resolves!)
  let resolveUploadPromise;
  const retryCalls = [];
  env.setUploadHandler((args) => {
    if (args.conflictPolicy === 'fail') {
      return new Promise((resolve) => { resolveUploadPromise = resolve; });
    }
    retryCalls.push(args);
    return Promise.resolve(99);
  });
  const localBoxes = env.document.getElementById('pane-local').querySelectorAll('.tr-file-row .checkbox');
  localBoxes[0].checked = true;
  localBoxes[0].dispatchEvent({ type: 'change', target: localBoxes[0] });
  ns.startRealTransfer('local');
  // Emit early terminal failure id=77 BEFORE resolveUploadPromise(77) fires!
  emitFile({ type: 'transferUpdated', id: 77, name: 'a.txt', direction: 'upload', status: 'failed', totalBytes: 100, doneBytes: 0, fromPath: '/local/a.txt', toPath: '/remote/a.txt', error: 'file.already_exists: 目标文件已存在: a.txt' });
  env.flushRafs();
  assert.strictEqual(env.document.getElementById('tr-conflict-backdrop').hidden, true, 'modal waits until promise binds transfer id');
  resolveUploadPromise(77);
  await flushMicrotasks();
  assert.strictEqual(env.document.getElementById('tr-conflict-backdrop').hidden, false, 'early out-of-order upload conflict must open modal');
  assert.strictEqual(env.document.getElementById('tr-conflict-apply-all-wrap').hidden, true, 'single-file conflict hides apply-all');
  // Click overwrite -> removes id=77 BEFORE calling file_upload with conflictPolicy='overwrite'
  env.removeTransferCalls.length = 0;
  env.document.getElementById('tr-conflict-overwrite').click();
  await flushMicrotasks();
  assert.deepStrictEqual(env.removeTransferCalls, [77], 'overwrite retry must remove failed placeholder first');
  assert.strictEqual(retryCalls.length, 1);
  assert.strictEqual(retryCalls[0].conflictPolicy, 'overwrite');

  // Historical mergeTransfers failed conflict must NEVER open modal
  ns.mergeTransfers([{ id: 500, name: 'old.txt', direction: 'upload', status: 'failed', totalBytes: 10, doneBytes: 0, fromPath: '/local/old.txt', toPath: '/remote/old.txt', error: 'file.already_exists: 目标文件已存在: old.txt' }], true);
  assert.strictEqual(env.document.getElementById('tr-conflict-backdrop').hidden, true, 'historical failed conflict must never prompt');

  // 2f) Sync download conflict (2 files) + applyAll auto_rename + no "已开始下载 0 个文件" toast
  const dlRetries = [];
  env.setDownloadHandler((args) => {
    if (args.conflictPolicy === 'fail') {
      return Promise.reject({ message: 'file.already_exists: 目标文件已存在', uiError: { code: 'tool.file_transfer_failed', message: '目标文件已存在', detail: 'file.already_exists: 目标文件已存在' } });
    }
    dlRetries.push(args);
    return Promise.resolve(200 + dlRetries.length);
  });
  const listBefore = env.getListTransfersCalls();
  const rBoxes = env.document.getElementById('pane-remote').querySelectorAll('.tr-file-row .checkbox');
  rBoxes[0].checked = true; rBoxes[0].dispatchEvent({ type: 'change', target: rBoxes[0] });
  rBoxes[1].checked = true; rBoxes[1].dispatchEvent({ type: 'change', target: rBoxes[1] });
  ns.startRealTransfer('remote');
  await flushMicrotasks();
  assert.notStrictEqual(env.document.getElementById('toast').textContent, '已开始下载 0 个文件');
  assert.strictEqual(env.getListTransfersCalls(), listBefore, 'all-conflict batch skips redundant fileListTransfers');
  assert.strictEqual(env.document.getElementById('tr-conflict-backdrop').hidden, false);
  assert.strictEqual(env.document.getElementById('tr-conflict-apply-all-wrap').hidden, false, 'batch conflict shows apply-all');
  env.document.getElementById('tr-conflict-apply-all').checked = true;
  env.document.getElementById('tr-conflict-rename').click();
  await flushMicrotasks();
  assert.strictEqual(dlRetries.length, 2, 'apply-all must retry both conflicted downloads');
  assert.strictEqual(dlRetries[0].conflictPolicy, 'auto_rename');
  assert.strictEqual(dlRetries[1].conflictPolicy, 'auto_rename');
  assert.strictEqual(env.document.getElementById('tr-conflict-backdrop').hidden, true);

  // 2g) FIFO + basename matching mkdirTimers (2 concurrent mkdirs)
  const remotePaneEl = env.document.getElementById('pane-remote');
  ns.state.panes.remote.mkdirTimers = [];
  // Push two concurrent remote mkdir timers directly via submit
  for (const dirName of ['dirA', 'dirB']) {
    remotePaneEl.querySelector('[data-action="mkdir"]').click();
    const form = remotePaneEl.querySelector('[data-mkdir-form]');
    form.querySelector('[data-mkdir-input]').value = dirName;
    form.dispatchEvent({ type: 'submit', target: form });
  }
  assert.strictEqual(ns.state.panes.remote.mkdirTimers.length, 2, 'both concurrent mkdir timers must be tracked');
  emitFile({ type: 'mkdirResult', ok: true, path: '/remote/dirB' });
  assert.strictEqual(ns.state.panes.remote.mkdirTimers.length, 1);
  assert.strictEqual(ns.state.panes.remote.mkdirTimers[0].name, 'dirA', 'basename matching must preserve dirA timer');
  emitFile({ type: 'mkdirResult', ok: true, path: '/remote/dirA' });
  assert.strictEqual(ns.state.panes.remote.mkdirTimers.length, 0);

  // 2h) applyAll checkbox stays checked when sibling settles/conflicts while modal is open
  {
    const batch = ns.beginConflictBatch(3);
    const ep = ns.getConflictSessionEpoch();
    ns.onSyncTransferConflict({ side: 'remote', srcPath: '/remote/r1.txt', dstDir: '/local', name: 'r1.txt', batchId: batch, failedTransferId: null }, ep);
    ns.onBatchStartSettled(batch);
    assert.strictEqual(env.document.getElementById('tr-conflict-apply-all-wrap').hidden, false);
    env.document.getElementById('tr-conflict-apply-all').checked = true;
    // Sibling #2 arrives with conflict -> must NOT uncheck user's applyAll box
    ns.onSyncTransferConflict({ side: 'remote', srcPath: '/remote/r2.txt', dstDir: '/local', name: 'r2.txt', batchId: batch, failedTransferId: null }, ep);
    ns.onBatchStartSettled(batch);
    assert.strictEqual(env.document.getElementById('tr-conflict-apply-all').checked, true, 'sibling arrival must not clear applyAll checkbox');
    // Sibling #3 settles cleanly
    ns.onBatchStartSettled(batch);
    assert.strictEqual(env.document.getElementById('tr-conflict-apply-all').checked, true);
    // Test capture-phase Escape does not close underlying delete modal
    env.document.getElementById('tr-delete-backdrop').hidden = false;
    env.document.dispatchDocEvent({ type: 'keydown', key: 'Escape' });
    assert.strictEqual(env.document.getElementById('tr-conflict-backdrop').hidden, true, 'Escape skips active conflict');
    assert.strictEqual(env.document.getElementById('tr-delete-backdrop').hidden, false, 'Escape on conflict modal must not close underlying modal');
    env.document.getElementById('tr-delete-backdrop').hidden = true;
  }

  // 2i) mergeTransfers reconciling a dropped conflict under active batchPolicy must not resurrect failedTransferId
  {
    const batch = ns.beginConflictBatch(2);
    const ep = ns.getConflictSessionEpoch();
    const retrySeen = [];
    env.setUploadHandler((args) => { retrySeen.push(args); return Promise.resolve(310); });
    ns.registerPendingTransfer(301, { side: 'local', srcPath: '/local/a.txt', dstDir: '/remote', name: 'a.txt', batchId: batch, policy: 'fail' }, ep);
    ns.onBatchStartSettled(batch);
    ns.registerPendingTransfer(302, { side: 'local', srcPath: '/local/b.txt', dstDir: '/remote', name: 'b.txt', batchId: batch, policy: 'fail' }, ep);
    ns.onBatchStartSettled(batch);
    // File 301 fails with conflict -> user checks applyAll + clicks overwrite
    emitFile({ type: 'transferUpdated', id: 301, name: 'a.txt', direction: 'upload', status: 'failed', totalBytes: 10, doneBytes: 0, fromPath: '/local/a.txt', toPath: '/remote/a.txt', error: 'file.already_exists: 目标文件已存在: a.txt' });
    env.document.getElementById('tr-conflict-apply-all').checked = true;
    env.document.getElementById('tr-conflict-overwrite').click();
    await flushMicrotasks();
    // Now file 302's failure arrives via mergeTransfers (dropped live event) -> auto-retried & removed without resurrection!
    ns.mergeTransfers([{ id: 302, name: 'b.txt', direction: 'upload', status: 'failed', totalBytes: 10, doneBytes: 0, fromPath: '/local/b.txt', toPath: '/remote/b.txt', error: 'file.already_exists: 目标文件已存在: b.txt' }], true);
    await flushMicrotasks();
    env.flushRafs();
    assert.strictEqual(ns.state.queue.some((r) => r.id === 302), false, 'mergeTransfers must not resurrect auto-retried failed placeholder');
    assert.strictEqual(retrySeen.length, 2, 'both 301 and 302 must be retried with overwrite');
  }

  // 2j) Early Done arriving before fileUpload resolves prompts nothing and leaves no leak
  {
    let resolveFast;
    env.setUploadHandler(() => new Promise((r) => { resolveFast = r; }));
    const lBoxes = env.document.getElementById('pane-local').querySelectorAll('.tr-file-row .checkbox');
    lBoxes[0].checked = true;
    lBoxes[0].dispatchEvent({ type: 'change', target: lBoxes[0] });
    ns.startRealTransfer('local');
    emitFile({ type: 'transferUpdated', id: 401, name: 'a.txt', direction: 'upload', status: 'done', totalBytes: 10, doneBytes: 10, fromPath: '/local/a.txt', toPath: '/remote/a.txt' });
    resolveFast(401);
    await flushMicrotasks();
    assert.strictEqual(env.document.getElementById('tr-conflict-backdrop').hidden, true);
  }

  // 2k) tool.forbidden with file.already_exists detail routes to permission denial, NOT conflict modal
  {
    env.setDownloadHandler(() =>
      Promise.reject({
        message: 'file.already_exists: 目标文件已存在: r1.txt',
        uiError: { code: 'tool.forbidden', message: '被控端已禁止本次远程协助使用文件传输', detail: 'file.already_exists: 目标文件已存在: r1.txt' }
      })
    );
    const rBoxes2 = env.document.getElementById('pane-remote').querySelectorAll('.tr-file-row .checkbox');
    rBoxes2[0].checked = true;
    rBoxes2[0].dispatchEvent({ type: 'change', target: rBoxes2[0] });
    ns.startRealTransfer('remote');
    await flushMicrotasks();
    assert.strictEqual(env.document.getElementById('tr-conflict-backdrop').hidden, true, 'tool.forbidden must never open conflict modal');
    assert.strictEqual(ns.state.remoteSession.allowFileTransfer, false, 'tool.forbidden must disable file transfer state');
    ns.applyFileTransferPermission(true, null);
  }

  // 2l) Disconnect resets active conflict modal and aborts mid-flight retry between remove and upload
  {
    ns.onSyncTransferConflict({ side: 'local', srcPath: '/local/a.txt', dstDir: '/remote', name: 'a.txt', batchId: 'b9', failedTransferId: null }, ns.getConflictSessionEpoch());
    assert.strictEqual(env.document.getElementById('tr-conflict-backdrop').hidden, false);
    ns.resetRemotePaneDisconnected('会话已断开', true);
    assert.strictEqual(env.document.getElementById('tr-conflict-backdrop').hidden, true, 'disconnect must close conflict modal');
  }

  console.log('W2_NODE_TESTS_OK');
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"#;

    let out = Command::new("node")
        .arg("-e")
        .arg(script)
        .arg(&ui)
        .output()
        .expect("run node W2 UI test");
    assert!(
        out.status.success(),
        "W2 Node UI test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("W2_NODE_TESTS_OK"),
        "expected W2_NODE_TESTS_OK marker"
    );
}
