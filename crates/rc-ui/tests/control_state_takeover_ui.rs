//! `#8 多控制端「被控中」全端同步、远程断开与弹窗接管` 静态契约与 Node DOM 行为回归测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

fn read_session_scripts_in_html_order(ui: &std::path::Path) -> Vec<(String, String)> {
    let html = std::fs::read_to_string(ui.join("session.html")).expect("读取 session.html");
    let mut scripts = Vec::new();
    let needle = "src=\"assets/js/session";
    let mut rest = html.as_str();
    while let Some(pos) = rest.find(needle) {
        let after_quote = &rest[pos + 5..];
        let end = after_quote.find('"').expect("未闭合的 <script src>");
        let rel = &after_quote[..end];
        if rel.ends_with(".js") {
            let content = std::fs::read_to_string(ui.join(rel))
                .unwrap_or_else(|e| panic!("读取 {rel} 失败: {e}"));
            scripts.push((rel.to_string(), content));
        }
        rest = &after_quote[end + 1..];
    }
    assert!(
        !scripts.is_empty(),
        "session.html 必须至少加载一个 assets/js/session*.js 脚本"
    );
    assert_eq!(
        scripts.last().map(|(p, _)| p.as_str()),
        Some("assets/js/session.js"),
        "session.html 中 assets/js/session.js 必须作为最后一个会话脚本加载"
    );
    scripts
}

fn read_app_scripts_in_html_order(ui: &std::path::Path, html: &str) -> Vec<(String, String)> {
    let mut scripts = Vec::new();
    let needle = "src=\"assets/js/app";
    let mut rest = html;
    while let Some(pos) = rest.find(needle) {
        let after_quote = &rest[pos + 5..];
        let end = after_quote.find('"').expect("未闭合的 <script src>");
        let rel = &after_quote[..end];
        if rel == "assets/js/app.js" || (rel.starts_with("assets/js/app-") && rel.ends_with(".js"))
        {
            let content = std::fs::read_to_string(ui.join(rel))
                .unwrap_or_else(|e| panic!("读取 {rel} 失败: {e}"));
            scripts.push((rel.to_string(), content));
        }
        rest = &after_quote[end + 1..];
    }
    assert!(
        !scripts.is_empty(),
        "index.html 必须至少加载一个 assets/js/app*.js 脚本"
    );
    assert_eq!(
        scripts.last().map(|(p, _)| p.as_str()),
        Some("assets/js/app.js"),
        "index.html 中 assets/js/app.js 必须作为最后一个主窗口脚本加载"
    );
    scripts
}

#[test]
fn control_state_and_takeover_html_css_js_contracts_hold() {
    let ui = ui_dir();
    let html = std::fs::read_to_string(ui.join("index.html")).expect("读取 index.html");
    let main_css =
        std::fs::read_to_string(ui.join("assets/css/pages/main.css")).expect("读取 main.css");
    let tokens_css =
        std::fs::read_to_string(ui.join("assets/css/tokens.css")).expect("读取 tokens.css");
    let bridge_js =
        std::fs::read_to_string(ui.join("assets/js/bridge.js")).expect("读取 bridge.js");
    let app_scripts = read_app_scripts_in_html_order(&ui, &html);
    let app_js = app_scripts
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let session_scripts = read_session_scripts_in_html_order(&ui);
    let session_js = session_scripts
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    for id in [
        "id=\"i-monitor\"",
        "id=\"i-exclamation\"",
        "id=\"p1BannerWrap\"",
        "id=\"p1SessionBanner\"",
        "id=\"p1BannerTag\"",
        "id=\"p1BannerText\"",
        "id=\"p1BannerDisconnect\"",
        "id=\"p1BannerExpand\"",
        "id=\"p1ControllersPanel\"",
    ] {
        assert!(html.contains(id), "index.html 缺少 {id}");
    }

    for token in [
        "--ctrl-pill-bg",
        "--ctrl-pill-border",
        "--p1-ctrl-banner-bg",
        "--takeover-icon-bg",
    ] {
        assert!(tokens_css.contains(token), "tokens.css 缺少 {token}");
    }

    for sel in [
        ".sidebar__ctrl-badge",
        ".p1__banner-wrap",
        ".p1__controllers-panel",
        ".p1__ctrl-item",
        ".rc-modal--takeover",
        ".rc-takeover-modal__icon",
    ] {
        assert!(main_css.contains(sel), "main.css 缺少 {sel}");
    }

    for js in [&bridge_js, &app_js, &session_js] {
        assert!(
            !js.contains(".innerHTML") && !js.contains(".insertAdjacentHTML"),
            "前端脚本严禁使用 .innerHTML / .insertAdjacentHTML"
        );
    }

    assert!(
        bridge_js.contains("forceDisconnectRemoteDevice")
            && bridge_js.contains("onDeviceControlState")
            && bridge_js.contains("signal://device-control-state"),
        "bridge.js 缺少 #8 IPC/事件封装"
    );
    assert!(
        app_js.contains("openTakeoverConfirmModal")
            && app_js.contains("applyDeviceControlStateChanged")
            && app_js.contains("forceDisconnectRemoteController"),
        "app.js 缺少 #8 弹窗与状态同步逻辑"
    );
    assert!(
        session_js.contains("当前远控连接已被其他设备接管")
            && session_js.contains("重新接管")
            && session_js.contains("返回主页"),
        "session.js 缺少 #8 preempted 提示与操作按钮"
    );
}

