//! T9：FPS 显示器上限门控、Compute-BWE 自适应降档 UI/去重提示、防竞态回滚与零 `innerHTML` 回归测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn touched_session_and_terminal_scripts_contain_zero_innerhtml() {
    let js_dir = ui_dir().join("assets/js");
    for name in [
        "terminal.js",
        "session-state.js",
        "session-quality.js",
        "session-resolution.js",
        "session-lifecycle.js",
        "session-hud.js",
    ] {
        let content = std::fs::read_to_string(js_dir.join(name))
            .unwrap_or_else(|e| panic!("读取 {name} 失败: {e}"));
        assert!(
            !content.contains(".innerHTML") && !content.contains(".insertAdjacentHTML"),
            "{name} 严禁使用 .innerHTML / .insertAdjacentHTML"
        );
    }
    let css = std::fs::read_to_string(ui_dir().join("assets/css/pages/session.css"))
        .expect("读取 session.css 失败");
    for rule in [
        ".sn-submenu__item[aria-disabled=\"true\"]:hover .sn-ico",
        ".sn-submenu__item[aria-disabled=\"true\"]:focus-visible .sn-menu__shortcut",
        ".sn-submenu__item[aria-disabled=\"true\"]:hover .sn-menu__chevron",
    ] {
        assert!(
            css.contains(rule),
            "session.css 缺少禁用态子元素规则: {rule}"
        );
    }
}

#[test]
fn fps_cap_and_compute_bwe_adaptive_ui_work_in_node_dom_harness() {
    let ui = ui_dir();
    let script = r#"
const assert = require("assert");
const fs = require("fs");
const path = require("path");
const vm = require("vm");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "session.html"), "utf8");
const sessionScriptPaths = [...html.matchAll(/<script\s+src="(assets\/js\/session(?:-[^"]+)?\.js)"/g)].map((m) => m[1]);
const sessionScripts = sessionScriptPaths.map((rel) => ({
  rel,
  code: fs.readFileSync(path.join(uiDir, rel), "utf8"),
}));

async function flushMicrotasks() {
  for (let i = 0; i < 10; i++) {
    await Promise.resolve();
  }
}

class MockEl {
  constructor(tag = "div") {
    this.tagName = tag.toUpperCase();
    this.attributes = {};
    this.children = [];
    this.parentNode = null;
    this.hidden = false;
    this.style = {};
    this.listeners = {};
    this.title = "";
    this._text = "";
    this._textHistory = [];
    this.classList = {
      _set: new Set(),
      add: (c) => this.classList._set.add(c),
      remove: (c) => this.classList._set.delete(c),
      toggle: (c, f) =>
        f === undefined
          ? this.classList._set.has(c)
            ? this.classList._set.delete(c)
            : this.classList._set.add(c)
          : f
            ? this.classList._set.add(c)
            : this.classList._set.delete(c),
      contains: (c) => this.classList._set.has(c),
    };
  }
  get id() { return this.attributes.id || ""; }
  set id(v) { this.attributes.id = v; }
  get className() { return Array.from(this.classList._set).join(" "); }
  set className(v) { this.classList._set = new Set(String(v).split(/\s+/).filter(Boolean)); }
  get firstChild() { return this.children[0] || null; }
  get textContent() { return this._text || this.children.map((c) => c.textContent).join(""); }
  set textContent(v) {
    this._text = String(v);
    this.children = [];
    if (this.id === "session-toast" && this._text) {
      this._textHistory.push(this._text);
    }
  }
  setAttribute(k, v) { this.attributes[k] = String(v); if (k === "class") this.className = v; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attributes, k) ? this.attributes[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attributes, k); }
  removeAttribute(k) { delete this.attributes[k]; }
  appendChild(c) { c.parentNode = this; this.children.push(c); return c; }
  removeChild(c) {
    const i = this.children.indexOf(c);
    if (i >= 0) this.children.splice(i, 1);
    c.parentNode = null;
    return c;
  }
  addEventListener(t, fn) { (this.listeners[t] ||= []).push(fn); }
  dispatchEvent(ev) {
    ev.target = ev.target || this;
    ev.preventDefault = ev.preventDefault || (() => {});
    ev.stopPropagation = ev.stopPropagation || (() => {});
    for (const fn of this.listeners[ev.type] || []) fn(ev);
  }
  contains(node) {
    let cur = node;
    while (cur) { if (cur === this) return true; cur = cur.parentNode; }
    return false;
  }
  closest() { return null; }
  getBoundingClientRect() { return { left: 0, top: 0, right: 1280, bottom: 800, width: 1280, height: 800 }; }
  get offsetWidth() { return 220; }
  get offsetHeight() { return 200; }
  querySelectorAll(sel) {
    const out = [];
    const match = (el) => {
      if (sel === '.sn-submenu__item[data-group="fps"]') return el.classList.contains("sn-submenu__item") && el.getAttribute("data-group") === "fps";
      if (sel === '.sn-submenu__item[data-group="bitrate"]') return el.classList.contains("sn-submenu__item") && el.getAttribute("data-group") === "bitrate";
      if (sel === ".sn-submenu__item[data-group]") return el.classList.contains("sn-submenu__item") && el.hasAttribute("data-group");
      if (sel === ".sn-submenu__item") return el.classList.contains("sn-submenu__item");
      if (sel === ".sn-check") return el.classList.contains("sn-check");
      if (sel === "[data-adaptive-stream-badge]") return el.hasAttribute("data-adaptive-stream-badge");
      if (/^[a-zA-Z0-9-]+$/.test(sel)) return el.tagName === sel.toUpperCase();
      return false;
    };
    const walk = (n) => { for (const c of n.children) { if (match(c)) out.push(c); walk(c); } };
    walk(this);
    return out;
  }
  querySelector(sel) { return this.querySelectorAll(sel)[0] || null; }
}

