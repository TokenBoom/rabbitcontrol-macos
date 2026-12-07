//! 多会话断开收口、侧栏/P1 僵尸态防回归、单应用窗口选择器跨设备缓存隔离与 `bridge.js` 定向监听回归测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn multi_session_disconnect_clears_primary_badge_banner_and_picker_state() {
    let ui = ui_dir();
    let script = r###"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "index.html"), "utf8");

class MockClassList {
  constructor(owner) { this.owner = owner; this.set = new Set(); }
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
    this.style = {};
    this.dataset = {};
    this.attrs = {};
    this.children = [];
    this.parentNode = null;
    this.listeners = {};
    this.classList = new MockClassList(this);
    this._text = "";
  }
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
    if (k.startsWith("data-")) {
      const camel = k.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      this.dataset[camel] = String(v);
    }
  }
  setAttributeNS(_ns, k, v) { this.setAttribute(k, v); }
  getAttribute(k) { return k in this.attrs ? this.attrs[k] : null; }
  hasAttribute(k) { return k in this.attrs; }
  removeAttribute(k) { delete this.attrs[k]; }
  appendChild(c) {
    if (!c) return c;
    if (c.isFragment) {
      for (const item of c.children) this.appendChild(item);
      c.children = [];
      return c;
    }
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
  removeEventListener(t, fn) {
    this.listeners[t] = (this.listeners[t] || []).filter((f) => f !== fn);
  }
  dispatchEvent(ev) {
    ev.target = ev.target || this;
    ev.preventDefault = ev.preventDefault || (() => {});
    let stopped = false;
    const orig = ev.stopPropagation;
    ev.stopPropagation = () => { stopped = true; if (orig) orig(); };
    for (const fn of this.listeners[ev.type] || []) fn(ev);
    if (!stopped && this.parentNode) this.parentNode.dispatchEvent(ev);
  }
  click() { this.dispatchEvent({ type: "click", target: this }); }
  focus() {}
  contains(node) {
    let cur = node;
    while (cur) { if (cur === this) return true; cur = cur.parentNode; }
    return false;
  }
  querySelectorAll(sel) {
    const out = [];
    const match = (el, s) => {
      if (!el || !el.classList) return false;
      if (s.startsWith("#")) return el.id === s.slice(1);
      if (s.startsWith(".")) {
        const m = /^\.([a-zA-Z0-9_-]+)(?:\[([^\]]+)\])?$/.exec(s);
        if (!m) return false;
        if (!el.classList.contains(m[1])) return false;
        if (m[2]) {
          const [k, rawV] = m[2].split("=");
          if (rawV !== undefined) return el.getAttribute(k) === rawV.replace(/^"|"$/g, "");
          return el.hasAttribute(k);
        }
        return true;
      }
      return el.tagName === s.toUpperCase();
    };
    const walk = (n) => {
      for (const c of n.children) {
        if (match(c, sel)) out.push(c);
        walk(c);
      }
    };
    walk(this);
    return out;
  }
  querySelector(sel) { return this.querySelectorAll(sel)[0] || null; }
}

const byId = new Map();
const body = new MockEl("body");
const docEl = new MockEl("html");
const tagRe = /<([a-zA-Z0-9-]+)([^>]*)>/g;
let m;
while ((m = tagRe.exec(html)) !== null) {
  const idM = /\bid="([^"]+)"/.exec(m[2]);
  if (idM && !byId.has(idM[1])) {
    const el = new MockEl(m[1]);
    el.id = idM[1];
    if (/\bhidden\b/.test(m[2])) el.hidden = true;
    const clsM = /\bclass="([^"]+)"/.exec(m[2]);
    if (clsM) el.className = clsM[1];
    const dataRe = /\b(data-[a-zA-Z0-9-]+)="([^"]*)"/g;
    let dm;
    while ((dm = dataRe.exec(m[2])) !== null) el.setAttribute(dm[1], dm[2]);
    byId.set(el.id, el);
    body.appendChild(el);
  }
}

const eventListeners = {};
const listenOptsByEvent = {};
const invoked = [];
let listAppsError = null;
let backendActiveSessions = [];