#[test]
fn app_control_state_sync_remote_disconnect_and_takeover_modal_work_in_dom_harness() {
    let ui = ui_dir();
    let script = r###"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "index.html"), "utf8");
const mockCode = fs.readFileSync(path.join(uiDir, "assets/js/mock.js"), "utf8");
const bridgeCode = fs.readFileSync(path.join(uiDir, "assets/js/bridge.js"), "utf8");
const errorDisplayCode = fs.readFileSync(path.join(uiDir, "assets/js/error-display.js"), "utf8");
const appScriptPaths = [...html.matchAll(/<script\s+src="(assets\/js\/app(?:-[^"]+)?\.js)"/g)].map((m) => m[1]);
assert(
  appScriptPaths.length > 0 && appScriptPaths[appScriptPaths.length - 1] === "assets/js/app.js",
  "index.html 必须按序加载 app*.js 且以 assets/js/app.js 结尾"
);
const appScripts = appScriptPaths.map((rel) => ({
  rel,
  code: fs.readFileSync(path.join(uiDir, rel), "utf8"),
}));

class MockEl {
  constructor(tag = "div") {
    this.tagName = tag.toUpperCase();
    this.attributes = {};
    this.children = [];
    this.parentNode = null;
    this.hidden = false;
    this.disabled = false;
    this.checked = false;
    this.value = "";
    this.type = "";
    this.tabIndex = -1;
    this.title = "";
    this.style = {};
    this.dataset = {};
    this.listeners = {};
    this._text = "";
    this.classList = {
      _set: new Set(),
      add: (...cs) => cs.forEach((c) => this.classList._set.add(c)),
      remove: (...cs) => cs.forEach((c) => this.classList._set.delete(c)),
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
  set id(v) { this.attributes.id = String(v); }
  get className() { return Array.from(this.classList._set).join(" "); }
  set className(v) { this.classList._set = new Set(String(v).split(/\s+/).filter(Boolean)); }
  get firstChild() { return this.children[0] || null; }
  get textContent() {
    if (this.children.length > 0) {
      return this.children.map((c) => c.textContent).join("");
    }
    return this._text;
  }
  set textContent(v) { this._text = v == null ? "" : String(v); this.children = []; }
  setAttribute(k, v) {
    this.attributes[k] = String(v);
    if (k === "class") this.className = v;
    if (k === "id") this.attributes.id = String(v);
  }
  setAttributeNS(_ns, k, v) { this.setAttribute(k, v); }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attributes, k) ? this.attributes[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attributes, k); }
  removeAttribute(k) { delete this.attributes[k]; }
  appendChild(c) {
    if (c && c.nodeType === 11) {
      for (const ch of [...c.children]) this.appendChild(ch);
      return c;
    }
    c.parentNode = this;
    this.children.push(c);
    return c;
  }
  removeChild(c) {
    const i = this.children.indexOf(c);
    if (i >= 0) this.children.splice(i, 1);
    c.parentNode = null;
    return c;
  }
  addEventListener(t, fn) { (this.listeners[t] ||= []).push(fn); }
  removeEventListener(t, fn) {
    this.listeners[t] = (this.listeners[t] || []).filter((f) => f !== fn);
  }
  dispatchEvent(ev) {
    ev.target = ev.target || this;
    let stopped = false;
    ev.preventDefault = ev.preventDefault || (() => {});
    const origStop = ev.stopPropagation;
    ev.stopPropagation = () => {
      stopped = true;
      if (origStop) origStop();
    };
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
    const matchSingle = (el, s) => {
      if (s.startsWith("#")) return el.id === s.slice(1);
      if (s.startsWith(".")) {
        const m = /^\.([a-zA-Z0-9_-]+)(?:\[([^\]]+)\])?$/.exec(s);
        if (!m) return false;
        if (!el.classList.contains(m[1])) return false;
        if (m[2]) {
          const [k, rawV] = m[2].split("=");
          if (rawV !== undefined) {
            return el.getAttribute(k) === rawV.replace(/^"|"$/g, "");
          }
          return el.hasAttribute(k);
        }
        return true;
      }
      return el.tagName === s.toUpperCase();
    };
    const walk = (n) => {
      for (const c of n.children) {
        if (matchSingle(c, sel)) out.push(c);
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
  const tag = m[1];
  const attrsStr = m[2];
  const idM = /\bid="([^"]+)"/.exec(attrsStr);
  if (idM && !byId.has(idM[1])) {
    const el = new MockEl(tag);
    el.id = idM[1];
    if (/\bhidden\b/.test(attrsStr)) el.hidden = true;
    const clsM = /\bclass="([^"]+)"/.exec(attrsStr);
    if (clsM) el.className = clsM[1];
    byId.set(idM[1], el);
    body.appendChild(el);
  }
}
const ensureChild = (parentId, childId) => {
  const p = byId.get(parentId);
  const c = byId.get(childId);
  if (p && c && c.parentNode !== p) {
    if (c.parentNode) c.parentNode.removeChild(c);
    p.appendChild(c);
  }
};
ensureChild("p1BannerWrap", "p1SessionBanner");
ensureChild("p1BannerWrap", "p1ControllersPanel");
ensureChild("p1SessionBanner", "p1BannerTag");
ensureChild("p1SessionBanner", "p1BannerText");
ensureChild("p1SessionBanner", "p1BannerDisconnect");
ensureChild("p1SessionBanner", "p1BannerExpand");
ensureChild("p1Preview", "p1Wallpaper");
ensureChild("p1Preview", "p1PreviewName");
ensureChild("p1Preview", "p1PreviewHint");
ensureChild("p1Card", "p1Preview");
ensureChild("p1Card", "p1Watermark");
ensureChild("p1Card", "p1ActiveOverlay");
ensureChild("p1Card", "p1WolBtn");
ensureChild("content", "page-p1");
ensureChild("content", "page-p2");
ensureChild("content", "page-p3");
ensureChild("page-p1", "p1BannerWrap");
ensureChild("page-p3", "p3Groups");

