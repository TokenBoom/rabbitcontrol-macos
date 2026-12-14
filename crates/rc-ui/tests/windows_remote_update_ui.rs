//! Windows 远程更新主窗 + 会话窗跨平台缓存隔离、菜单放开与重连窗口回归测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn windows_remote_update_isolation_and_entries_pass_in_node_harness() {
    let ui = ui_dir();
    let script = r########"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;

function makeEl(tag) {
  return {
    tagName: String(tag || "div").toUpperCase(),
    nodeType: 1,
    className: "",
    textContent: "",
    title: "",
    hidden: false,
    disabled: false,
    type: "",
    tabIndex: 0,
    style: {},
    attrs: {},
    children: [],
    parentNode: null,
    listeners: {},
    classList: {
      _s: new Set(),
      add(...c) { c.forEach((x) => x && this._s.add(x)); },
      remove(...c) { c.forEach((x) => x && this._s.delete(x)); },
      toggle(c, f) { const on = f === undefined ? !this._s.has(c) : Boolean(f); if (on) this._s.add(c); else this._s.delete(c); return on; },
      contains(c) { return this._s.has(c); },
    },
    setAttribute(k, v) { this.attrs[k] = String(v); },
    setAttributeNS(_ns, k, v) { this.attrs[k] = String(v); },
    getAttribute(k) { return this.attrs[k] || null; },
    appendChild(c) {
      if (!c) return c;
      if (c.nodeType === 11) {
        (c.children || []).forEach((x) => this.appendChild(x));
        return c;
      }
      c.parentNode = this;
      this.children.push(c);
      return c;
    },
    removeChild(c) {
      this.children = this.children.filter((x) => x !== c);
      if (c) c.parentNode = null;
      return c;
    },
    contains(n) {
      let cur = n;
      while (cur) { if (cur === this) return true; cur = cur.parentNode; }
      return false;
    },
    addEventListener(ev, fn) { (this.listeners[ev] = this.listeners[ev] || []).push(fn); },
    dispatchEvent(ev) {
      const e = Object.assign({ preventDefault() {}, stopPropagation() {} }, ev);
      (this.listeners[e.type] || []).forEach((fn) => fn(e));
    },
    click() { this.dispatchEvent({ type: "click" }); },
    querySelectorAll(sel) {
      const cls = sel.startsWith(".") ? sel.slice(1) : null;
      const out = [];
      const walk = (n) => {
        if (!n || n.nodeType !== 1) return;
        if (cls && String(n.className || "").split(/\s+/).includes(cls)) out.push(n);
        (n.children || []).forEach(walk);
      };
      this.children.forEach(walk);
      return out;
    },
    querySelector(sel) { return this.querySelectorAll(sel)[0] || null; },
  };
}

function semverCmp(a, b) {
  const pa = String(a || "").replace(/^v/i, "").split(".").map((x) => parseInt(x, 10) || 0);
  const pb = String(b || "").replace(/^v/i, "").split(".").map((x) => parseInt(x, 10) || 0);
  for (let i = 0; i < 3; i++) {
    if ((pa[i] || 0) !== (pb[i] || 0)) return (pa[i] || 0) - (pb[i] || 0);
  }
  return 0;
}