const devices = [
  {
    deviceId: "604928235",
    formattedId: "604 928 235",
    hostname: "yii-MacBook-Pro",
    alias: "",
    displayName: "yii's MacBook Pro",
    os: "macos",
    appVersion: "0.2.56",
    online: true,
    inSession: false,
    activeControllers: [],
    isLocal: false,
    wolCapable: false,
    allowRemoteAssist: true,
    allowRemoteControl: true,
  },
  {
    deviceId: "700000002",
    formattedId: "700 000 002",
    hostname: "DESKTOP-Q5Q8E8R",
    alias: "",
    displayName: "DESKTOP-Q5Q8E8R",
    os: "windows",
    appVersion: "0.2.56",
    online: true,
    inSession: false,
    activeControllers: [],
    isLocal: false,
    wolCapable: false,
    allowRemoteAssist: true,
    allowRemoteControl: true,
  },
];

const timers = [];
const sandbox = {
  console,
  Math,
  Date,
  Number,
  String,
  Boolean,
  Array,
  Object,
  RegExp,
  JSON,
  Promise,
  Error,
  Map,
  Set,
  URLSearchParams,
  HTMLElement: MockEl,
  setTimeout: (fn, ms) => {
    const id = timers.length + 1;
    timers.push({ id, fn, ms, cleared: false });
    return id;
  },
  clearTimeout: (id) => {
    const t = timers.find((x) => x.id === id);
    if (t) t.cleared = true;
  },
  setInterval: () => 1,
  clearInterval: () => {},
  requestAnimationFrame: (fn) => fn(),
  navigator: { clipboard: { writeText: () => Promise.resolve() } },
  location: { search: "", hash: "" },
  document: {
    readyState: "complete",
    hidden: false,
    activeElement: null,
    body,
    documentElement: docEl,
    createElement: (tag) => new MockEl(tag),
    createElementNS: (_ns, tag) => new MockEl(tag),
    createDocumentFragment: () => ({ isFragment: true, children: [], appendChild(c) { this.children.push(c); return c; } }),
    createTextNode: (t) => ({ textContent: String(t == null ? "" : t), children: [] }),
    getElementById: (id) => byId.get(id) || null,
    querySelector: (sel) => sel.startsWith("#") ? (byId.get(sel.slice(1)) || null) : body.querySelector(sel),
    querySelectorAll: (sel) => body.querySelectorAll(sel),
    contains: (n) => body.contains(n),
    addEventListener: () => {},
  },
  __TAURI__: {
    webviewWindow: {
      getCurrentWebviewWindow: () => ({ label: "main" }),
    },
    core: {
      invoke: (cmd, args) => {
        invoked.push({ cmd, args: args || {} });
        if (cmd === "get_gate_status") {
          return Promise.resolve({ gate: "authenticated", serverConfigured: true, userEmail: "a@b.c", allowRegistration: false });
        }
        if (cmd === "get_client_lock_status") return Promise.resolve({ locked: false });
        if (cmd === "get_host_status") return Promise.resolve({ running: true, password: "123", activeControllers: [] });
        if (cmd === "get_server_config") return Promise.resolve({ state: "connected", deviceId: "111222333", deviceIdFormatted: "111 222 333" });
        if (cmd === "get_device_snapshots") return Promise.resolve([]);
        if (cmd === "list_active_sessions") return Promise.resolve(backendActiveSessions.slice());
        if (cmd === "list_my_devices") return Promise.resolve(devices);
        if (cmd === "get_app_info") return Promise.resolve({ version: "0.2.57" });
        if (cmd === "check_permissions") return Promise.resolve({ platformSupported: true, allGranted: true });
        if (cmd === "get_cached_release") return Promise.resolve(null);
        if (cmd === "window_mode_set_picker_open") return Promise.resolve();
        if (cmd === "window_mode_get_security_config") return Promise.resolve({});
        if (cmd === "window_mode_get_state") {
          const sid = (args && args.sessionId) || 0;
          return Promise.resolve({
            sessionId: sid || null,
            deviceKey: sid === 1 ? "604928235" : sid === 2 ? "700000002" : null,
            capabilitiesReceived: false,
            capabilities: { supports_window_mode: false, max_window_streams: 0 },
            apps: [],
            icons: {},
            activeApps: [],
            desiredApps: [],
            topology: [],
          });
        }
        if (cmd === "window_mode_list_apps") {
          if (listAppsError) return Promise.reject(listAppsError);
          return Promise.resolve();
        }
        if (cmd === "open_session") {
          return Promise.resolve({ sessionId: 99, windowLabel: "session-99", reused: false });
        }
        if (cmd === "disconnect_session") return Promise.resolve();
        return Promise.resolve();
      },
    },
    event: {
      listen: (name, cb, opts) => {
        (eventListeners[name] ||= []).push(cb);
        (listenOptsByEvent[name] ||= []).push(opts || null);
        return Promise.resolve(() => {});
      },
    },
  },
  __TAURI_INTERNALS__: {
    metadata: { currentWebview: { label: "main" } },
  },
  RCOverlay: {
    init() {},
    applyClientLockStatus() {},
    closeAll() {},
    syncAccount() {},
  },
  RCLocalControlled: {
    init() {},
    refresh() {},
    clear() {},
  },
};
sandbox.window = sandbox;
sandbox.globalThis = sandbox;
sandbox.addEventListener = () => {};