// 给 P1 工具条注入文件传输按钮
const transferToolBtn = new MockEl("button");
transferToolBtn.className = "p1__tool";
transferToolBtn.dataset.tool = "transfer";
transferToolBtn.setAttribute("data-tool", "transfer");
byId.get("page-p1").appendChild(transferToolBtn);

const docListeners = {};
const eventListeners = {};
const invoked = [];
const toastCalls = [];
let openSessionShouldFailBusyOnce = false;
let forceDisconnectRejectOnce = null;

const myDevices = [
  {
    deviceId: "111222333",
    formattedId: "111 222 333",
    hostname: "Local-Mac",
    os: "macos",
    displayName: "本机 Mac",
    allowRemoteAssist: false,
    allowRemoteControl: true,
    online: true,
    isLocal: true,
    activeControllers: [],
  },
  {
    deviceId: "604928235",
    formattedId: "604 928 235",
    hostname: "Studio-Mac",
    os: "macos",
    displayName: "Studio-Mac",
    allowRemoteAssist: true,
    allowRemoteControl: true,
    online: true,
    isLocal: false,
    activeControllers: [
      {
        sessionId: "sess-1",
        controllerDeviceId: "888777666",
        controllerDeviceName: "iPad Pro",
        controllerOs: "ios",
        isOwner: true,
        mode: "remote_control",
        connectedAtMs: 1700000000000,
      },
    ],
  },
  {
    deviceId: "999888777",
    formattedId: "999 888 777",
    hostname: "Offline-Win",
    os: "windows",
    displayName: "Offline-Win",
    allowRemoteAssist: true,
    allowRemoteControl: true,
    online: false,
    isLocal: false,
    activeControllers: [
      {
        sessionId: "stale-offline",
        controllerDeviceId: "123123123",
        controllerDeviceName: "Should-Not-Show",
        controllerOs: "macos",
        isOwner: true,
        mode: "remote_control",
        connectedAtMs: 1700000000000,
      },
    ],
  },
];

const documentObj = {
  readyState: "complete",
  hidden: false,
  body,
  documentElement: docEl,
  getElementById: (id) => byId.get(id) || null,
  querySelector: (sel) => (sel.startsWith("#") && !sel.includes(" ") ? byId.get(sel.slice(1)) || null : body.querySelector(sel)),
  querySelectorAll: (sel) => body.querySelectorAll(sel),
  createElement: (tag) => new MockEl(tag),
  createElementNS: (_ns, tag) => new MockEl(tag),
  createTextNode: (txt) => { const n = new MockEl("#text"); n._text = String(txt); return n; },
  addEventListener: (t, fn) => { (docListeners[t] ||= []).push(fn); },
  removeEventListener: (t, fn) => { docListeners[t] = (docListeners[t] || []).filter((f) => f !== fn); },
};

const windowObj = {
  location: { search: "", hash: "" },
  innerWidth: 1200,
  innerHeight: 800,
  document: documentObj,
  navigator: { platform: "MacIntel", clipboard: {} },
  localStorage: { getItem: () => null, setItem: () => {} },
  setTimeout: () => 1,
  clearTimeout: () => {},
  setInterval: () => 1,
  clearInterval: () => {},
  requestAnimationFrame: (fn) => { fn(); return 1; },
  getComputedStyle: () => ({ lineHeight: "20px" }),
  addEventListener: () => {},
  removeEventListener: () => {},
  RCOverlay: {
    toast: (msg) => {
      toastCalls.push(String(msg));
    },
  },
  __TAURI_INTERNALS__: {
    invoke: (cmd, args) => {
      invoked.push({ cmd, args });
      if (cmd === "get_gate_status") {
        return Promise.resolve({
          gate: "authenticated",
          serverConfigured: true,
          deviceId: "111222333",
          deviceIdFormatted: "111 222 333",
          user: { id: "u1", email: "u@example.com", displayName: "U", role: "user", mustChangePassword: false },
        });
      }
      if (cmd === "list_my_devices") return Promise.resolve(myDevices);
      if (cmd === "get_server_config") return Promise.resolve({ state: "connected", deviceId: "111222333" });
      if (cmd === "get_host_status") return Promise.resolve({ enabled: true, password: "ABCD", customPassword: false, permissions: { platformSupported: false } });
      if (cmd === "check_permissions") return Promise.resolve({ platformSupported: false, allGranted: true });
      if (cmd === "get_active_session_info") return Promise.resolve({ active: false });
      if (cmd === "get_device_snapshots") return Promise.resolve([]);
      if (cmd === "list_lan_devices") return Promise.resolve([]);
      if (cmd === "open_session") {
        if (openSessionShouldFailBusyOnce && !(args && args.cfg && args.cfg.takeover)) {
          openSessionShouldFailBusyOnce = false;
          return Promise.reject({
            message: "target_in_session",
            uiError: { code: "signal.target_in_session", title: "设备正在被远程控制", message: "目标设备正在被控制中" },
          });
        }
        return Promise.resolve();
      }
      if (cmd === "force_disconnect_remote_device") {
        if (forceDisconnectRejectOnce) {
          const err = forceDisconnectRejectOnce;
          forceDisconnectRejectOnce = null;
          return Promise.reject(err);
        }
        return Promise.resolve();
      }
      if (cmd === "disconnect_session") return Promise.resolve();
      if (cmd === "session_command") return Promise.resolve();
      if (cmd === "open_tool_window") return Promise.resolve();
      return Promise.resolve(null);
    },
  },
  __TAURI__: {
    event: {
      listen: (name, fn) => {
        (eventListeners[name] ||= []).push(fn);
        return Promise.resolve(() => {});
      },
    },
  },
};
windowObj.window = windowObj;
windowObj.self = windowObj;