(async () => {
  // ── Part 1: 主窗跨平台缓存隔离 + Windows 右键菜单 + 标题栏版本 ──
  const body = makeEl("body");
  const titlebarContext = makeEl("div");
  const btnLocalAppUpdate = makeEl("button");
  btnLocalAppUpdate.hidden = true;
  const invoked = [];

  const mainSandbox = {
    console,
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    URLSearchParams,
    document: {
      body,
      documentElement: { clientWidth: 1200, clientHeight: 800 },
      createElement: (t) => makeEl(t),
      createElementNS: (_ns, t) => makeEl(t),
      createDocumentFragment: () => ({ nodeType: 11, children: [], appendChild(c) { this.children.push(c); return c; } }),
      createTextNode: (t) => ({ nodeType: 3, textContent: String(t) }),
      getElementById: (id) => (id === "btnLocalAppUpdate" ? btnLocalAppUpdate : null),
      querySelector: () => null,
      addEventListener() {},
    },
    __TAURI__: {
      core: {
        invoke(cmd, args) {
          invoked.push({ cmd, args: args || {} });
          if (cmd === "check_for_updates") {
            if (args && args.targetOs === "windows") {
              return Promise.resolve({
                currentVersion: "",
                latestVersion: "0.2.20",
                hasUpdate: false,
                release: { version: "0.2.20", notes: "Win 远程更新" },
              });
            }
            return Promise.resolve({
              currentVersion: "0.2.68",
              latestVersion: "0.2.69",
              hasUpdate: true,
              release: { version: "0.2.69", notes: "Mac 更新" },
            });
          }
          if (cmd === "list_my_devices") return Promise.resolve([]);
          return Promise.resolve(null);
        },
      },
      event: { listen: () => Promise.resolve(() => {}) },
    },
  };
  mainSandbox.window = mainSandbox;
  mainSandbox.globalThis = mainSandbox;
  vm.createContext(mainSandbox);

  for (const rel of [
    "assets/js/bridge.js",
    "assets/js/app-state.js",
    "assets/js/app-remote-update.js",
    "assets/js/app-nav.js",
    "assets/js/app-p3-devices.js",
  ]) {
    vm.runInContext(fs.readFileSync(path.join(uiDir, rel), "utf8"), mainSandbox, { filename: rel });
  }

  const ns = mainSandbox.__rcApp;
  const winDevice = {
    id: "dev-win",
    deviceId: "dev-win",
    name: "WIN-OFFICE",
    os: "windows",
    appVersion: "0.2.19",
    online: true,
    isMine: true,
    isLocal: false,
    allowRemoteControl: true,
  };
  const androidDevice = {
    id: "dev-and",
    deviceId: "dev-and",
    name: "ANDROID-PHONE",
    os: "android",
    appVersion: "0.2.1",
    online: true,
    isMine: true,
    isLocal: false,
    allowRemoteControl: true,
  };

  let lastModal = null;
  const ctx = {
    IS_TAURI: true,
    Bridge: mainSandbox.RCBridge,
    Overlay: {
      isNewerVersion: (c, cur) => semverCmp(c, cur) > 0,
      formatUpdateBytes: (b) => `${b} B`,
    },
    dom: { titlebarContext },
    state: { route: "p1", deviceId: "dev-win", myDevices: [winDevice, androidDevice] },
    runtime: {
      latestRelease: { version: "0.2.69", notes: "mac" },
      latestReleasesByOs: { macos: { version: "0.2.69", notes: "mac" } },
      localAppVersion: "0.2.68",
      activeCtxMenu: null,
      activeMainRemoteUpdate: null,
      silentUpdateStateByOs: {},
    },
  };
  ns.findDevice = () => winDevice;
  ns.findMyDeviceById = (_c, id) => (id === "dev-win" ? winDevice : null);
  ns.showModal = (_c, opts) => { lastModal = opts; };
  ns.closeModal = () => {};
  ns.toast = () => {};
  ns.renderP1 = () => {};
  ns.renderP3 = () => {};

  // 仅有 macOS 缓存 0.2.69 时，Windows 0.2.19 绝不能误判有更新！
  assert.strictEqual(ns.hasDeviceUpdate(ctx, winDevice), false, "macOS 缓存绝不能污染 Windows 版本对比");
  assert.strictEqual(ns.hasDeviceUpdate(ctx, androidDevice), false, "Android 绝不显示更新");

  // 静默检查 Windows 后，隔离写入 latestReleasesByOs.windows 且不污染 macOS latestRelease
  ns.runSilentUpdateCheckForOs(ctx, "windows", true);
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(ctx.runtime.latestRelease.version, "0.2.69", "Windows 检查不得覆盖 macOS latestRelease");
  assert.strictEqual(ctx.runtime.latestReleasesByOs.windows.version, "0.2.20");
  assert.strictEqual(ns.hasDeviceUpdate(ctx, winDevice), true, "Windows 0.2.19 对比 0.2.20 应可升级");

  // 标题栏按钮必须展示 Windows 目标版本 v0.2.20 而非 macOS v0.2.69
  ns.renderTitlebar(ctx);
  const titleUpdBtn = titlebarContext.querySelector(".titlebar__update-btn");
  assert(titleUpdBtn, "Windows P1 标题栏应显示可升级按钮");
  assert.strictEqual(titleUpdBtn.textContent, "可升级至 v0.2.20");

  // 右键菜单：Windows 显示「检查并更新此设备」，Android 不显示
  ns.openDeviceContextMenu(ctx, 10, 10, winDevice);
  const winMenu = ctx.runtime.activeCtxMenu.querySelectorAll(".rc-ctx-menu__item").map((x) => x.textContent);
  assert(winMenu.includes("检查并更新此设备"), "Windows 右键菜单必须包含检查并更新此设备");
  ns.openDeviceContextMenu(ctx, 10, 10, androidDevice);
  const andMenu = ctx.runtime.activeCtxMenu.querySelectorAll(".rc-ctx-menu__item").map((x) => x.textContent);
  assert(!andMenu.includes("检查并更新此设备"), "Android 右键菜单不得包含检查并更新此设备");

  // ── Part 2: 会话窗 Windows 隔离 + 重连超时窗口验证 ──
  function runSessionCase(hostVer, winLatestVer) {
    const byId = {};
    for (const id of [
      "btn-remote-update",
      "btn-menu-remote-update",
      "menu-remote-update-sep",
      "menu-remote-update-label",
      "remote-update-modal-backdrop",
      "remote-update-ver-pill",
      "remote-update-arch",
      "remote-update-desc",
      "remote-update-notes",
      "remote-update-progress",
      "remote-update-bar-fill",
      "remote-update-stage",
      "remote-update-bytes",
      "remote-update-error",
      "btn-remote-update-confirm",
      "btn-remote-update-cancel",
      "btn-remote-update-close",
    ]) {
      const el = makeEl("div");
      el.hidden = true;
      byId[id] = el;
    }
    const calls = [];
    const sessSandbox = {
      console,
      setTimeout,
      clearTimeout,
      URLSearchParams,
      document: {
        getElementById: (id) => byId[id] || null,
        createElement: (t) => makeEl(t),
        createElementNS: (_ns, t) => makeEl(t),
        createTextNode: (t) => ({ nodeType: 3, textContent: String(t) }),
        addEventListener() {},
      },
      __TAURI__: {
        core: {
          invoke(cmd, args) {
            calls.push({ cmd, args: args || {} });
            if (cmd === "get_cached_release") {
              if (args && args.targetOs === "windows") {
                return Promise.resolve({ version: winLatestVer, notes: "win notes" });
              }
              return Promise.resolve({ version: "0.2.69", notes: "mac notes" });
            }
            if (cmd === "trigger_remote_update") return Promise.resolve(hostVer);
            return Promise.resolve(null);
          },
        },
        event: { listen: () => Promise.resolve(() => {}) },
      },
    };
    sessSandbox.window = sessSandbox;
    sessSandbox.globalThis = sessSandbox;
    vm.createContext(sessSandbox);
    for (const rel of [
      "assets/js/bridge.js",
      "assets/js/session-state.js",
      "assets/js/session-remote-update.js",
    ]) {
      vm.runInContext(fs.readFileSync(path.join(uiDir, rel), "utf8"), sessSandbox, { filename: rel });
    }
    const sns = sessSandbox.__rcSession;
    sns.toast = () => {};
    sns.isNewerSemver = (c, cur) => semverCmp(c, cur) > 0;
    sns.formatUpdateBytes = (b) => `${b} B`;

    const state = {
      remoteUpdateState: {
        hostVersion: null,
        latestRelease: { version: "0.2.69", notes: "stale mac" },
        releaseOs: "macos",
        inProgress: false,
        stage: "idle",
        targetVersion: "",
        lastError: "",
      },
    };
    const sctx = {
      IS_TAURI: true,
      Bridge: sessSandbox.RCBridge,
      state,
      dom: {
        btnRemoteUpdate: byId["btn-remote-update"],
        btnMenuRemoteUpdate: byId["btn-menu-remote-update"],
        menuRemoteUpdateSep: byId["menu-remote-update-sep"],
        menuRemoteUpdateLabel: byId["menu-remote-update-label"],
        remoteUpdateModalBackdrop: byId["remote-update-modal-backdrop"],
        remoteUpdateVerPill: byId["remote-update-ver-pill"],
        remoteUpdateArch: byId["remote-update-arch"],
        remoteUpdateDesc: byId["remote-update-desc"],
        remoteUpdateNotes: byId["remote-update-notes"],
        remoteUpdateProgress: byId["remote-update-progress"],
        remoteUpdateBarFill: byId["remote-update-bar-fill"],
        remoteUpdateStage: byId["remote-update-stage"],
        remoteUpdateBytes: byId["remote-update-bytes"],
        remoteUpdateError: byId["remote-update-error"],
        remoteUpdateConfirmBtn: byId["btn-remote-update-confirm"],
        remoteUpdateCancelBtn: byId["btn-remote-update-cancel"],
        remoteUpdateCloseBtn: byId["btn-remote-update-close"],
      },
      fn: { closePopover() {}, releaseActiveInputs() {} },
    };
    sns.initRemoteUpdate(sctx);
    sctx.fn.handleHostVersionUpdate(hostVer);
    return { byId, calls, sns, state };
  }

  // Case A: Windows 已是最新 0.2.20，macOS 是 0.2.69 -> 按钮必须保持隐藏！
  const cA = runSessionCase(
    { os: "windows", arch: "x86_64", version: "0.2.20", isOwnerSession: true, updateCapable: true, serviceInstalled: true },
    "0.2.20"
  );
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(cA.byId["btn-remote-update"].hidden, true, "Windows 已是最新时绝不能因 macOS 0.2.69 误显示升级按钮");
  assert(
    cA.calls.some((x) => x.cmd === "get_cached_release" && x.args.targetOs === "windows"),
    "Windows 会话必须按 targetOs=windows 查询缓存"
  );

  // Case B: Windows 0.2.19 < 0.2.20 -> 显示升级至 v0.2.20 并正确触发
  const cB = runSessionCase(
    { os: "windows", arch: "x86_64", version: "0.2.19", isOwnerSession: true, updateCapable: true, serviceInstalled: true },
    "0.2.20"
  );
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(cB.byId["btn-remote-update"].hidden, false);
  assert.strictEqual(cB.byId["menu-remote-update-label"].textContent, "升级被控端至 v0.2.20");
  cB.byId["btn-remote-update"].click();
  cB.byId["btn-remote-update-confirm"].click();
  await new Promise((r) => setTimeout(r, 10));
  const trig = cB.calls.filter((x) => x.cmd === "trigger_remote_update");
  assert.strictEqual(trig.length, 1);
  assert.strictEqual(trig[0].args.targetVersion, "0.2.20");

  // 确认扩展重连预算覆盖 Windows 安装耗时（> 60s）且常规桌面切换仍为 15s
  const normalTotal = cB.sns.SESSION_SWITCH_DELAYS.reduce((a, b) => a + b, 0);
  const updateTotal = cB.sns.REMOTE_UPDATE_SWITCH_DELAYS.reduce((a, b) => a + b, 0);
  assert.strictEqual(normalTotal, 15000);
  assert(updateTotal >= 90000, `远程更新重连窗口应 >= 90s，实际 ${updateTotal}ms`);

  console.log("windows_remote_update_ui_ok");
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"########;

    let out = Command::new("node")
        .arg("-e")
        .arg(script)
        .env("RC_UI_DIR", &ui)
        .output()
        .expect("执行 node 校验脚本失败（需安装 Node.js）");
    assert!(
        out.status.success(),
        "windows_remote_update_ui Node DOM 测试失败:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