const scriptOrder = [
  "assets/js/mock.js",
  "assets/js/bridge.js",
  "assets/js/error-display.js",
  "assets/js/app-state.js",
  "assets/js/app-multi-session.js",
  "assets/js/app-nav.js",
  "assets/js/app-p1.js",
  "assets/js/app-session-launch.js",
  "assets/js/app-p2-host.js",
  "assets/js/app-p3-devices.js",
  "assets/js/app-remote-update.js",
  "assets/js/app-permissions.js",
  "assets/js/app-gate.js",
  "assets/js/app-window-picker-multi.js",
  "assets/js/app-window-picker.js",
  "assets/js/app-window-picker-security.js",
  "assets/js/app-window-picker-render.js",
  "assets/js/app.js",
];

const ctxVm = vm.createContext(sandbox);
for (const rel of scriptOrder) {
  vm.runInContext(fs.readFileSync(path.join(uiDir, rel), "utf8"), ctxVm, { filename: rel });
}

async function flush() {
  for (let i = 0; i < 12; i += 1) await Promise.resolve();
}

(async () => {
  await flush();

  const ns = sandbox.__rcApp;
  // 1) Bug B3: bridge.js listenScoped 在 Tauri 真运行时必须绑定当前窗口 target: "main"
  assert.strictEqual(
    listenOptsByEvent["session://active-state"][0] && listenOptsByEvent["session://active-state"][0].target,
    "main",
    "main 窗口的 session://active-state 监听必须绑定 target: main，防止子窗 emit_to 穿透"
  );
  assert.strictEqual(
    listenOptsByEvent["session://update"][0] && listenOptsByEvent["session://update"][0].target,
    "main",
    "main 窗口的 session://update 监听必须绑定 target: main"
  );

  const activeListHandler = eventListeners["session://active-list"][0];
  assert(typeof activeListHandler === "function", "必须注册 session://active-list 监听");

  const sidebarDevices = byId.get("sidebarDevices");
  const findRow = (did) =>
    sidebarDevices.querySelectorAll(".sidebar__row").find((r) => r.dataset.key === "device:" + did);

  // 选中设备 A 进入 P1 页面
  findRow("604928235").click();
  await flush();

  // 2) 主根因回归：连上当前选中的设备 A (604928235) → 侧栏徽标 1 & P1 横幅可见
  const sessA = {
    sessionId: 1,
    active: true,
    connected: true,
    mediaActive: false,
    target: "604928235",
    deviceKey: "604928235",
    deviceName: "yii's MacBook Pro",
    phase: "connected",
  };
  backendActiveSessions = [sessA];
  activeListHandler({ payload: [sessA] });
  await flush();

  assert(findRow("604928235").querySelector(".sidebar__ctrl-badge"), "连上后侧栏应显示控制徽标");
  assert.strictEqual(byId.get("p1SessionBanner").hidden, false, "连上后 P1 被控横幅应可见");
  assert.strictEqual(byId.get("p2SessionBar").hidden, false, "连上后 P2 会话条应可见");

  // 被控机或主控端断开：后端推送 session://active-list = []
  backendActiveSessions = [];
  activeListHandler({ payload: [] });
  await flush();

  assert(!findRow("604928235").querySelector(".sidebar__ctrl-badge"), "断开后侧栏控制徽标必须彻底消失");
  assert.strictEqual(byId.get("p1SessionBanner").hidden, true, "断开后 P1 被控横幅必须隐藏");
  assert.strictEqual(byId.get("p2SessionBar").hidden, true, "断开后 P2 会话条必须隐藏");

  // 断开后在主控端打开「应用窗口」：必须发起 open_session({ headless: true, forWindowPicker: true })，不能复用失效旧 sid=1
  const invokedBeforeOpen = invoked.length;
  byId.get("btnP1AppWindows") && byId.get("btnP1AppWindows").click();
  await flush();
  const openCalls = invoked.slice(invokedBeforeOpen).filter((x) => x.cmd === "open_session");
  const staleListCalls = invoked
    .slice(invokedBeforeOpen)
    .filter((x) => x.cmd === "window_mode_list_apps" && x.args.sessionId === 1);
  assert.strictEqual(staleListCalls.length, 0, "断开后打开应用窗口绝不能拿着已销毁旧 sid=1 调 window_mode_list_apps");
  assert(
    openCalls.length >= 1 && openCalls[0].args.cfg && openCalls[0].args.cfg.headless === true && openCalls[0].args.cfg.forWindowPicker === true,
    "断开后打开应用窗口必须重新发起无头建连 open_session"
  );

  // 关闭选择器复位（走真实事件路径）
  if (eventListeners["window-mode://picker-force-close"] && eventListeners["window-mode://picker-force-close"][0]) {
    eventListeners["window-mode://picker-force-close"][0]({ payload: {} });
  }
  await flush();

  // 3) 1-to-N 并发回归：A、B 同时在线，选中 A 时仅断开 A → A 清零、B 保持活跃；关闭态选择器旧 boundSid 快照被清
  const sessB = {
    sessionId: 2,
    active: true,
    connected: true,
    mediaActive: true,
    target: "700000002",
    deviceKey: "700000002",
    deviceName: "DESKTOP-Q5Q8E8R",
    phase: "connected",
  };
  backendActiveSessions = [sessA, sessB];
  activeListHandler({ payload: [sessA, sessB] });
  await flush();

  // 打开 A 的选择器并写入不支持态，随后关闭（不切设备），再断开 A
  ns._picker.state.open = false;
  ns._picker.state.sessionId = 1;
  ns._picker.state.capabilitiesReceived = true;
  ns._picker.state.capabilities = { supports_window_mode: false, max_window_streams: 0 };
  ns._pickerMulti.setActiveAppsForSid(2, ["com.microsoft.VSCode"], "700000002");

  backendActiveSessions = [sessB];
  activeListHandler({ payload: [sessB] });
  await flush();

  assert(!findRow("604928235").querySelector(".sidebar__ctrl-badge"), "1-to-N 断开 A 后 A 徽标必须消失");
  assert(findRow("700000002").querySelector(".sidebar__ctrl-badge"), "1-to-N 断开 A 后 B 徽标必须保留");
  assert.strictEqual(byId.get("p1SessionBanner").hidden, true, "停留在已断开的 A 页面时 P1 横幅必须隐藏");
  assert.strictEqual(ns._picker.state.sessionId, null, "1-to-N 中 A 断开后关闭态选择器的 A 快照必须清空");
  assert.strictEqual(ns._picker.state.capabilitiesReceived, false, "1-to-N 中 A 断开后不得残留 capabilitiesReceived");

  // 4) Bug B1 回归：A 显示不支持后切到 B 打开应用窗口，B 不得继承 A 的不支持态且必须调用 window_mode_list_apps(2)
  ns._picker.state.capabilitiesReceived = true;
  ns._picker.state.capabilities = { supports_window_mode: false, max_window_streams: 0 };
  ns._picker.state.activeDeviceKey = "604928235";
  findRow("700000002").click();
  await flush();

  const beforeBOpen = invoked.length;
  byId.get("btnP1AppWindows").click();
  await flush();
  const listCallsForB = invoked
    .slice(beforeBOpen)
    .filter((x) => x.cmd === "window_mode_list_apps" && x.args.sessionId === 2);
  assert(listCallsForB.length >= 1, "切到设备 B 打开应用窗口后必须调用 window_mode_list_apps(2)，不能继承 A 的不支持态");

  // 5) Bug B2 回归：windowModeListApps 返回「当前无活动远控会话」时不得误报「对端暂不支持单应用模式」
  ns._picker.state.open = false;
  ns._picker.state.sessionId = null;
  listAppsError = "当前无活动远控会话";
  backendActiveSessions = [];
  const beforeNoSess = invoked.length;
  byId.get("btnP1AppWindows").click();
  await flush();
  const listActiveCalls = invoked.slice(beforeNoSess).filter((x) => x.cmd === "list_active_sessions");
  assert(listActiveCalls.length >= 1, "window_mode_list_apps 报无会话时必须拉取 list_active_sessions 纠偏");
  assert.strictEqual(ns._picker.state.capabilitiesTimedOut, false, "无会话报错不得触发 capabilitiesTimedOut 误报不支持");

  console.log("MULTI_SESSION_DISCONNECT_UI_OK");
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
        .expect("执行 multi_session_disconnect_ui node harness");
    assert!(
        out.status.success(),
        "multi_session_disconnect_ui 失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("MULTI_SESSION_DISCONNECT_UI_OK"),
        "缺少成功标记: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}