const ctx = vm.createContext({
  window: windowObj,
  document: documentObj,
  navigator: windowObj.navigator,
  localStorage: windowObj.localStorage,
  console,
  setTimeout: windowObj.setTimeout,
  clearTimeout: windowObj.clearTimeout,
  setInterval: windowObj.setInterval,
  clearInterval: windowObj.clearInterval,
  Promise,
  Date,
  Math,
  Number,
  String,
  Boolean,
  Array,
  Object,
});
vm.runInContext(mockCode, ctx);
vm.runInContext(bridgeCode, ctx);
vm.runInContext(errorDisplayCode, ctx);
for (const s of appScripts) {
  vm.runInContext(s.code, ctx, { filename: s.rel });
}

(async () => {
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 12; i++) await Promise.resolve();

  // 1) 左侧边栏在线被控设备显示 [📺 1]，离线设备不显示
  const sidebarRows = byId.get("sidebarDevices").querySelectorAll(".sidebar__row");
  const studioRow = sidebarRows.find((r) => r.dataset.key === "device:604928235");
  const offlineRow = sidebarRows.find((r) => r.dataset.key === "device:999888777");
  assert(studioRow, "Studio-Mac 应在侧栏中");
  assert(offlineRow, "Offline-Win 应在侧栏中");
  const studioBadge = studioRow.querySelector(".sidebar__ctrl-badge");
  assert(studioBadge && studioBadge.textContent === "1", "Studio-Mac 侧栏徽标应显示 1");
  assert(!offlineRow.querySelector(".sidebar__ctrl-badge"), "离线设备不得显示被控徽标");

  // 2) 推送 signal://device-control-state（2 台控制端：1 本账号 + 1 访客），校验侧栏与 P1 横幅+下拉
  studioRow.click();
  const ctrlHandlers = eventListeners["signal://device-control-state"] || [];
  assert(ctrlHandlers.length > 0, "必须注册 signal://device-control-state 监听");
  ctrlHandlers[0]({
    payload: {
      deviceId: "604928235",
      activeControllers: [
        {
          sessionId: "s-owner",
          controllerDeviceId: "888777666",
          controllerDeviceName: "Office Mac",
          controllerOs: "macos",
          isOwner: true,
          mode: "remote_control",
          connectedAtMs: 1700000001000,
        },
        {
          sessionId: "s-guest",
          controllerDeviceId: "777666555",
          controllerDeviceName: "Guest Win",
          controllerOs: "windows",
          isOwner: false,
          mode: "watch_only",
          connectedAtMs: 1700000002000,
        },
      ],
    },
  });

  const updatedBadge = byId.get("sidebarDevices").querySelectorAll(".sidebar__row")
    .find((r) => r.dataset.key === "device:604928235")
    .querySelector(".sidebar__ctrl-badge");
  assert.strictEqual(updatedBadge.textContent, "2", "侧栏胶囊徽标应实时更新为 2");
  assert.strictEqual(byId.get("p1BannerWrap").hidden, false);
  assert.strictEqual(byId.get("p1SessionBanner").hidden, false);
  assert.strictEqual(byId.get("p1BannerTag").textContent, "被控中");
  assert(
    byId.get("p1BannerText").textContent.includes("2 台设备")
      && byId.get("p1BannerText").textContent.includes("1 台本账号")
      && byId.get("p1BannerText").textContent.includes("1 台访客"),
    "P1 横幅文案应准确表达本账号与访客数量"
  );

  // 点击下拉箭头展开控制端列表并单条断开
  assert.strictEqual(byId.get("p1BannerExpand").hidden, false);
  assert.strictEqual(byId.get("p1ControllersPanel").hidden, true);
  byId.get("p1BannerExpand").click();
  assert.strictEqual(byId.get("p1ControllersPanel").hidden, false);
  const ctrlItems = byId.get("p1ControllersPanel").querySelectorAll(".p1__ctrl-item");
  assert.strictEqual(ctrlItems.length, 2);
  assert(ctrlItems[0].textContent.includes("Office Mac") && ctrlItems[0].textContent.includes("远程控制"));
  assert(ctrlItems[1].textContent.includes("Guest Win") && ctrlItems[1].textContent.includes("观看模式"));

  ctrlItems[1].querySelector(".p1__ctrl-disconnect").click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 6; i++) await Promise.resolve();
  const singleDisc = invoked.find((x) => x.cmd === "force_disconnect_remote_device" && x.args.sessionId === "s-guest");
  assert(singleDisc, "单条断开必须调用 force_disconnect_remote_device 并携带 sessionId");
  assert.strictEqual(singleDisc.args.deviceId, "604928235");
  assert.strictEqual(singleDisc.args.controllerDeviceId, "777666555");

  // 点击「断开所有远控」
  byId.get("p1BannerDisconnect").click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 6; i++) await Promise.resolve();
  const allDisc = invoked.find(
    (x) => x.cmd === "force_disconnect_remote_device" && x.args.sessionId === null && x.args.controllerDeviceId === null
  );
  assert(allDisc, "断开所有远控必须调用 force_disconnect_remote_device(deviceId, null, null)");

  // 3) 已知被控中时点击「进入桌面」与「文件传输」必须先弹出「接管当前设备」确认框
  const openBefore = invoked.filter((x) => x.cmd === "open_session").length;
  byId.get("p1Card").click();
  assert.strictEqual(invoked.filter((x) => x.cmd === "open_session").length, openBefore, "确认接管前不得发起 open_session");
  let takeoverModal = body.querySelector(".rc-modal--takeover");
  assert(takeoverModal, "必须弹出接管当前设备确认弹窗");
  assert(takeoverModal.textContent.includes("接管当前设备"));
  assert(takeoverModal.textContent.includes("当前设备正在被控中，接管设备后可进行远控。"));
  takeoverModal.querySelector(".rc-takeover-modal__confirm").click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 6; i++) await Promise.resolve();
  let lastOpen = invoked.filter((x) => x.cmd === "open_session").pop();
  assert(lastOpen && lastOpen.args.cfg.takeover === true, "点击接管设备后必须以 takeover: true 调用 open_session");

  // 文件传输拦截弹窗
  const openBeforeTool = invoked.filter((x) => x.cmd === "open_session").length;
  transferToolBtn.click();
  assert.strictEqual(invoked.filter((x) => x.cmd === "open_session").length, openBeforeTool);
  takeoverModal = body.querySelector(".rc-modal--takeover");
  assert(takeoverModal, "点击文件传输时同样必须弹出接管弹窗");
  takeoverModal.querySelector(".rc-takeover-modal__confirm").click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 6; i++) await Promise.resolve();
  lastOpen = invoked.filter((x) => x.cmd === "open_session").pop();
  assert(lastOpen && lastOpen.args.cfg.takeover === true && lastOpen.args.cfg.headless === true);

  // 4) 本地缓存为空时，open_session 收到 signal.target_in_session 也必须弹窗并支持 takeover: true 重试
  ctrlHandlers[0]({ payload: { deviceId: "604928235", activeControllers: [] } });
  openSessionShouldFailBusyOnce = true;
  byId.get("p1Card").click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 10; i++) await Promise.resolve();
  takeoverModal = body.querySelector(".rc-modal--takeover");
  assert(takeoverModal, "信令返回 signal.target_in_session 后必须弹出接管弹窗");
  takeoverModal.querySelector(".rc-takeover-modal__confirm").click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 6; i++) await Promise.resolve();
  lastOpen = invoked.filter((x) => x.cmd === "open_session").pop();
  assert(lastOpen && lastOpen.args.cfg.takeover === true, "弹窗确认后必须以 takeover: true 重试 open_session");

  // 5) Review Issue 1: 本地缓存为空时点击工具栏（文件传输），不得抢先打开工具窗口；
  //    收到 target_in_session 后仅在主窗口弹窗，取消不得残留打开工具窗口，确认接管且 open_session 成功后才打开一次工具窗口。
  const toolWinsBefore = invoked.filter((x) => x.cmd === "open_tool_window").length;
  openSessionShouldFailBusyOnce = true;
  transferToolBtn.click();
  assert.strictEqual(
    invoked.filter((x) => x.cmd === "open_tool_window").length,
    toolWinsBefore,
    "open_session 未完成前不得提前打开工具窗口"
  );
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 10; i++) await Promise.resolve();
  assert.strictEqual(
    invoked.filter((x) => x.cmd === "open_tool_window").length,
    toolWinsBefore,
    "target_in_session 时不得打开工具窗口遮挡接管弹窗"
  );
  takeoverModal = body.querySelector(".rc-modal--takeover");
  assert(takeoverModal, "工具入口收到 target_in_session 后必须弹出接管弹窗");
  takeoverModal.querySelector(".rc-takeover-modal__cancel").click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 6; i++) await Promise.resolve();
  assert.strictEqual(
    invoked.filter((x) => x.cmd === "open_tool_window").length,
    toolWinsBefore,
    "取消接管后不得残留打开工具窗口"
  );

  openSessionShouldFailBusyOnce = true;
  transferToolBtn.click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 10; i++) await Promise.resolve();
  takeoverModal = body.querySelector(".rc-modal--takeover");
  assert(takeoverModal, "再次点击工具入口收到 target_in_session 后必须弹出接管弹窗");
  takeoverModal.querySelector(".rc-takeover-modal__confirm").click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 10; i++) await Promise.resolve();
  const toolWinCalls = invoked.filter((x) => x.cmd === "open_tool_window");
  assert.strictEqual(
    toolWinCalls.length,
    toolWinsBefore + 1,
    "确认接管且 open_session 成功后必须仅打开一次工具窗口"
  );
  assert.strictEqual(toolWinCalls[toolWinCalls.length - 1].args.kind, "transfer");

  // 6) Review Issue 2: signal://device-control-state 早于 device://status-changed(online:true) 到达时不得丢失控制端列表
  const statusHandlers = eventListeners["device://status-changed"] || [];
  assert(statusHandlers.length > 0, "必须注册 device://status-changed 监听");
  ctrlHandlers[0]({
    payload: {
      deviceId: "999888777",
      activeControllers: [
        {
          sessionId: "s-early",
          controllerDeviceId: "555444333",
          controllerDeviceName: "Mac mini",
          controllerOs: "macos",
          isOwner: true,
          mode: "remote_control",
          connectedAtMs: 1700000003000,
        },
      ],
    },
  });
  let earlyOfflineRow = byId
    .get("sidebarDevices")
    .querySelectorAll(".sidebar__row")
    .find((r) => r.dataset.key === "device:999888777");
  assert(!earlyOfflineRow.querySelector(".sidebar__ctrl-badge"), "设备仍离线时侧栏不应提前显示被控徽标");

  statusHandlers[0]({ payload: { deviceId: "999888777", online: true } });
  let nowOnlineRow = byId
    .get("sidebarDevices")
    .querySelectorAll(".sidebar__row")
    .find((r) => r.dataset.key === "device:999888777");
  let nowOnlineBadge = nowOnlineRow.querySelector(".sidebar__ctrl-badge");
  assert(nowOnlineBadge && nowOnlineBadge.textContent === "1", "device://status-changed(online:true) 到达后必须恢复显示侧栏被控徽标 1");

  nowOnlineRow.click();
  assert.strictEqual(byId.get("p1BannerWrap").hidden, false, "选中刚上线且先收到控制态的设备时 P1 被控横幅必须显示");
  assert(byId.get("p1BannerText").textContent.includes("1 台本账号"), "P1 横幅文案应显示 1 台本账号");

  // 再次离线时应清空
  statusHandlers[0]({ payload: { deviceId: "999888777", online: false } });
  let backOfflineRow = byId
    .get("sidebarDevices")
    .querySelectorAll(".sidebar__row")
    .find((r) => r.dataset.key === "device:999888777");
  assert(!backOfflineRow.querySelector(".sidebar__ctrl-badge"), "设备再次离线后侧栏被控徽标应清空");

  // 7) force_disconnect_remote_device 返回 UiCommandError 对象时，toast 不得出现 [object Object]，应展示可读文案
  const studioRowAgain = byId
    .get("sidebarDevices")
    .querySelectorAll(".sidebar__row")
    .find((r) => r.dataset.key === "device:604928235");
  studioRowAgain.click();
  ctrlHandlers[0]({
    payload: {
      deviceId: "604928235",
      activeControllers: [
        {
          sessionId: "s-err-obj",
          controllerDeviceId: "888777666",
          controllerDeviceName: "Office Mac",
          controllerOs: "macos",
          isOwner: true,
          mode: "remote_control",
          connectedAtMs: 1700000004000,
        },
      ],
    },
  });
  const toastsBeforeForceErr = toastCalls.length;
  forceDisconnectRejectOnce = {
    message: "target_offline",
    uiError: {
      code: "signal.target_offline",
      title: "设备不在线",
      message: "目标设备当前不在线，无法断开远控",
      detail: "peer not connected",
    },
  };
  byId.get("p1BannerDisconnect").click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 6; i++) await Promise.resolve();
  assert(toastCalls.length > toastsBeforeForceErr, "force_disconnect_remote_device 失败时应弹 toast");
  const lastForceErrToast = toastCalls[toastCalls.length - 1];
  assert(
    !lastForceErrToast.includes("[object Object]"),
    "UiCommandError 失败提示不得拼接为 [object Object]: " + lastForceErrToast
  );
  assert(
    lastForceErrToast.includes("目标设备当前不在线，无法断开远控"),
    "UiCommandError 失败提示应展示可读中文文案: " + lastForceErrToast
  );
  assert.strictEqual(byId.get("p1BannerDisconnect").disabled, false, "失败后断开按钮应恢复可点");

  // 8) 本机正控制该设备且 controllers.length > 0 时，点击 #p1BannerDisconnect 应同时触发远端断开与本地断开
  const activeSessionHandlers = eventListeners["session://active-state"] || [];
  assert(activeSessionHandlers.length > 0, "必须注册 session://active-state 监听");
  activeSessionHandlers[0]({
    payload: {
      active: true,
      sessionId: 1,
      target: "604928235",
      deviceKey: "device:604928235",
      deviceName: "Studio-Mac",
      connected: true,
      mediaActive: true,
      sessions: [
        {
          active: true,
          sessionId: 1,
          target: "604928235",
          deviceKey: "device:604928235",
          deviceName: "Studio-Mac",
          connected: true,
          mediaActive: true,
        },
      ],
    },
  });
  const invokedCountBeforeBoth = invoked.length;
  const toastsBeforeBoth = toastCalls.length;
  byId.get("p1BannerDisconnect").click();
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 6; i++) await Promise.resolve();
  const callsAfterBoth = invoked.slice(invokedCountBeforeBoth);
  const bothRemoteDisc = callsAfterBoth.find(
    (x) =>
      x.cmd === "force_disconnect_remote_device" &&
      x.args.deviceId === "604928235" &&
      x.args.controllerDeviceId === null &&
      x.args.sessionId === null
  );
  const bothLocalDisc = callsAfterBoth.find(
    (x) =>
      (x.cmd === "disconnect_session" && x.args && x.args.sessionId === 1) ||
      (x.cmd === "session_command" && x.args && x.args.cmd && x.args.cmd.type === "disconnect")
  );
  assert(bothRemoteDisc, "同时存在本机活跃会话与控制端列表时必须触发 force_disconnect_remote_device");
  assert(bothLocalDisc, "同时存在本机活跃会话与控制端列表时必须同步触发本地会话断开（disconnect_session / session_command）");
  assert.strictEqual(
    toastCalls.length,
    toastsBeforeBoth + 1,
    "双路径同时成功时仅应触发 1 条 toast，避免双重弹窗"
  );
  assert.strictEqual(toastCalls[toastCalls.length - 1], "已发送断开所有远控指令");

  console.log("APP_DOM_HARNESS_OK");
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
        .expect("执行 node app.js DOM harness");
    assert!(
        out.status.success(),
        "node app.js harness 失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("APP_DOM_HARNESS_OK"));
}