function createHarness(opts = {}) {
  const byId = new Map();
  const root = new MockEl("body");
  function reg(id, tag = "div", cls = "", attrs = {}) {
    const el = new MockEl(tag);
    if (id) { el.id = id; byId.set(id, el); }
    if (cls) el.className = cls;
    for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v);
    return el;
  }

  const winEl = reg("session-window");
  const stageEl = reg("session-stage");
  const toastEl = reg("session-toast");
  const hudEl = reg("session-hud");
  for (let i = 0; i < 8; i++) hudEl.appendChild(new MockEl("span"));
  const screenMainResList = reg("screen-main-res-list");
  const screenResList = reg("screen-res-list");
  const screenMoreEl = reg("screen-more-menu", "section", "sn-popover sn-submenu sn-submenu--res sn-submenu--nested");
  screenMoreEl.hidden = true;
  const screenMoreResList = reg("screen-more-res-list");
  screenMoreEl.appendChild(screenMoreResList);
  const qualityAdvisoryHintEl = reg("quality-advisory-hint");
  qualityAdvisoryHintEl.hidden = true;
  const screenAdvisoryHintEl = reg("screen-advisory-hint");
  screenAdvisoryHintEl.hidden = true;
  const screenResAdvisoryHintEl = reg("screen-res-advisory-hint");
  screenResAdvisoryHintEl.hidden = true;

  const qualityEl = reg("quality-menu", "section", "sn-popover sn-submenu");
  qualityEl.hidden = true;
  for (const fpsVal of ["120", "90", "60", "30"]) {
    const b = reg(null, "button", "sn-submenu__item", {
      "data-group": "fps",
      "data-value": fpsVal,
      "aria-checked": fpsVal === "60" ? "true" : "false",
    });
    const ck = reg(null, "span", "sn-check");
    ck.hidden = fpsVal !== "60";
    b.appendChild(ck);
    qualityEl.appendChild(b);
  }
  const menuFpsMore = reg("menu-fps-more", "button", "sn-submenu__item", { "aria-expanded": "false" });
  const menuFpsMoreCheck = reg("menu-fps-more-check", "span", "sn-check");
  menuFpsMoreCheck.hidden = true;
  const menuFpsMoreVal = reg("menu-fps-more-val", "span", "sn-menu__shortcut");
  menuFpsMoreVal.hidden = true;
  menuFpsMore.appendChild(menuFpsMoreCheck);
  menuFpsMore.appendChild(menuFpsMoreVal);
  qualityEl.appendChild(menuFpsMore);

  const fpsMoreEl = reg("fps-more-menu", "section", "sn-popover sn-submenu sn-submenu--nested sn-submenu--fps-more");
  fpsMoreEl.hidden = true;
  for (const fpsVal of ["380", "240", "144"]) {
    const b = reg(null, "button", "sn-submenu__item", {
      "data-group": "fps",
      "data-value": fpsVal,
      "aria-checked": "false",
    });
    const ck = reg(null, "span", "sn-check");
    ck.hidden = true;
    b.appendChild(ck);
    fpsMoreEl.appendChild(b);
  }

  [
    winEl, stageEl, toastEl, hudEl,
    screenMainResList, screenResList, screenMoreEl,
    qualityAdvisoryHintEl, screenAdvisoryHintEl, screenResAdvisoryHintEl,
    qualityEl, fpsMoreEl
  ].forEach((e) => root.appendChild(e));

  let sessionUpdateCb = null;
  const sentCommands = [];
  const savedPrefs = [];
  let commandHandler = opts.commandHandler || (() => Promise.resolve());
  let prefsPromise = opts.prefsPromise || Promise.resolve({ bitratePreset: "auto", fps: 120 });

  const sandbox = {
    window: {
      location: { search: "", hash: "" },
      addEventListener: () => {},
      getComputedStyle: () => ({ lineHeight: "20px" }),
      setTimeout: () => 1,
      clearTimeout: () => {},
      setInterval: () => 1,
      clearInterval: () => {},
      RCBridge: {
        isTauri: true,
        onSessionUpdate: (cb) => { sessionUpdateCb = cb; return Promise.resolve(); },
        sessionSnapshot: () => Promise.resolve(null),
        getAppPrefs: () => prefsPromise,
        saveStreamPrefs: (patch) => { savedPrefs.push(patch); return Promise.resolve({}); },
        sessionCommand: (cmd) => { sentCommands.push(cmd); return commandHandler(cmd); },
        stageRect: () => Promise.resolve(),
        listSessionDisplays: () => Promise.resolve(),
        sendInputEvent: () => Promise.resolve(),
      },
    },
    document: {
      readyState: "complete",
      body: root,
      title: "",
      getElementById: (id) => byId.get(id) || null,
      querySelectorAll: () => [],
      querySelector: () => null,
      createElement: (tag) => new MockEl(tag),
      createElementNS: (_ns, tag) => new MockEl(tag),
      addEventListener: () => {},
    },
    URLSearchParams,
    console,
  };
  sandbox.window.window = sandbox.window;
  const vmCtx = vm.createContext(sandbox);
  for (const s of sessionScripts) {
    vm.runInContext(s.code, vmCtx, { filename: s.rel });
  }

  function findFpsBtn(val) {
    const all = [
      ...qualityEl.querySelectorAll('.sn-submenu__item[data-group="fps"]'),
      ...fpsMoreEl.querySelectorAll('.sn-submenu__item[data-group="fps"]'),
    ];
    return all.find((el) => el.getAttribute("data-value") === String(val));
  }

  return {
    get sessionUpdateCb() { return sessionUpdateCb; },
    setCommandHandler(fn) { commandHandler = fn; },
    sentCommands,
    savedPrefs,
    toastEl,
    hudEl,
    screenMainResList,
    qualityAdvisoryHintEl,
    findFpsBtn,
  };
}

