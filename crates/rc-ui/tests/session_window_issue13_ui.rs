//! 会话/窗口（#13）回归测试：
//! - Tauri 真实会话零 Mock 分辨率预设、协商前禁用占位与点击/持久化拦截、协商/晚开 Hud 正常放行、断连/重连恢复禁用态
//! - `!IS_TAURI` 浏览器预览仍保留 `DEFAULT_MOCK_PRESETS`
//! - `onSessionScaleFactorChanged` 触发合批防抖的 `__rcScheduleStageRectSync()`。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn issue13_resolution_mock_isolation_and_scale_sync_pass_in_node() {
    let ui = ui_dir();
    let script = r#"
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const assert = require('assert');

const uiDir = process.argv[1];

function makeEl(tag) {
  const el = {
    nodeType: 1,
    tagName: String(tag).toUpperCase(),
    className: '',
    attrs: new Map(),
    style: {},
    children: [],
    parentNode: null,
    hidden: false,
    disabled: false,
    textContent: '',
    classList: {
      _s: new Set(),
      add(c) { this._s.add(c); },
      remove(c) { this._s.delete(c); },
      toggle(c, f) { const w = f === undefined ? !this._s.has(c) : Boolean(f); if (w) this._s.add(c); else this._s.delete(c); return w; },
      contains(c) { return this._s.has(c); }
    },
    setAttribute(k, v) { this.attrs.set(k, String(v)); },
    getAttribute(k) { return this.attrs.has(k) ? this.attrs.get(k) : null; },
    appendChild(c) { if (c) { c.parentNode = this; this.children.push(c); } return c; },
    removeChild(c) { const i = this.children.indexOf(c); if (i >= 0) { this.children.splice(i, 1); c.parentNode = null; } return c; },
    get firstChild() { return this.children[0] || null; },
    addEventListener(type, fn) { (this._l = this._l || {})[type] = (this._l[type] || []).concat(fn); },
    querySelectorAll() { return []; },
    querySelector() { return null; },
    getBoundingClientRect() { return { left: 0, top: 36, width: 1200, height: 800 }; }
  };
  return el;
}

function loadSessionModules(isTauri) {
  let nextTimerId = 1;
  const timers = new Map();
  let nextRafId = 1;
  const rafs = new Map();
  const savePrefsCalls = [];
  const sessionCmdCalls = [];
  const stageRectCalls = [];
  let scaleFactorCb = null;

  const byId = new Map();
  const reg = (id, tag = 'div') => { const e = makeEl(tag); byId.set(id, e); return e; };
  reg('session-window');
  reg('session-stage');
  const screenResListEl = reg('screen-res-list');
  const screenMainResListEl = reg('screen-main-res-list');
  const screenMoreEl = reg('screen-more-menu');
  screenMoreEl.hidden = true;
  const screenMoreResListEl = reg('screen-more-res-list');

  const document = {
    hidden: false,
    title: '',
    createElement: makeEl,
    createElementNS: (_ns, t) => makeEl(t),
    getElementById: (id) => byId.get(id) || null,
    querySelector: () => null,
    querySelectorAll: () => [],
    addEventListener() {}
  };
  const windowObj = {
    document,
    location: { search: '', hash: '' },
    innerWidth: 1200,
    innerHeight: 836,
    addEventListener() {},
    setTimeout(fn, ms) { const id = nextTimerId++; timers.set(id, { fn, ms }); return id; },
    clearTimeout(id) { timers.delete(id); },
    requestAnimationFrame(fn) { const id = nextRafId++; rafs.set(id, fn); return id; },
    cancelAnimationFrame(id) { rafs.delete(id); },
    getComputedStyle() { return { fontSize: '14px' }; },
    RCBridge: {
      isTauri,
      saveStreamPrefs(p) { savePrefsCalls.push(p); return Promise.resolve(); },
      sessionCommand(c) { sessionCmdCalls.push(c); return Promise.resolve(); },
      stageRect(r) { stageRectCalls.push(r); return Promise.resolve(); },
      onSessionScaleFactorChanged(cb) { scaleFactorCb = cb; return Promise.resolve(() => {}); }
    }
  };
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
    isFinite,
    URLSearchParams,
    setTimeout: windowObj.setTimeout,
    clearTimeout: windowObj.clearTimeout
  };
  sandbox.globalThis = sandbox;
  windowObj.globalThis = sandbox;
  vm.createContext(sandbox);

  for (const rel of [
    'assets/js/session-state.js',
    'assets/js/session-resolution.js',
    'assets/js/session-input.js'
  ]) {
    vm.runInContext(fs.readFileSync(path.join(uiDir, rel), 'utf8'), sandbox, { filename: rel });
  }

  const ns = sandbox.__rcSession;
  ns.toast = () => {};
  ns.createSvgIcon = () => makeEl('svg');
  ns.isAnySessionModalOpen = () => false;

  let nestedClosed = 0;

  const ctx = ns.createSessionContext();
  assert.ok(ctx, 'createSessionContext must succeed');
  ctx.fn.selectRecommendedPreset = () => null;
  ctx.fn.effectiveCodec = () => 'hevc';
  ctx.fn.buildHighRefreshSwitchToast = () => ({ text: '', autoHevc: false });
  ctx.fn.syncCodecMenuUi = () => {};
  ctx.fn.syncFpsMenuUi = () => {};
  ctx.fn.syncAdvisoryHints = () => {};
  ctx.fn.applyHudResolutionRows = () => {};
  ctx.fn.closePopover = () => {};
  ctx.fn.closeNestedMenu = () => { nestedClosed += 1; screenMoreEl.hidden = true; };

  ns.initResolution(ctx);
  ns.initInput(ctx);

  return {
    ns,
    ctx,
    windowObj,
    timers,
    rafs,
    screenResListEl,
    screenMainResListEl,
    screenMoreResListEl,
    screenMoreEl,
    savePrefsCalls,
    sessionCmdCalls,
    stageRectCalls,
    getNestedClosed: () => nestedClosed,
    triggerScaleFactor: (sf) => scaleFactorCb && scaleFactorCb({ scaleFactor: sf })
  };
}