#[test]
fn session_preempted_stops_auto_reconnect_and_offers_takeover_in_dom_harness() {
    let ui = ui_dir();
    let script = r###"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "session.html"), "utf8");
const bridgeCode = fs.readFileSync(path.join(uiDir, "assets/js/bridge.js"), "utf8");
const errorDisplayCode = fs.readFileSync(path.join(uiDir, "assets/js/error-display.js"), "utf8");
const sessionScriptPaths = [...html.matchAll(/<script\s+src="(assets\/js\/session(?:-[^"]+)?\.js)"/g)].map((m) => m[1]);
assert(
  sessionScriptPaths.length > 0 && sessionScriptPaths[sessionScriptPaths.length - 1] === "assets/js/session.js",
  "session.html 必须按序加载 session*.js 且以 assets/js/session.js 结尾"
);
const sessionScripts = sessionScriptPaths.map((rel) => ({
  rel,
  code: fs.readFileSync(path.join(uiDir, rel), "utf8"),
}));

class MockEl {
  constructor(tag = "div") {
    this.tagName = tag.toUpperCase();
    this.attributes = {};
    this.children = [];
    this.parentNode = null;
    this.hidden = false;
    this.disabled = false;
    this.checked = false;
    this.value = "";
    this.style = {};
    this.listeners = {};
    this._text = "";
    this.classList = {
      _set: new Set(),
      add: (...cs) => cs.forEach((c) => this.classList._set.add(c)),
      remove: (...cs) => cs.forEach((c) => this.classList._set.delete(c)),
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
  set id(v) { this.attributes.id = String(v); }
  get className() { return Array.from(this.classList._set).join(" "); }
  set className(v) { this.classList._set = new Set(String(v).split(/\s+/).filter(Boolean)); }
  get firstChild() { return this.children[0] || null; }
  get textContent() { return this._text || this.children.map((c) => c.textContent).join(""); }
  set textContent(v) { this._text = v == null ? "" : String(v); this.children = []; }
  setAttribute(k, v) { this.attributes[k] = String(v); if (k === "class") this.className = v; if (k === "id") this.attributes.id = String(v); }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attributes, k) ? this.attributes[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attributes, k); }
  removeAttribute(k) { delete this.attributes[k]; }
  appendChild(c) { c.parentNode = this; this.children.push(c); return c; }
  removeChild(c) { const i = this.children.indexOf(c); if (i >= 0) this.children.splice(i, 1); c.parentNode = null; return c; }
  addEventListener(t, fn) { (this.listeners[t] ||= []).push(fn); }
  dispatchEvent(ev) {
    ev.target = ev.target || this;
    ev.preventDefault = ev.preventDefault || (() => {});
    ev.stopPropagation = ev.stopPropagation || (() => {});
    for (const fn of this.listeners[ev.type] || []) fn(ev);
  }
  click() { this.dispatchEvent({ type: "click", target: this }); }
  contains(node) { let cur = node; while (cur) { if (cur === this) return true; cur = cur.parentNode; } return false; }
  closest() { return null; }
  getBoundingClientRect() { return { left: 0, top: 0, right: 1280, bottom: 800, width: 1280, height: 800 }; }
  querySelectorAll(sel) {
    const out = [];
    const match = (el) => {
      if (sel.startsWith(".")) return el.classList.contains(sel.slice(1));
      if (sel.startsWith("#")) return el.id === sel.slice(1);
      return false;
    };
    const walk = (n) => { for (const c of n.children) { if (match(c)) out.push(c); walk(c); } };
    walk(this);
    return out;
  }
  querySelector(sel) { return this.querySelectorAll(sel)[0] || null; }
}