(async () => {
  const presets = [
    { width: 1512, height: 982, label: "1512 × 982 (HiDPI)", is_native: true, is_hidpi: true },
    { width: 1920, height: 1200, label: "1920 × 1200", is_native: false, is_hidpi: false },
  ];

  // === Scenario A: max_fps capping, non-standard refresh rates, HEVC advisory removal, Compute-BWE dedup, HUD FPS authority, disconnect cleanup ===
  const h = createHarness();
  await flushMicrotasks();

  // 1) max_fps=120 禁用 144/240/380，点击严格 no-op
  h.sessionUpdateCb({
    kind: "display_config",
    data: {
      width: 3024,
      height: 1964,
      display_width: 1512,
      display_height: 982,
      display_hidpi: true,
      fps: 120,
      native_width: 1512,
      native_height: 982,
      max_fps: 120,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      presets,
    },
  });
  for (const enabledVal of [120, 90, 60, 30]) {
    assert.strictEqual(h.findFpsBtn(enabledVal).getAttribute("aria-disabled"), "false");
  }
  const cmdsBefore = h.sentCommands.length;
  const prefsBefore = h.savedPrefs.length;
  for (const disabledVal of [144, 240, 380]) {
    const btn = h.findFpsBtn(disabledVal);
    assert.strictEqual(btn.getAttribute("aria-disabled"), "true");
    assert(btn.title.includes("120Hz"));
    btn.dispatchEvent({ type: "click" });
    assert.strictEqual(btn.getAttribute("aria-checked"), "false");
  }
  assert.strictEqual(h.sentCommands.length, cmdsBefore, "disabled FPS clicks must send zero IPC");
  assert.strictEqual(h.savedPrefs.length, prefsBefore, "disabled FPS clicks must save zero prefs");
  const autoBitrates = h.sentCommands.filter((c) => c.type === "set_bitrate");
  assert.strictEqual(autoBitrates[autoBitrates.length - 1].bps, 36000000);

  // 1b) 非标准刷新率 75Hz / 110Hz / 200Hz 绝不可勾选被禁用档位；同距离平局优先低帧率
  for (const [cap, expectedChecked, mustBeDisabled] of [
    [75, 60, 90],
    [110, 90, 120],
    [200, 144, 240],
  ]) {
    h.sessionUpdateCb({
      kind: "display_config",
      data: {
        width: 1920,
        height: 1200,
        fps: cap,
        native_width: 1920,
        native_height: 1200,
        max_fps: cap,
        codec: "hevc",
        supported_codecs: ["hevc", "h264"],
        client_supports_hevc: true,
        presets,
      },
    });
    assert.strictEqual(
      h.findFpsBtn(expectedChecked).getAttribute("aria-checked"),
      "true",
      `max_fps=${cap} must check enabled ${expectedChecked}fps`
    );
    assert.strictEqual(
      h.findFpsBtn(mustBeDisabled).getAttribute("aria-disabled"),
      "true",
      `max_fps=${cap} must disable ${mustBeDisabled}fps`
    );
    assert.strictEqual(
      h.findFpsBtn(mustBeDisabled).getAttribute("aria-checked"),
      "false",
      `max_fps=${cap} must NEVER check disabled ${mustBeDisabled}fps`
    );
  }
  // 等距平局：max_fps=120 且 fps=75（距 60 与 90 均为 15）优先较低档 60
  h.sessionUpdateCb({
    kind: "display_config",
    data: {
      width: 1920,
      height: 1200,
      fps: 75,
      native_width: 1920,
      native_height: 1200,
      max_fps: 120,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      presets,
    },
  });
  assert.strictEqual(h.findFpsBtn(60).getAttribute("aria-checked"), "true", "tie-break must prefer lower FPS 60");

  // 2) H.264 -> HEVC 升级提示保留；HEVC 4K120 不误报静态 750M 提示
  h.sessionUpdateCb({
    kind: "display_config",
    data: {
      width: 3840,
      height: 2160,
      display_width: 1920,
      display_height: 1080,
      display_hidpi: true,
      fps: 120,
      native_width: 1920,
      native_height: 1080,
      max_fps: 120,
      codec: "h264",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      presets,
    },
  });
  assert.strictEqual(h.qualityAdvisoryHintEl.hidden, false);
  assert(h.qualityAdvisoryHintEl.textContent.includes("HEVC"));

  h.sessionUpdateCb({
    kind: "display_config",
    data: {
      width: 3840,
      height: 2160,
      display_width: 1920,
      display_height: 1080,
      display_hidpi: true,
      fps: 120,
      native_width: 1920,
      native_height: 1080,
      max_fps: 120,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      presets,
    },
  });
  assert.strictEqual(h.qualityAdvisoryHintEl.hidden, true);

  // 3) Compute-BWE encode_overload_fps + 重复去重 + HUD 实测帧率权威不被 display_config 覆盖
  h.toastEl._textHistory.length = 0;
  const overloadFpsPayload = {
    kind: "display_config",
    data: {
      width: 3024,
      height: 1964,
      display_width: 1512,
      display_height: 982,
      display_hidpi: true,
      fps: 60,
      native_width: 1512,
      native_height: 982,
      max_fps: 120,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      adaptive_reason: "encode_overload_fps",
      requested_width: 3024,
      requested_height: 1964,
      requested_fps: 120,
      presets,
    },
  };
  h.sessionUpdateCb(overloadFpsPayload);
  assert.strictEqual(h.findFpsBtn(60).getAttribute("aria-checked"), "true");
  assert.strictEqual(h.hudEl.children[2].textContent, "60 fps", "initial pre-HUD FPS displays effective target");
  assert.strictEqual(h.toastEl._textHistory.length, 1);
  h.sessionUpdateCb(overloadFpsPayload);
  assert.strictEqual(h.toastEl._textHistory.length, 1, "duplicate overload_fps must be deduped");

  // 一旦 1Hz HUD 快照活跃（实测 42 fps），后续 display_config 绝不覆写 dom.hudRows[2]
  h.sessionUpdateCb({
    kind: "hud",
    data: { elapsed: "00:00:05", transport: "UDP LAN", fps: 42, bitrate_kbps: 5000, resolution: "3024x1964" },
  });
  assert.strictEqual(h.hudEl.children[2].textContent, "42 fps");
  h.sessionUpdateCb({
    kind: "display_config",
    data: { ...overloadFpsPayload.data, fps: 90 },
  });
  assert.strictEqual(h.hudEl.children[2].textContent, "42 fps", "live HUD FPS must remain single source of truth");

  // 4) Compute-BWE encode_overload_res + 手动切分辨率乐观清自适应状态 + 失败精确回滚 + 乱序拒绝防覆盖
  const overloadResPayload = {
    kind: "display_config",
    data: {
      width: 2560,
      height: 1664,
      display_width: 1512,
      display_height: 982,
      display_hidpi: true,
      fps: 60,
      native_width: 1512,
      native_height: 982,
      max_fps: 120,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      adaptive_reason: "encode_overload_res",
      requested_width: 3024,
      requested_height: 1964,
      requested_fps: 60,
      presets,
    },
  };
  h.sessionUpdateCb(overloadResPayload);
  assert.strictEqual(h.screenMainResList.querySelector("[data-adaptive-stream-badge]").textContent, "流 2560×1664");
  assert.strictEqual(h.hudEl.children[7].textContent, "1512×982 HiDPI (2560x1664) · HEVC");

  // 4a) 手动点击 1920x1200：立即乐观清除自适应徽标与提示；若命令直接 reject，按版本一致完整回滚恢复徽标
  let rejectResCmd = null;
  h.setCommandHandler((cmd) => {
    if (cmd.type === "set_stream_params") {
      return new Promise((_, rej) => { rejectResCmd = rej; });
    }
    return Promise.resolve();
  });
  const res1920Btn = h.screenMainResList.children.find((el) => el.getAttribute("data-res-width") === "1920");
  res1920Btn.dispatchEvent({ type: "click" });
  assert.strictEqual(h.screenMainResList.querySelectorAll("[data-adaptive-stream-badge]").length, 0, "manual res click must optimistically clear adaptive badge");
  assert.strictEqual(h.qualityAdvisoryHintEl.hidden, true, "manual res click must optimistically clear adaptive hint");
  rejectResCmd("transport busy");
  await flushMicrotasks();
  assert.strictEqual(
    h.screenMainResList.querySelector("[data-adaptive-stream-badge]").textContent,
    "流 2560×1664",
    "in-order reject must roll back snapshotted adaptive badge"
  );
  assert.strictEqual(h.qualityAdvisoryHintEl.hidden, false, "in-order reject must restore adaptive hint");

  // 4b) 乱序拒绝防护：手动切 FPS 后，先收到新权威 display_config(90fps)，迟到的旧 .catch() 绝不可回滚覆盖 90fps
  h.sessionUpdateCb(overloadFpsPayload);
  let rejectFpsCmd = null;
  h.setCommandHandler((cmd) => {
    if (cmd.type === "set_stream_params") {
      return new Promise((_, rej) => { rejectFpsCmd = rej; });
    }
    return Promise.resolve();
  });
  h.findFpsBtn(120).dispatchEvent({ type: "click" });
  assert.strictEqual(h.qualityAdvisoryHintEl.hidden, true, "manual FPS click must optimistically clear adaptive hint");
  // 新权威 display_config 先到达（90fps）
  h.sessionUpdateCb({
    kind: "display_config",
    data: {
      width: 3024,
      height: 1964,
      display_width: 1512,
      display_height: 982,
      display_hidpi: true,
      fps: 90,
      native_width: 1512,
      native_height: 982,
      max_fps: 120,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      presets,
    },
  });
  assert.strictEqual(h.findFpsBtn(90).getAttribute("aria-checked"), "true");
  // 迟到旧请求拒绝
  rejectFpsCmd("stale timeout");
  await flushMicrotasks();
  assert.strictEqual(h.findFpsBtn(90).getAttribute("aria-checked"), "true", "stale reject must NOT overwrite newer authoritative 90fps");
  assert.strictEqual(h.qualityAdvisoryHintEl.hidden, true, "stale reject must NOT resurrect old adaptive hint");
  h.setCommandHandler(() => Promise.resolve());

  // 5) max_fps 省略/为 0 时清除旧上限；disconnected / ended 彻底清空 adaptiveReason 与 maxFps
  h.sessionUpdateCb({
    kind: "display_config",
    data: {
      width: 1920,
      height: 1200,
      fps: 60,
      native_width: 1920,
      native_height: 1200,
      max_fps: 0,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      presets,
    },
  });
  assert.strictEqual(h.findFpsBtn(380).getAttribute("aria-disabled"), "false", "max_fps=0 must clear stale FPS cap");

  h.sessionUpdateCb(overloadResPayload);
  assert.strictEqual(h.findFpsBtn(380).getAttribute("aria-disabled"), "true");
  assert.strictEqual(h.screenMainResList.querySelectorAll("[data-adaptive-stream-badge]").length, 1);
  h.sessionUpdateCb({ kind: "disconnected", data: { reason: "network dropped" } });
  assert.strictEqual(h.findFpsBtn(380).getAttribute("aria-disabled"), "false", "disconnected must clear maxFps");
  assert.strictEqual(h.screenMainResList.querySelectorAll("[data-adaptive-stream-badge]").length, 0, "disconnected must clear adaptive badge");
  assert.strictEqual(h.qualityAdvisoryHintEl.hidden, true, "disconnected must clear adaptive hint");

  h.sessionUpdateCb(overloadResPayload);
  assert.strictEqual(h.findFpsBtn(240).getAttribute("aria-disabled"), "true");
  h.sessionUpdateCb({ kind: "ended", data: { reason: "peer closed" } });
  assert.strictEqual(h.findFpsBtn(240).getAttribute("aria-disabled"), "false", "ended must clear maxFps");
  assert.strictEqual(h.screenMainResList.querySelectorAll("[data-adaptive-stream-badge]").length, 0, "ended must clear adaptive badge");
  assert.strictEqual(h.qualityAdvisoryHintEl.hidden, true, "ended must clear adaptive hint");

  // === Scenario B: getAppPrefs() 在 display_config 之后才 resolve（且无 negotiated）绝不可覆盖权威 FPS ===
  let resolveLatePrefs = null;
  const latePrefsPromise = new Promise((res) => { resolveLatePrefs = res; });
  const h2 = createHarness({ prefsPromise: latePrefsPromise });
  await flushMicrotasks();

  h2.sessionUpdateCb({
    kind: "display_config",
    data: {
      width: 3024,
      height: 1964,
      display_width: 1512,
      display_height: 982,
      display_hidpi: true,
      fps: 60,
      native_width: 1512,
      native_height: 982,
      max_fps: 120,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      presets,
    },
  });
  assert.strictEqual(h2.findFpsBtn(60).getAttribute("aria-checked"), "true");
  // 迟到的旧偏好携带 fps=120，但 hasDisplayConfig=true 必须拦住，且只按 60fps 算 16M 码率而非 36M
  resolveLatePrefs({ bitratePreset: "auto", fps: 120 });
  await flushMicrotasks();
  assert.strictEqual(h2.findFpsBtn(60).getAttribute("aria-checked"), "true", "late getAppPrefs must NOT overwrite authoritative 60fps");
  assert.strictEqual(h2.findFpsBtn(120).getAttribute("aria-checked"), "false");
  const lateBitrates = h2.sentCommands.filter((c) => c.type === "set_bitrate");
  assert.strictEqual(lateBitrates.length, 1);
  assert.strictEqual(lateBitrates[0].bps, 16000000, "auto bitrate must use authoritative 60fps (16 Mbps), not stale pref 120fps (36 Mbps)");
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"#;

    let out = Command::new("node")
        .arg("-e")
        .arg(script)
        .env("RC_UI_DIR", &ui)
        .output()
        .expect("执行 node 校验脚本失败（需安装 Node.js）");
    assert!(
        out.status.success(),
        "Node T9 adaptive & FPS-cap UI 测试失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
