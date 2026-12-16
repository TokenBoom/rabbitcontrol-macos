//! 单应用窗口选择器首屏「物理屏 / 虚拟屏 2×」分段切换、策略 2 自动态提示、
//! Windows（`supports_window_virtual_display: false`）隐藏门控、以及 `windowModeOpenApp(appId, null, sid)`
//! 单一真源防竞态回归测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn picker_first_screen_display_scheme_windows_gate_and_out_of_order_clicks() {
    let ui = ui_dir();
    let script = r###"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;

class MockClassList {
  constructor() { this.set = new Set(); }
  add(...xs) { xs.forEach((x) => x && this.set.add(x)); }
  remove(...xs) { xs.forEach((x) => this.set.delete(x)); }
  toggle(x, force) {
    if (force === undefined) {
      if (this.set.has(x)) { this.set.delete(x); return false; }
      this.set.add(x); return true;
    }
    if (force) { this.set.add(x); return true; }
    this.set.delete(x); return false;
  }
  contains(x) { return this.set.has(x); }
}

class MockEl {
  constructor(tag) {
    this.tagName = String(tag || "div").toUpperCase();
    this.id = "";
    this.type = "";
    this.value = "";
    this.checked = false;
    this.disabled = false;
    this.hidden = false;
    this.title = "";
    this.attrs = {};
    this.children = [];
    this.parentNode = null;
    this.listeners = {};
    this.classList = new MockClassList();
    this._text = "";
  }
  get childElementCount() { return this.children.length; }
  get firstChild() { return this.children[0] || null; }
  get className() { return Array.from(this.classList.set).join(" "); }
  set className(v) {
    this.classList.set = new Set(String(v || "").split(/\s+/).filter(Boolean));
  }
  get textContent() {
    return this._text + this.children.map((c) => c.textContent || "").join("");
  }
  set textContent(v) {
    this._text = String(v == null ? "" : v);
    this.children = [];
  }
  setAttribute(k, v) {
    this.attrs[k] = String(v);
    if (k === "id") this.id = String(v);
    if (k === "class") this.className = String(v);
  }
  setAttributeNS(_ns, k, v) { this.setAttribute(k, v); }
  getAttribute(k) { return k in this.attrs ? this.attrs[k] : null; }
  removeAttribute(k) { delete this.attrs[k]; }
  appendChild(c) {
    if (!c) return c;
    c.parentNode = this;
    this.children.push(c);
    return c;
  }
  removeChild(c) {
    const idx = this.children.indexOf(c);
    if (idx >= 0) this.children.splice(idx, 1);
    c.parentNode = null;
    return c;
  }
  addEventListener(t, fn) { (this.listeners[t] ||= []).push(fn); }
  dispatchEvent(ev) {
    ev.target = ev.target || this;
    ev.preventDefault = ev.preventDefault || (() => {});
    ev.stopPropagation = ev.stopPropagation || (() => {});
    for (const fn of this.listeners[ev.type] || []) fn(ev);
    if (this.parentNode) this.parentNode.dispatchEvent(ev);
  }
  click() { this.dispatchEvent({ type: "click", target: this }); }
  focus() {}
  contains(node) {
    let cur = node;
    while (cur) { if (cur === this) return true; cur = cur.parentNode; }
    return false;
  }
  closest(sel) {
    let cur = this;
    while (cur) {
      if (sel.startsWith(".") && cur.classList && cur.classList.contains(sel.slice(1))) return cur;
      cur = cur.parentNode;
    }
    return null;
  }
  querySelectorAll(sel) {
    const out = [];
    const match = (el) => {
      if (!el || !el.classList) return false;
      if (sel.startsWith("#")) return el.id === sel.slice(1);
      if (sel.startsWith(".")) return el.classList.contains(sel.slice(1));
      return false;
    };
    const walk = (n) => {
      for (const c of n.children || []) {
        if (match(c)) out.push(c);
        walk(c);
      }
    };
    walk(this);
    return out;
  }
  querySelector(sel) { return this.querySelectorAll(sel)[0] || null; }
}

const rootOverlay = new MockEl("div");
rootOverlay.id = "p1AppPicker";