const byId = new Map();
const body = new MockEl("body");
const tagRe = /<([a-zA-Z0-9-]+)([^>]*)>/g;
let m;
while ((m = tagRe.exec(html)) !== null) {
  const tag = m[1];
  const attrsStr = m[2];
  const idM = /\bid="([^"]+)"/.exec(attrsStr);
  if (idM && !byId.has(idM[1])) {
    const el = new MockEl(tag);
    el.id = idM[1];
    if (/\bhidden\b/.test(attrsStr)) el.hidden = true;
    const clsM = /\bclass="([^"]+)"/.exec(attrsStr);
    if (clsM) el.className = clsM[1];
    byId.set(idM[1], el);
    body.appendChild(el);
  }
}
const modeWrap = new MockEl("div");
modeWrap.className = "sn-stage__mode-wrap";
byId.get("stage-ended-panel").appendChild(modeWrap);
byId.get("stage-ended-panel").appendChild(byId.get("btn-stage-reconnect"));
byId.get("stage-ended-panel").appendChild(byId.get("btn-stage-close"));

let nextTimerId = 100;
const clearedTimers = [];
const activeTimers = new Map();
const eventListeners = {};
const invoked = [];

const documentObj = {
  readyState: "complete",
  body,
  getElementById: (id) => byId.get(id) || null,
  querySelector: (sel) => (sel.startsWith("#") ? byId.get(sel.slice(1)) || null : body.querySelector(sel)),
  querySelectorAll: (sel) => body.querySelectorAll(sel),
  createElement: (tag) => new MockEl(tag),
  createElementNS: (_ns, tag) => new MockEl(tag),
  createTextNode: (txt) => { const n = new MockEl("#text"); n._text = String(txt); return n; },
  addEventListener: () => {},
  removeEventListener: () => {},
};