// 1) Tauri real session: zero mock presets, pre-negotiation disabled placeholder, clicks blocked
{
  const env = loadSessionModules(true);
  const { ctx, screenResListEl, savePrefsCalls, sessionCmdCalls } = env;
  assert.strictEqual(ctx.state.streamState.presets.length, 0, 'Tauri initial presets must be empty');
  assert.strictEqual(ctx.fn.buildFallbackPresets(0, 0).length, 0, 'buildFallbackPresets(0,0) in Tauri must be empty');

  ctx.fn.renderAllResolutionLists();
  assert.strictEqual(screenResListEl.children.length, 1);
  const placeholder = screenResListEl.children[0];
  assert.strictEqual(placeholder.disabled, true);
  assert.strictEqual(placeholder.getAttribute('aria-disabled'), 'true');
  assert.strictEqual(placeholder.textContent, '等待会话协商…');

  // Pre-negotiation selectResolutionPreset must NOT send command or persist prefs
  ctx.fn.selectResolutionPreset(3024, 1964);
  assert.strictEqual(savePrefsCalls.length, 0, 'must not saveStreamPrefs before negotiation');
  assert.strictEqual(sessionCmdCalls.length, 0, 'must not send set_stream_params before negotiation');

  // Late-opened Hud-only session (realSessionActive + lifecycle 'active' + width/height > 0, no seenNegotiated/hasDisplayConfig)
  ctx.state.realSessionActive = true;
  ctx.state.sessionLifecycleState = 'active';
  ctx.state.streamState.width = 1920;
  ctx.state.streamState.height = 1080;
  ctx.state.streamState.presets = ctx.fn.buildFallbackPresets(1920, 1080);
  ctx.fn.renderAllResolutionLists();
  assert.ok(screenResListEl.children.length >= 2, 'Hud-only late session renders real fallback presets');
  assert.strictEqual(screenResListEl.children[0].disabled, false);

  ctx.fn.selectResolutionPreset(1920, 1080);
  assert.strictEqual(savePrefsCalls.length, 1);
  assert.strictEqual(sessionCmdCalls.length, 1);
  assert.strictEqual(sessionCmdCalls[0].type, 'set_stream_params');

  // Connecting / session_switching with stale stream dims must NOT allow resolution switching!
  ctx.state.sessionLifecycleState = 'connecting';
  ctx.fn.renderAllResolutionLists();
  assert.strictEqual(screenResListEl.children.length, 1);
  assert.strictEqual(screenResListEl.children[0].disabled, true);
  ctx.fn.selectResolutionPreset(1280, 720);
  assert.strictEqual(savePrefsCalls.length, 1, 'connecting state must block saveStreamPrefs even with stale dims');
  assert.strictEqual(sessionCmdCalls.length, 1, 'connecting state must block set_stream_params');

  // Re-activate, open "更多" submenu, then disconnect -> must close screenMoreEl exactly once and disable menu
  ctx.state.sessionLifecycleState = 'active';
  ctx.fn.renderAllResolutionLists();
  env.screenMoreEl.hidden = false;
  const beforeClosed = env.getNestedClosed();
  ctx.state.realSessionActive = false;
  ctx.state.sessionLifecycleState = 'reconnecting';
  ctx.state.seenNegotiated = false;
  ctx.fn.renderAllResolutionLists();
  assert.strictEqual(screenResListEl.children.length, 1);
  assert.strictEqual(screenResListEl.children[0].disabled, true);
  assert.strictEqual(env.getNestedClosed(), beforeClosed + 1, 'disconnect/reconnecting must invoke closeNestedMenu');
  assert.strictEqual(env.screenMoreEl.hidden, true, 'open More menu must be hidden on disconnect');

  // ScaleFactorChanged coalesces timers (5 bursts -> only 1 rAF + 2 timeouts active)
  for (let i = 0; i < 5; i += 1) {
    env.triggerScaleFactor(i % 2 === 0 ? 2.0 : 1.0);
  }
  assert.strictEqual(env.rafs.size, 1, 'burst ScaleFactorChanged must coalesce to 1 rAF');
  assert.strictEqual(env.timers.size, 2, 'burst ScaleFactorChanged must coalesce to 1x120ms + 1x350ms');
  // Flush rAF -> sends stageRect
  Array.from(env.rafs.values()).forEach((fn) => fn());
  env.rafs.clear();
  assert.strictEqual(env.stageRectCalls.length, 1);
}

// 2) Browser preview (!IS_TAURI): DEFAULT_MOCK_PRESETS still intact
{
  const preview = loadSessionModules(false);
  assert.ok(preview.ctx.state.streamState.presets.length > 0, 'preview keeps DEFAULT_MOCK_PRESETS');
  preview.ctx.fn.renderAllResolutionLists();
  assert.ok(preview.screenResListEl.children.length > 1);
  assert.strictEqual(preview.screenResListEl.children[0].disabled, false);
}

console.log('ISSUE13_UI_TESTS_OK');
"#;

    let out = Command::new("node")
        .arg("-e")
        .arg(script)
        .arg(&ui)
        .output()
        .expect("run node issue13 UI test");
    assert!(
        out.status.success(),
        "issue13 Node UI test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("ISSUE13_UI_TESTS_OK"),
        "expected ISSUE13_UI_TESTS_OK marker"
    );
}