const doc = {
  activeElement: null,
  body: new MockEl("body"),
  createElement: (tag) => new MockEl(tag),
  createElementNS: (_ns, tag) => new MockEl(tag),
  createTextNode: (text) => {
    const n = new MockEl("#text");
    n._text = String(text || "");
    return n;
  },
  getElementById: (id) => (id === "p1AppPicker" ? rootOverlay : null),
  querySelector: () => null,
  addEventListener: () => {},
  contains: (node) => rootOverlay.contains(node),
};

const win = {
  devicePixelRatio: 2,
  requestAnimationFrame: (fn) => fn(),
  setTimeout,
  clearTimeout,
};

const sandbox = {
  console,
  window: win,
  document: doc,
  HTMLElement: MockEl,
  globalThis: null,
  setTimeout,
  clearTimeout,
};
sandbox.globalThis = sandbox;
vm.createContext(sandbox);

const toasts = [];

// 提供最小 helper，与 app.js / app-window-picker* 契约一致。
sandbox.__rcApp = {
  el(tag, cls, text) {
    const e = doc.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = String(text);
    return e;
  },
  useIcon(name) {
    const e = doc.createElement("svg");
    e.setAttribute("data-icon", name);
    return e;
  },
  toast(_ctx, msg) { toasts.push(String(msg || "")); },
  guardRemoteControlTarget() { return true; },
  findDevice(ctx, id) {
    return (ctx.state.devices || []).find((d) => d.id === id) || null;
  },
  findActiveSessionForDevice(ctx, device) {
    return (ctx.state.activeSessions || []).find((s) => s.deviceKey === device.code) || null;
  },
  findActiveSessionById(ctx, sid) {
    return (ctx.state.activeSessions || []).find((s) => s.sessionId === sid) || null;
  },
};

for (const file of [
  "assets/js/app-window-picker-multi.js",
  "assets/js/app-window-picker-render.js",
  "assets/js/app-window-picker.js",
]) {
  vm.runInContext(fs.readFileSync(path.join(uiDir, file), "utf8"), sandbox, { filename: file });
}

const ns = sandbox.__rcApp;
const openAppCalls = [];
const setSchemeCalls = [];
const pendingResolvers = [];

const ctx = {
  IS_TAURI: true,
  state: {
    route: "p1",
    deviceId: "dev-mac-mini",
    devices: [{ id: "dev-mac-mini", code: "123456789", name: "Mac mini", online: true }],
    activeSessions: [{ sessionId: 7, active: true, deviceKey: "123456789", deviceName: "Mac mini", phase: "connected", connected: true, watchOnly: false }],
  },
  Bridge: {
    windowModeSetPickerOpen: () => Promise.resolve(),
    windowModeGetState: () => Promise.resolve({
      sessionId: 7,
      deviceKey: "123456789",
      capabilitiesReceived: true,
      capabilities: {
        supports_window_mode: true,
        max_window_streams: 8,
        supports_window_virtual_display: true,
      },
      apps: [{ app_id: "com.apple.Safari", name: "Safari", is_running: true, window_count: 1 }],
      activeApps: [],
      desiredApps: [],
      topology: [],
      displayScheme: "virtual_display",
      displaySchemeAuto: true,
      hostDisplayHidpi: false,
      watchOnly: false,
    }),
    windowModeListApps: () => Promise.resolve(),
    windowModeGetAppIcons: () => Promise.resolve(),
    windowModeOpenApp: (appId, scheme, sid) => {
      openAppCalls.push({ appId, scheme, sid });
      return Promise.resolve({
        sessionId: 7,
        deviceKey: "123456789",
        activeApps: [appId],
        desiredApps: [appId],
        displayScheme: "virtual_display",
        displaySchemeAuto: true,
      });
    },
    windowModeSetDisplayScheme: (scheme, rescue, sid) => {
      setSchemeCalls.push({ scheme, rescue, sid });
      return new Promise((resolve) => {
        pendingResolvers.push(resolve);
      });
    },
  },
};