const windowObj = {
  location: { search: "" },
  document: documentObj,
  navigator: { platform: "MacIntel" },
  setTimeout: (fn, delay) => {
    const id = nextTimerId++;
    activeTimers.set(id, { fn, delay });
    return id;
  },
  clearTimeout: (id) => {
    clearedTimers.push(id);
    activeTimers.delete(id);
  },
  setInterval: () => 1,
  clearInterval: () => {},
  requestAnimationFrame: (fn) => { fn(); return 1; },
  getComputedStyle: () => ({ lineHeight: "20px" }),
  addEventListener: () => {},
  __TAURI_INTERNALS__: {
    invoke: (cmd, args) => {
      invoked.push({ cmd, args });
      return Promise.resolve(null);
    },
  },
  __TAURI__: {
    event: {
      listen: (name, fn) => {
        (eventListeners[name] ||= []).push(fn);
        return Promise.resolve(() => {});
      },
    },
  },
};
windowObj.window = windowObj;

const ctx = vm.createContext({
  window: windowObj,
  document: documentObj,
  navigator: windowObj.navigator,
  URLSearchParams,
  console,
  setTimeout: windowObj.setTimeout,
  clearTimeout: windowObj.clearTimeout,
  setInterval: windowObj.setInterval,
  clearInterval: windowObj.clearInterval,
  Promise,
  Date,
  Math,
  Number,
  String,
  Boolean,
  Array,
  Object,
});
vm.runInContext(bridgeCode, ctx);
vm.runInContext(errorDisplayCode, ctx);
for (const s of sessionScripts) {
  vm.runInContext(s.code, ctx, { filename: s.rel });
}

(async () => {
  await new Promise((r) => setTimeout(r, 0));
  for (let i = 0; i < 6; i++) await Promise.resolve();

  const onSessionUpdate = (eventListeners["session://update"] || [])[0];
  assert(onSessionUpdate, "session.js 必须注册 session://update 监听");

  // 1) 模拟之前曾触发 session_switching 自动重连计时器
  onSessionUpdate({ payload: { kind: "ended", data: { reason: "远端正在切换系统桌面，自动重连中…", recoverable: true } } });
  const pendingTimerCountBefore = activeTimers.size;
  assert(pendingTimerCountBefore >= 1, "切换桌面时应有自动重连计时器");

  // 2) 收到 preempted 断开事件（disconnected + ended）
  onSessionUpdate({
    payload: {
      kind: "disconnected",
      data: {
        reason: "ByeReceived(Preempted)",
        preempted: true,
        busy_controlled: false,
        auto_reconnect_eligible: false,
        ui_error: {
          code: "session.preempted",
          title: "连接已被接管",
          message: "当前远程控制连接已被其他设备接管，本次会话已断开。",
          suggestion: "如需继续控制，请确认对方操作完成后手动重新发起连接。",
          severity: "warning",
          presentation: "modal",
          action: "none",
          retryable: false,
        },
      },
    },
  });
  onSessionUpdate({
    payload: {
      kind: "ended",
      data: {
        reason: "当前连接已被其他设备接管",
        recoverable: true, // 即使错误标记 recoverable=true，前端也必须按 preempted 禁止重连
        ui_error: {
          code: "session.preempted",
          title: "连接已被接管",
          message: "当前远程控制连接已被其他设备接管，本次会话已断开。",
          suggestion: "如需继续控制，请确认对方操作完成后手动重新发起连接。",
          severity: "warning",
          presentation: "modal",
          action: "none",
          retryable: false,
        },
      },
    },
  });

  assert(clearedTimers.length > 0, "preempted 必须清空此前所有自动重连计时器");
  assert.strictEqual(byId.get("stage-overlay").hidden, false);
  assert.strictEqual(byId.get("stage-overlay").getAttribute("data-state"), "ended");
  assert.strictEqual(byId.get("stage-title").textContent, "当前远控连接已被其他设备接管");
  assert.strictEqual(modeWrap.hidden, true, "preempted 面板应隐藏模式切换，仅提供返回主页/重新接管");
  assert.strictEqual(byId.get("btn-stage-reconnect").textContent, "重新接管");
  assert.strictEqual(byId.get("btn-stage-close").textContent, "返回主页");

  // 点击「重新接管」必须传 takeover: true
  byId.get("btn-stage-reconnect").click();
  await new Promise((r) => setTimeout(r, 0));
  const reconnCall = invoked.find((x) => x.cmd === "trigger_reconnect_now");
  assert(reconnCall && reconnCall.args && reconnCall.args.takeover === true, "重新接管必须传递 takeover: true");

  console.log("SESSION_PREEMPTED_DOM_HARNESS_OK");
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
        .expect("执行 node session.js DOM harness");
    assert!(
        out.status.success(),
        "node session.js harness 失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("SESSION_PREEMPTED_DOM_HARNESS_OK"));
}