(async () => {
  // 1) 打开选择器并渲染首屏：分段切换必须在 .app-picker__controls-row 内（而非折叠面板内），且按钮文案为「音频设置」。
  ns.openAppWindowPicker(ctx, ctx.state.devices[0]);
  await new Promise((r) => setTimeout(r, 20));

  const controlsRow = rootOverlay.querySelector(".app-picker__controls-row");
  const settingsPanel = rootOverlay.querySelector("#appPickerSettingsPanel");
  const schemeGroup = controlsRow.querySelector(".app-picker__scheme-group");
  assert(schemeGroup, "物理屏/虚拟屏分段切换必须位于首屏 .app-picker__controls-row");
  assert(!settingsPanel.querySelector(".app-picker__scheme-group"), "折叠面板内不得残留重复的显示方案切换");
  assert.strictEqual(schemeGroup.hidden, false);

  const settingsToggle = controlsRow.querySelector(".app-picker__settings-toggle");
  assert.strictEqual(settingsToggle.textContent, "音频设置");

  const schemeBtns = schemeGroup.querySelectorAll(".app-picker__scheme-btn");
  assert.strictEqual(schemeBtns.length, 2);
  assert.strictEqual(schemeBtns[0].textContent, "物理屏");
  assert.strictEqual(schemeBtns[1].textContent, "虚拟屏 2×");
  assert(schemeBtns[1].classList.contains("is-active"), "策略 2 自动启用时「虚拟屏 2×」应高亮");
  assert(schemeBtns[1].title.includes("已为 1× 物理屏自动启用"), "tooltip 应标明自动启用状态");

  // 未开窗时「移回主屏」隐藏；1x 提示横幅在已切 virtual_display 时隐藏。
  const rescueBtn = controlsRow.querySelector(".app-picker__rescue-btn");
  const hidpiSlot = rootOverlay.querySelector(".app-picker__hidpi-hint");
  assert.strictEqual(rescueBtn.hidden, true, "未开任何应用窗时首屏不应展示冗余的移回主屏按钮");
  assert.strictEqual(hidpiSlot.hidden, true, "已启用虚拟屏时 1x 引导横幅应隐藏");

  // 2) 点击打开应用：windowModeOpenApp 必须传 displayScheme = null（以 Rust 后端为单一真源）。
  const safariTile = rootOverlay.querySelector(".app-picker__tile");
  assert(safariTile);
  safariTile.click();
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(openAppCalls.length, 1);
  assert.strictEqual(openAppCalls[0].appId, "com.apple.Safari");
  assert.strictEqual(openAppCalls[0].scheme, null, "前端开窗必须传 null 以避免覆盖后端策略 2 状态");

  // 首应用打开后选择器自动收起；再次打开选择器并带已开应用时，「移回主屏」显示。
  ctx.Bridge.windowModeGetState = () => Promise.resolve({
    sessionId: 7,
    deviceKey: "123456789",
    capabilitiesReceived: true,
    capabilities: {
      supports_window_mode: true,
      max_window_streams: 8,
      supports_window_virtual_display: true,
    },
    apps: [{ app_id: "com.apple.Safari", name: "Safari", is_running: true, window_count: 1 }],
    activeApps: ["com.apple.Safari"],
    desiredApps: ["com.apple.Safari"],
    topology: [],
    displayScheme: "virtual_display",
    displaySchemeAuto: true,
    hostDisplayHidpi: false,
    watchOnly: false,
  });
  ns.openAppWindowPicker(ctx, ctx.state.devices[0]);
  await new Promise((r) => setTimeout(r, 20));
  const controlsRow2 = rootOverlay.querySelector(".app-picker__controls-row");
  const schemeGroup2 = controlsRow2.querySelector(".app-picker__scheme-group");
  const schemeBtns2 = schemeGroup2.querySelectorAll(".app-picker__scheme-btn");
  const rescueBtn2 = controlsRow2.querySelector(".app-picker__rescue-btn");
  const hidpiSlot2 = rootOverlay.querySelector(".app-picker__hidpi-hint");
  assert.strictEqual(rescueBtn2.hidden, false, "存在已开虚拟屏应用时应显示移回主屏按钮");

  // 3) 连续快速点击 物理屏 -> 虚拟屏 2×：乱序返回的第一次回包绝不能覆写第二次点击状态。
  schemeBtns2[0].click(); // physical_screen (seq=1)
  schemeBtns2[1].click(); // virtual_display (seq=2)
  assert.strictEqual(setSchemeCalls.length, 2);
  assert.strictEqual(setSchemeCalls[0].scheme, "physical_screen");
  assert.strictEqual(setSchemeCalls[1].scheme, "virtual_display");
  // 先返回较新的 seq=2，再延迟返回过期的 seq=1：最终状态必须保持 virtual_display。
  pendingResolvers[1]({ sessionId: 7, displayScheme: "virtual_display", displaySchemeAuto: false });
  await new Promise((r) => setTimeout(r, 10));
  pendingResolvers[0]({ sessionId: 7, displayScheme: "physical_screen", displaySchemeAuto: false });
  await new Promise((r) => setTimeout(r, 10));
  assert.strictEqual(ns._picker.state.displayScheme, "virtual_display", "过期回包不得覆盖更新切换");

  // 4) Windows 被控端（supports_window_virtual_display === false）：隐藏首屏切换开关与 1x 横幅，
  //    显示「仅物理屏」只读提示徽标（点击展示安装/刷新引导 notice 且不重复弹 toast），且禁止切虚拟屏。
  ns._picker.state.capabilities = ns._pickerMulti.normalizeCaps({
    supports_window_mode: true,
    max_window_streams: 8,
    supports_window_virtual_display: false,
  });
  ns._picker.state.displayScheme = "physical_screen";
  ns._picker.state.displaySchemeAuto = false;
  ns._picker.state.hostDisplayHidpi = false;
  ns._pickerRender.renderPicker(ctx);
  const vdHint2 = controlsRow2.querySelector(".app-picker__vd-hint");
  assert(vdHint2, "必须存在 .app-picker__vd-hint 只读提示徽标");
  assert.strictEqual(schemeGroup2.hidden, true, "Windows(false) 必须隐藏首屏虚拟屏切换组");
  assert.strictEqual(rescueBtn2.hidden, true, "Windows(false) 必须隐藏移回主屏按钮");
  assert.strictEqual(hidpiSlot2.hidden, true, "Windows(false) 绝不显示 1x 虚拟屏引导横幅");
  assert.strictEqual(vdHint2.hidden, false, "Windows(false) 应显示仅物理屏只读提示徽标");

  const toastsBeforeHint = toasts.length;
  const errSlot2 = rootOverlay.querySelector(".app-picker__error-slot");
  assert(errSlot2, "必须存在 .app-picker__error-slot 容器");
  vdHint2.click();
  assert.strictEqual(ns._picker.state.bannerKind, "notice");
  assert.strictEqual(ns._picker.state.bannerTag, "vd_unavailable");
  assert(ns._picker.state.bannerError.includes("Parsec VDD"), "引导文案须说明 Windows 安装 Parsec VDD 与刷新列表");
  assert.strictEqual(toasts.length, toastsBeforeHint, "点击只读提示徽标应 silentToast 避免双弹窗");
  assert.strictEqual(errSlot2.hidden, false, "点击只读提示徽标后 DOM 横幅槽位必须可见");
  assert(errSlot2.childElementCount > 0, "点击只读提示徽标后 DOM 横幅槽位必须已渲染内容");

  // watchOnly 或 connecting 态必须隐藏 vdUnavailableHint。
  ns._picker.state.watchOnly = true;
  ns._pickerRender.renderPicker(ctx);
  assert.strictEqual(vdHint2.hidden, true, "watchOnly 态必须隐藏仅物理屏提示徽标");
  ns._picker.state.watchOnly = false;
  ns._picker.state.connecting = true;
  ns._pickerRender.renderPicker(ctx);
  assert.strictEqual(vdHint2.hidden, true, "connecting 态必须隐藏仅物理屏提示徽标");
  ns._picker.state.connecting = false;
  ns._pickerRender.renderPicker(ctx);
  assert.strictEqual(vdHint2.hidden, false);

  // 模拟被控端装完驱动后会话内动态推送 Capabilities(supports_window_virtual_display=true)：
  // 必须自动清除 vd_unavailable 引导横幅、隐藏 vdHint2 并立即显示 schemeGroup2。
  ns._pickerMulti.mergeSnapshotFields(ns._picker.state, {
    sessionId: 7,
    capabilitiesReceived: true,
    capabilities: {
      supports_window_mode: true,
      max_window_streams: 8,
      supports_window_virtual_display: true,
    },
  });
  ns._pickerRender.renderPicker(ctx);
  assert.strictEqual(ns._picker.state.bannerTag, "", "虚拟屏恢复就绪后必须自动清除 vd_unavailable 标记");
  assert.strictEqual(ns._picker.state.bannerError, "", "虚拟屏恢复就绪后必须自动清除引导横幅");
  assert.strictEqual(errSlot2.hidden, true, "虚拟屏恢复就绪后 DOM 横幅槽位必须重新隐藏");
  assert.strictEqual(errSlot2.childElementCount, 0, "虚拟屏恢复就绪后 DOM 横幅槽位必须清空子节点");
  assert.strictEqual(vdHint2.hidden, true, "虚拟屏就绪后必须隐藏仅物理屏只读提示徽标");
  assert.strictEqual(schemeGroup2.hidden, false, "虚拟屏就绪后必须立即展示首屏切换组");

  // 恢复 false 继续校验前端拦截。
  ns._picker.state.capabilities = ns._pickerMulti.normalizeCaps({
    supports_window_mode: true,
    max_window_streams: 8,
    supports_window_virtual_display: false,
  });
  ns._pickerRender.renderPicker(ctx);

  const prevCalls = setSchemeCalls.length;
  ns._picker.syncDisplayScheme(ctx, "virtual_display", "err:");
  assert.strictEqual(setSchemeCalls.length, prevCalls, "Windows(false) 必须前端拦截 virtual_display 切换");

  // 5) Defect 1/2/3/4 回归：
  // 5a) capabilitiesReceived=false 或 lastError 时，首屏切换与仅物理屏提示必须隐藏且禁止触发切换（杜绝闪烁与未就绪误点）。
  ns._picker.state.capabilities = ns._pickerMulti.normalizeCaps({
    supports_window_mode: true,
    max_window_streams: 8,
    supports_window_virtual_display: null,
  });
  ns._picker.state.capabilitiesReceived = false;
  ns._pickerRender.renderPicker(ctx);
  assert.strictEqual(schemeGroup2.hidden, true, "capabilitiesReceived=false 时必须隐藏首屏切换组");
  assert.strictEqual(vdHint2.hidden, true, "capabilitiesReceived=false 时必须隐藏仅物理屏提示徽标");
  const beforePreCapCalls = setSchemeCalls.length;
  ns._picker.syncDisplayScheme(ctx, "virtual_display", "err:");
  assert.strictEqual(setSchemeCalls.length, beforePreCapCalls, "capabilitiesReceived=false 时不得发切换 IPC");

  // 5b) Defect 4：策略 2 自动 virtual_display 态下切 physical_screen 遇到瞬态非 VD 错误，回滚必须保留 confirmedDisplaySchemeAuto=true。
  ns._picker.state.capabilitiesReceived = true;
  ns._picker.state.capabilities = ns._pickerMulti.normalizeCaps({
    supports_window_mode: true,
    max_window_streams: 8,
    supports_window_virtual_display: true,
  });
  ns._picker.state.displayScheme = "virtual_display";
  ns._picker.state.displaySchemeAuto = true;
  ns._picker.state.confirmedDisplayScheme = "virtual_display";
  ns._picker.state.confirmedDisplaySchemeAuto = true;
  ctx.Bridge.windowModeSetDisplayScheme = () => Promise.reject("client locked");
  ns._picker.syncDisplayScheme(ctx, "physical_screen", "err:");
  await new Promise((r) => setTimeout(r, 15));
  assert.strictEqual(ns._picker.state.displayScheme, "virtual_display");
  assert.strictEqual(ns._picker.state.displaySchemeAuto, true, "非 VD 瞬态失败回滚必须恢复 confirmedDisplaySchemeAuto");

  // 5c) Defect 3：handleRescueWindows 与 syncDisplayScheme 共享 displaySchemeSyncSeq，后发的 rescue 必须作废先发的 switch。
  let resolveOldSwitch;
  ctx.Bridge.windowModeSetDisplayScheme = () => new Promise((r) => { resolveOldSwitch = r; });
  ctx.Bridge.windowModeRescueWindows = () =>
    Promise.resolve({ sessionId: 7, displayScheme: "physical_screen", displaySchemeAuto: false });
  ns._picker.syncDisplayScheme(ctx, "virtual_display", "err:");
  ns._picker.handleRescueWindows(ctx);
  await new Promise((r) => setTimeout(r, 15));
  resolveOldSwitch({ sessionId: 7, displayScheme: "virtual_display", displaySchemeAuto: false });
  await new Promise((r) => setTimeout(r, 15));
  assert.strictEqual(ns._picker.state.displayScheme, "physical_screen", "rescue 后的过期 switch 回包不得覆盖为 virtual_display");

  // 5d) Defect 1：resetSnapshotFields 必须重置 displayScheme 与 confirmedDisplayScheme 为 physical_screen（防跨设备泄漏）。
  ns._picker.state.displayScheme = "virtual_display";
  ns._picker.state.displaySchemeAuto = true;
  ns._picker.state.displaySchemeRev = 9;
  ns._pickerMulti.resetSnapshotFields(ns._picker.state);
  assert.strictEqual(ns._picker.state.displayScheme, "physical_screen");
  assert.strictEqual(ns._picker.state.displaySchemeAuto, false);
  assert.strictEqual(ns._picker.state.displaySchemeRev, 0);
  assert.strictEqual(ns._picker.state.confirmedDisplayScheme, "physical_screen");
  assert.strictEqual(ns._picker.state.confirmedDisplaySchemeAuto, false);

  // 5e) Cross-repo Defect 2：低版本 displaySchemeRev 的迟到 window-mode://state 绝不能覆写高版本状态或 vdFallback。
  ns._pickerMulti.mergeSnapshotFields(ns._picker.state, {
    sessionId: 7,
    displayScheme: "virtual_display",
    displaySchemeAuto: false,
    displaySchemeRev: 5,
  });
  assert.strictEqual(ns._picker.state.displayScheme, "virtual_display");
  assert.strictEqual(ns._picker.state.displaySchemeRev, 5);
  // 模拟迟到的 rev=4 快照（physical_screen）到达：必须忽略。
  ns._pickerMulti.mergeSnapshotFields(ns._picker.state, {
    sessionId: 7,
    displayScheme: "physical_screen",
    displaySchemeAuto: false,
    displaySchemeRev: 4,
  });
  assert.strictEqual(ns._picker.state.displayScheme, "virtual_display", "旧 displaySchemeRev 快照不得覆写新态");
  // 模拟 VirtualDisplayError 回退携 rev=6，随后迟到的 rev=5 快照（virtual_display）到达：必须保持 physical_screen。
  ns._pickerMulti.applyDisplaySchemeFallback(ns._picker.state, { displaySchemeRev: 6 }, "7:123456789");
  assert.strictEqual(ns._picker.state.displayScheme, "physical_screen");
  assert.strictEqual(ns._picker.state.displaySchemeRev, 6);
  ns._pickerMulti.mergeSnapshotFields(ns._picker.state, {
    sessionId: 7,
    displayScheme: "virtual_display",
    displaySchemeAuto: false,
    displaySchemeRev: 5,
  });
  assert.strictEqual(ns._picker.state.displayScheme, "physical_screen", "vdFallback 后的旧 rev 状态事件不得翻回 virtual_display");

  // 6) 校验 CSS 存在 .app-picker__scheme-group[hidden] 与 .app-picker__vd-hint[hidden] { display: none; } 防 inline-flex 覆盖 hidden。
  const css = fs.readFileSync(path.join(uiDir, "assets/css/app-window-picker.css"), "utf8");
  assert(/\.app-picker__scheme-group\[hidden\]\s*\{\s*display:\s*none;\s*\}/.test(css),
    "CSS 必须显式声明 .app-picker__scheme-group[hidden] { display: none; }");
  assert(/\.app-picker__vd-hint\[hidden\]\s*\{\s*display:\s*none;\s*\}/.test(css),
    "CSS 必须显式声明 .app-picker__vd-hint[hidden] { display: none; }");

  console.log("window_picker_scheme_ui: ALL PASS");
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
"###;

    let out = Command::new("node")
        .arg("-e")
        .arg(script)
        .env("RC_UI_DIR", &ui)
        .output()
        .expect("run node regression test for window picker first-screen scheme");
    assert!(
        out.status.success(),
        "node test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
