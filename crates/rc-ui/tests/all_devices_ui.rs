//! `#6 「全部设备」页面重做` 静态契约与 Node DOM 行为回归测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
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
fn all_devices_html_css_js_contracts_hold() {
    let ui = ui_dir();
    let html = std::fs::read_to_string(ui.join("index.html")).expect("读取 index.html");
    let main_css =
        std::fs::read_to_string(ui.join("assets/css/pages/main.css")).expect("读取 main.css");
    let app_scripts = read_app_scripts_in_html_order(&ui, &html);
    let app_js = app_scripts
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mock_js = std::fs::read_to_string(ui.join("assets/js/mock.js")).expect("读取 mock.js");

    for symbol in [
        "id=\"i-os-macos\"",
        "id=\"i-os-windows\"",
        "id=\"i-os-android\"",
        "id=\"i-smartphone\"",
        "id=\"i-tablet\"",
        "id=\"i-info\"",
        "id=\"i-chevron-right\"",
        "id=\"page-p3\"",
        "id=\"p3Groups\"",
    ] {
        assert!(html.contains(symbol), "index.html 缺少 {symbol}");
    }

    for selector in [
        ".rc-modal--device-info",
        ".rc-device-info__card",
        ".rc-device-info__rename-btn",
        ".rc-device-info__done-btn",
        ".rc-device-info__remove-btn",
    ] {
        assert!(main_css.contains(selector), "main.css 缺少 {selector}");
    }

    assert!(
        !app_js.contains(".innerHTML") && !app_js.contains(".insertAdjacentHTML"),
        "app.js 严禁使用 .innerHTML / .insertAdjacentHTML"
    );
    assert!(
        app_js.contains("openDeviceInfoModal")
            && app_js.contains("canEnterDeviceControlPage")
            && app_js.contains("p3IconSpec"),
        "app.js 缺少 P3 重做核心函数"
    );
    assert!(
        mock_js.contains("cpuModel") && mock_js.contains("totalMemoryMb"),
        "mock.js 缺少预览硬件字段"
    );
}

#[test]
fn all_devices_page_and_info_modal_pass_in_node_dom_harness() {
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
const appScriptPaths = [...html.matchAll(/<script\s+src="(assets\/js\/app(?:-[^"]+)?\.js)"/g)].map((m) => m[1]);
assert(
  appScriptPaths.length > 0 && appScriptPaths[appScriptPaths.length - 1] === "assets/js/app.js",
  "index.html 必须按序加载 app*.js 且以 assets/js/app.js 结尾"
);
const appScripts = appScriptPaths.map((rel) => ({
  rel,
  code: fs.readFileSync(path.join(uiDir, rel), "utf8"),
}));

function makeHarness({ isTauri, myDevices, hash = "" }) {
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
      if (!stopped && this.parentNode) {
        this.parentNode.dispatchEvent(ev);
      }
    }
    click() {
      this.dispatchEvent({ type: "click", target: this });
    }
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
  // Ensure common nested containers exist cleanly
  const ensureChild = (parentId, childId) => {
    const p = byId.get(parentId);
    const c = byId.get(childId);
    if (p && c && c.parentNode !== p) {
      if (c.parentNode) c.parentNode.removeChild(c);
      p.appendChild(c);
    }
  };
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
  ensureChild("page-p3", "p3Groups");
  ensureChild("page-p3", "p3Empty");

  const docListeners = {};
  const eventHandlers = {};
  const invoked = [];
  const toasts = [];
  const documentObj = {
    readyState: "complete",
    hidden: false,
    body,
    documentElement: docEl,
    getElementById: (id) => byId.get(id) || null,
    querySelector: (sel) => {
      if (sel.startsWith("#") && !sel.includes(" ")) {
        return byId.get(sel.slice(1)) || null;
      }
      return body.querySelector(sel);
    },
    querySelectorAll: (sel) => body.querySelectorAll(sel),
    createElement: (tag) => new MockEl(tag),
    createElementNS: (_ns, tag) => new MockEl(tag),
    createTextNode: (txt) => {
      const n = new MockEl("#text");
      n._text = String(txt);
      return n;
    },
    addEventListener: (t, fn) => { (docListeners[t] ||= []).push(fn); },
    removeEventListener: (t, fn) => {
      docListeners[t] = (docListeners[t] || []).filter((f) => f !== fn);
    },
  };

  const windowObj = {
    location: { search: "", hash },
    innerWidth: 1200,
    innerHeight: 800,
    document: documentObj,
    navigator: { platform: "MacIntel", clipboard: {} },
    localStorage: { getItem: () => null, setItem: () => {} },
    setTimeout: (fn) => { return 1; },
    clearTimeout: () => {},
    setInterval: () => 1,
    clearInterval: () => {},
    requestAnimationFrame: (fn) => { if (typeof fn === "function") fn(); return 1; },
    cancelAnimationFrame: () => {},
    getComputedStyle: () => ({ lineHeight: "20px" }),
    addEventListener: () => {},
    removeEventListener: () => {},
    RCOverlay: {
      closeAll: () => {},
      toast: (msg) => toasts.push(String(msg)),
    },
  };

  if (isTauri) {
    windowObj.__TAURI__ = {
      core: {
        invoke: (cmd, args) => {
          invoked.push({ cmd, args });
          if (cmd === "get_gate_status") {
            return Promise.resolve({ gate: "authenticated", serverConfigured: true, loggedIn: true });
          }
          if (cmd === "list_my_devices") {
            return Promise.resolve(myDevices);
          }
          if (cmd === "rename_my_device") {
            return Promise.resolve({ ...myDevices[0], alias: args.alias, displayName: args.alias });
          }
          if (cmd === "remove_my_device") {
            return Promise.resolve();
          }
          if (cmd === "get_host_status") return Promise.resolve({ running: false, deviceCode: "111 222 333" });
          if (cmd === "get_server_config") return Promise.resolve({ configured: true, state: "connected" });
          if (cmd === "get_app_prefs") return Promise.resolve({});
          if (cmd === "get_general_prefs") return Promise.resolve({});
          if (cmd === "get_security_prefs") return Promise.resolve({});
          if (cmd === "get_app_info") return Promise.resolve({ version: "0.2.6", arch: "arm64" });
          if (cmd === "get_cached_release") return Promise.resolve(null);
          if (cmd === "check_permissions") return Promise.resolve({ platformSupported: true, hostReady: true, allGranted: true });
          if (cmd === "list_lan_devices") return Promise.resolve([]);
          if (cmd === "get_device_snapshots") return Promise.resolve({});
          if (cmd === "get_active_session_info") return Promise.resolve({ active: false });
          if (cmd === "get_client_lock_status") return Promise.resolve({ locked: false, hasPassword: false });
          return Promise.resolve(null);
        },
      },
      event: {
        listen: (name, cb) => {
          eventHandlers[name] = cb;
          return Promise.resolve(() => {});
        },
      },
    };
  }

  windowObj.window = windowObj;
  const sandbox = {
    window: windowObj,
    document: documentObj,
    navigator: windowObj.navigator,
    localStorage: windowObj.localStorage,
    setTimeout: windowObj.setTimeout,
    clearTimeout: windowObj.clearTimeout,
    setInterval: windowObj.setInterval,
    clearInterval: windowObj.clearInterval,
    CustomEvent: function (name, opts) { this.type = name; this.detail = opts && opts.detail; },
    URLSearchParams,
    console,
    Date,
    Number,
    String,
    Boolean,
    Array,
    Object,
    Math,
    Promise,
  };

  vm.createContext(sandbox);
  vm.runInContext(mockCode, sandbox);
  vm.runInContext(bridgeCode, sandbox);
  for (const s of appScripts) {
    vm.runInContext(s.code, sandbox, { filename: s.rel });
  }

  return { body, byId, docListeners, eventHandlers, invoked, toasts, sandbox };
}

function findRowByText(p3Groups, needle) {
  return p3Groups.querySelectorAll(".p3__row").find((r) => r.textContent.includes(needle));
}

function getUseHref(el) {
  const use = el.querySelector("use");
  return use ? use.getAttribute("href") : null;
}

async function run() {
  // 1) Tauri 真机设备列表模式回归测试
  const tauriDevices = [
    {
      deviceId: "111222333",
      formattedId: "111 222 333",
      hostname: "Y-MBP",
      os: "macos",
      appVersion: "0.2.6",
      arch: "arm64",
      cpuModel: "Apple M1 Pro",
      macAddress: "f0:18:98:4b:7d:12",
      totalMemoryMb: 16384,
      osVersion: "27.2",
      gpuModel: "Apple M1 Pro",
      alias: "Y的 MacBook Pro",
      displayName: "Y的 MacBook Pro",
      allowRemoteAssist: true,
      allowRemoteControl: true,
      disabled: false,
      online: true,
      inSession: false,
      isLocal: true,
      wolCapable: false,
    },
    {
      deviceId: "444555666",
      formattedId: "444 555 666",
      hostname: "WIN-OFFICE",
      os: "windows",
      appVersion: "0.2.6",
      arch: "x86_64",
      cpuModel: "AMD Ryzen 9 7950X",
      macAddress: "",
      totalMemoryMb: 0,
      osVersion: "Windows 11",
      gpuModel: "",
      alias: "",
      displayName: "WIN-OFFICE",
      allowRemoteAssist: false,
      allowRemoteControl: true,
      disabled: false,
      online: true,
      inSession: false,
      isLocal: false,
      wolCapable: true,
    },
    {
      deviceId: "777888999",
      formattedId: "777 888 999",
      hostname: "MAC-NO-RC",
      os: "macos",
      appVersion: "0.2.6",
      arch: "arm64",
      cpuModel: "Apple M2",
      macAddress: "aa:bb:cc:dd:ee:01",
      totalMemoryMb: 8192,
      osVersion: "15.1",
      gpuModel: "Apple M2",
      alias: "禁止远控的 Mac",
      displayName: "禁止远控的 Mac",
      allowRemoteAssist: false,
      allowRemoteControl: false,
      disabled: false,
      online: true,
      inSession: false,
      isLocal: false,
      wolCapable: false,
    },
    {
      deviceId: "888111222",
      formattedId: "888 111 222",
      hostname: "iPhone-17",
      os: "ios",
      appVersion: "0.2.6",
      arch: "arm64",
      cpuModel: "",
      macAddress: "",
      totalMemoryMb: 0,
      osVersion: "iOS 19.2",
      gpuModel: "",
      alias: "iPhone 17 Pro Max",
      displayName: "iPhone 17 Pro Max",
      allowRemoteAssist: false,
      allowRemoteControl: false,
      disabled: false,
      online: true,
      inSession: false,
      isLocal: false,
      wolCapable: false,
    },
    {
      deviceId: "999111222",
      formattedId: "999 111 222",
      hostname: "Pixel-9",
      os: "android",
      appVersion: "0.2.6",
      arch: "arm64",
      cpuModel: "Tensor G4",
      macAddress: "",
      totalMemoryMb: 12288,
      osVersion: "Android 15",
      gpuModel: "",
      alias: "Android 测试机",
      displayName: "Android 测试机",
      allowRemoteAssist: false,
      allowRemoteControl: true,
      disabled: false,
      online: true,
      inSession: false,
      isLocal: false,
      wolCapable: false,
    },
  ];

  const t = makeHarness({ isTauri: true, myDevices: tauriDevices });
  for (let i = 0; i < 6; i++) await Promise.resolve();

  // 左侧栏渲染可控设备（WIN-OFFICE 与 allowRemoteControl=true 的 Android）+ 全部设备，不渲染本机、禁止远控电脑或未开启远控的 iOS
  const sidebarNames = t.byId
    .get("sidebarDevices")
    .querySelectorAll(".sidebar__row")
    .map((r) => r.textContent);
  assert.deepStrictEqual(sidebarNames, ["WIN-OFFICE", "Android 测试机", "全部设备"]);

  // 点击侧栏「全部设备」进入 P3
  const allBtn = t.byId.get("sidebarDevices").querySelectorAll(".sidebar__row").find((r) => r.textContent.includes("全部设备"));
  assert(allBtn, "缺少侧栏全部设备按钮");
  allBtn.click();
  assert(t.byId.get("page-p3").classList.contains("is-active"), "应激活 P3 页面");

  const p3Groups = t.byId.get("p3Groups");
  const groupTitles = p3Groups.querySelectorAll(".p3__group-title").map((e) => e.textContent);
  const groupCounts = p3Groups.querySelectorAll(".p3__group-count").map((e) => e.textContent);
  assert.deepStrictEqual(groupTitles, ["电脑", "手机/平板"]);
  assert.deepStrictEqual(groupCounts, ["3", "2"]);

  // 行内不得出现设备码、版本号、「连接桌面」、铅笔、垃圾桶
  assert.strictEqual(p3Groups.querySelectorAll(".p3__device-id").length, 0);
  assert.strictEqual(p3Groups.querySelectorAll(".p3__version").length, 0);
  assert.strictEqual(p3Groups.querySelectorAll(".p3__action-pill").length, 0);
  const allUses = p3Groups.querySelectorAll("use").map((u) => u.getAttribute("href"));
  assert(!allUses.includes("#i-pencil") && !allUses.includes("#i-trash-2"), "列表行禁止保留铅笔或垃圾桶图标");

  // 图标检查
  const localRow = findRowByText(p3Groups, "Y的 MacBook Pro");
  const winRow = findRowByText(p3Groups, "WIN-OFFICE");
  const rcOffRow = findRowByText(p3Groups, "禁止远控的 Mac");
  const iosRow = findRowByText(p3Groups, "iPhone 17 Pro Max");
  const androidRow = findRowByText(p3Groups, "Android 测试机");
  assert(localRow && winRow && rcOffRow && iosRow && androidRow, "所有设备行都应渲染");

  // Issue 2：移动端（即使 allowRemoteControl === false）不得展示「未开启远控」警告徽标；仅非移动端电脑展示
  assert.strictEqual(iosRow.querySelectorAll(".p3__rc-off-pill").length, 0, "iOS 移动设备不得渲染「未开启远控」徽标");
  assert(!iosRow.classList.contains("p3__row--rc-disabled"), "iOS 移动设备不得带 rc-disabled 样式");
  assert.strictEqual(androidRow.querySelectorAll(".p3__rc-off-pill").length, 0, "Android 移动设备不得渲染「未开启远控」徽标");
  assert.strictEqual(rcOffRow.querySelectorAll(".p3__rc-off-pill").length, 1, "未开启远控电脑应渲染「未开启远控」徽标");

  assert.strictEqual(getUseHref(localRow.querySelector(".p3__icon")), "#i-os-macos");
  assert.strictEqual(getUseHref(winRow.querySelector(".p3__icon")), "#i-os-windows");
  assert.strictEqual(getUseHref(iosRow.querySelector(".p3__icon")), "#i-smartphone");
  assert.strictEqual(getUseHref(androidRow.querySelector(".p3__icon")), "#i-os-android");

  // 强红线：本机 / 不可控 iOS / 未开启远控电脑绝不显示 '>'，可控 Android 应显示 '>'
  assert.strictEqual(localRow.querySelectorAll(".p3__enter-btn").length, 0, "本机绝不显示 > 箭头");
  assert.strictEqual(localRow.querySelectorAll(".p3__info-btn").length, 1, "本机应显示 (i) 按钮");
  assert.strictEqual(rcOffRow.querySelectorAll(".p3__enter-btn").length, 0, "未开启远控电脑绝不显示 > 箭头");
  assert.strictEqual(iosRow.querySelectorAll(".p3__enter-btn").length, 0, "iOS 绝不显示 > 箭头");
  assert.strictEqual(androidRow.querySelectorAll(".p3__enter-btn").length, 1, "已开启远控的 Android 应显示 > 箭头");

  localRow.click();
  assert(t.byId.get("page-p3").classList.contains("is-active"), "点击本机行不得跳离 P3");
  assert(!t.byId.get("page-p1").classList.contains("is-active"), "点击本机行绝对不能跳转到 P1");
  let modal = t.body.querySelector(".rc-modal--device-info");
  assert(modal, "点击本机行应弹出设备信息弹窗");
  assert(modal.textContent.includes("Apple M1 Pro"));
  assert(modal.textContent.includes("f0:18:98:4b:7d:12"));
  assert(modal.textContent.includes("16384 MB"));
  assert(modal.textContent.includes("27.2"));
  assert.strictEqual(modal.querySelectorAll(".rc-device-info__remove-btn").length, 0, "本机弹窗不应有移除设备按钮");
  modal.querySelector(".rc-device-info__done-btn").click();
  assert(!t.body.querySelector(".rc-modal--device-info"), "点击完成应关闭弹窗");

  // 本机行按回车也只开弹窗不跳 P1
  localRow.dispatchEvent({ type: "keydown", key: "Enter" });
  assert(!t.byId.get("page-p1").classList.contains("is-active"), "本机行回车绝对不能跳转到 P1");
  assert(t.body.querySelector(".rc-modal--device-info"), "本机行回车应弹出设备信息弹窗");
  // ESC 关闭弹窗
  for (const fn of t.docListeners.keydown || []) {
    fn({ key: "Escape", preventDefault: () => {}, stopPropagation: () => {} });
  }
  assert(!t.body.querySelector(".rc-modal--device-info"), "ESC 应关闭设备信息弹窗");

  // 不可控 iOS 点击只开弹窗不跳 P1，且不得触发「未开启允许远程控制」误导提示；rcDisabled 电脑保留提示
  {
    const toastBefore = t.toasts.length;
    iosRow.click();
    assert(!t.byId.get("page-p1").classList.contains("is-active"), "不可控 iOS 不得跳 P1");
    const newToasts = t.toasts.slice(toastBefore);
    assert(
      !newToasts.some((msg) => msg.includes("未开启允许远程控制")),
      "点击不可控移动端设备不得弹出「未开启允许远程控制」误导 toast"
    );
    const mEl = t.body.querySelector(".rc-modal--device-info");
    assert(mEl, "iOS 点击应打开设备信息弹窗");
    mEl.querySelector(".rc-device-info__done-btn").click();
  }
  {
    const toastBefore = t.toasts.length;
    rcOffRow.click();
    assert(!t.byId.get("page-p1").classList.contains("is-active"), "不可控电脑不得跳 P1");
    assert(
      t.toasts.slice(toastBefore).some((msg) => msg.includes("未开启允许远程控制")),
      "点击未开启远控电脑应提示开启远程控制"
    );
    const mEl = t.body.querySelector(".rc-modal--device-info");
    assert(mEl, "不可控电脑点击应打开设备信息弹窗");
    mEl.querySelector(".rc-device-info__done-btn").click();
  }

  // 右键 allowRemoteControl=true 的 Android 出现「连接桌面」等控制项但不出现「检查并更新此设备」；iOS 右键无远控项
  iosRow.dispatchEvent({ type: "contextmenu", clientX: 20, clientY: 30 });
  const iosMenu = t.body.querySelector(".rc-ctx-menu");
  assert(iosMenu, "右键 iOS 应弹出上下文菜单");
  assert.deepStrictEqual(
    iosMenu.querySelectorAll(".rc-ctx-menu__item").map((i) => i.textContent),
    ["复制设备码", "修改备注", "移除设备"],
    "不可控移动设备右键菜单不得出现远控类菜单项"
  );
  androidRow.dispatchEvent({ type: "contextmenu", clientX: 20, clientY: 30 });
  const androidMenu = t.body.querySelector(".rc-ctx-menu");
  assert(androidMenu, "右键可控 Android 应弹出上下文菜单");
  const androidMenuItems = androidMenu.querySelectorAll(".rc-ctx-menu__item").map((i) => i.textContent);
  assert(androidMenuItems.includes("连接桌面"), "可控 Android 右键菜单应包含「连接桌面」");
  assert(!androidMenuItems.includes("检查并更新此设备"), "Android 右键菜单不得包含桌面端「检查并更新此设备」");
  winRow.dispatchEvent({ type: "contextmenu", clientX: 20, clientY: 30 });
  const winMenu = t.body.querySelector(".rc-ctx-menu");
  const winMenuItems = winMenu.querySelectorAll(".rc-ctx-menu__item").map((i) => i.textContent);
  assert(winMenuItems.includes("连接桌面") && winMenuItems.includes("远程终端"), "可控电脑右键菜单应保留远控项");
  for (const fn of t.docListeners.click || []) {
    fn({ target: t.body });
  }

  // 可控 Android 点击整行进入 P1，且点击 P1 卡片可发起 open_session
  androidRow.click();
  assert(t.byId.get("page-p1").classList.contains("is-active"), "点击可控 Android 行应进入 P1 控制页");
  assert.strictEqual(t.byId.get("p1PreviewName").textContent, "Android 测试机");
  t.byId.get("p1Card").click();
  for (let i = 0; i < 4; i++) await Promise.resolve();
  assert(
    t.invoked.some((x) => x.cmd === "open_session" && x.args && x.args.cfg && x.args.cfg.target === "999111222"),
    "在 P1 点击可控 Android 预览卡应调用 open_session 发起远控"
  );

  // device://status-changed 动态关闭/开启 Android allow_remote_control
  const toastBeforeToggle = t.toasts.length;
  t.eventHandlers["device://status-changed"]({
    payload: { device_id: "999111222", online: true, allow_remote_control: false },
  });
  assert(
    t.toasts.slice(toastBeforeToggle).some((msg) => msg.includes("已关闭允许远程控制")),
    "在 P1 查看 Android 时若对方关闭允许被远控，应弹出提示并切离"
  );
  assert.deepStrictEqual(
    t.byId.get("sidebarDevices").querySelectorAll(".sidebar__row").map((r) => r.textContent),
    ["WIN-OFFICE", "全部设备"],
    "Android 关闭允许被远控后应从侧栏移除"
  );
  allBtn.click();
  const androidAfterOff = findRowByText(t.byId.get("p3Groups"), "Android 测试机");
  assert.strictEqual(androidAfterOff.querySelectorAll(".p3__enter-btn").length, 0, "关闭远控后 Android 行不应显示 >");
  assert.strictEqual(androidAfterOff.querySelectorAll(".p3__rc-off-pill").length, 0, "移动端关闭远控仍不显示桌面警告徽标");

  t.eventHandlers["device://status-changed"]({
    payload: { device_id: "999111222", online: true, allow_remote_control: true },
  });
  assert.deepStrictEqual(
    t.byId.get("sidebarDevices").querySelectorAll(".sidebar__row").map((r) => r.textContent),
    ["WIN-OFFICE", "Android 测试机", "全部设备"],
    "Android 重新开启允许被远控后应自动回到侧栏"
  );
  const androidAfterOn = findRowByText(t.byId.get("p3Groups"), "Android 测试机");
  assert.strictEqual(androidAfterOn.querySelectorAll(".p3__enter-btn").length, 1, "重新开启后 Android 行应恢复 >");

  // 非本机可控电脑行：显示 (i) + >，点 (i) 只弹信息且带「移除设备」和缺失字段 '—' 回退
  assert.strictEqual(winRow.querySelectorAll(".p3__info-btn").length, 1);
  assert.strictEqual(winRow.querySelectorAll(".p3__enter-btn").length, 1);
  winRow.querySelector(".p3__info-btn").click();
  assert(t.byId.get("page-p3").classList.contains("is-active"), "点击 (i) 不得跳转 P1");
  modal = t.body.querySelector(".rc-modal--device-info");
  assert(modal, "点击可控电脑 (i) 应打开设备信息弹窗");
  assert.strictEqual(modal.querySelectorAll(".rc-device-info__remove-btn").length, 1, "非本机弹窗应有移除设备按钮");
  const vals = modal.querySelectorAll(".rc-device-info__val").map((v) => v.textContent);
  // 顺序：名称, 处理器, 网卡, 总内存, 系统版本, 显卡
  assert.deepStrictEqual(vals, ["WIN-OFFICE", "AMD Ryzen 9 7950X", "—", "—", "Windows 11", "—"]);

  // 弹窗内点击「重命名」触发重命名弹窗并提交 IPC
  modal.querySelector(".rc-device-info__rename-btn").click();
  const renameInput = t.body.querySelector(".rc-modal__input");
  assert(renameInput, "点击重命名应弹出修改设备备注框");
  renameInput.value = "新名字";
  const saveBtn = t.body.querySelector(".rc-modal__actions").querySelectorAll("button")[1];
  saveBtn.click();
  for (let i = 0; i < 4; i++) await Promise.resolve();
  assert(t.invoked.some((x) => x.cmd === "rename_my_device" && x.args.alias === "新名字"));

  // 点击可控电脑整行或 > 进入 P1
  winRow.click();
  assert(t.byId.get("page-p1").classList.contains("is-active"), "点击非本机可控电脑应进入 P1 控制详情页");

  // 2) 非 Tauri 浏览器预览模式（MOCK）回归测试
  const mHar = makeHarness({ isTauri: false });
  const mockAllBtn = mHar.byId.get("sidebarDevices").querySelectorAll(".sidebar__row").find((r) => r.textContent.includes("全部设备"));
  mockAllBtn.click();
  const mockGroups = mHar.byId.get("p3Groups");
  assert.deepStrictEqual(mockGroups.querySelectorAll(".p3__group-title").map((e) => e.textContent), ["电脑", "手机/平板"]);
  assert.deepStrictEqual(mockGroups.querySelectorAll(".p3__group-count").map((e) => e.textContent), ["4", "4"]);
  const mockLocal = findRowByText(mockGroups, "Y的 MacBook Pro");
  assert.strictEqual(mockLocal.querySelectorAll(".p3__enter-btn").length, 0, "MOCK 本机行绝不显示 >");
  mockLocal.click();
  assert(mHar.byId.get("page-p3").classList.contains("is-active"), "MOCK 本机行点击不得跳离 P3");
  const mockModal = mHar.body.querySelector(".rc-modal--device-info");
  assert(mockModal && mockModal.textContent.includes("16384 MB"), "MOCK 本机信息弹窗应正常展示");
  mockModal.querySelector(".rc-device-info__done-btn").click();

  const mockAce = findRowByText(mockGroups, "一加 Ace Pro");
  assert.strictEqual(mockAce.querySelectorAll(".p3__enter-btn").length, 0, "MOCK 手机行绝不显示 >");
  mockAce.click();
  const aceModal = mHar.body.querySelector(".rc-modal--device-info");
  assert(aceModal, "MOCK 手机行点击应打开弹窗");
  const aceVals = aceModal.querySelectorAll(".rc-device-info__val").map((v) => v.textContent);
  assert.deepStrictEqual(aceVals, ["一加 Ace Pro 全网通版", "—", "—", "—", "—", "—"]);
  aceModal.querySelector(".rc-device-info__done-btn").click();

  const mockWin = findRowByText(mockGroups, "DESKTOP-Q5Q8E8R");
  assert.strictEqual(mockWin.querySelectorAll(".p3__enter-btn").length, 1);
  mockWin.click();
  assert(mHar.byId.get("page-p1").classList.contains("is-active"), "MOCK 非本机可控电脑点击应进入 P1");

  // 3) 仅含本机 + allowRemoteControl=false 的 iOS 设备时：即使初始路由为 #p1，也不得选中 iOS 或进入 P1
  const onlyMobileHar = makeHarness({
    isTauri: true,
    hash: "#p1",
    myDevices: [tauriDevices[0], tauriDevices[3]],
  });
  for (let i = 0; i < 6; i++) await Promise.resolve();
  assert(
    !onlyMobileHar.byId.get("page-p1").classList.contains("is-active"),
    "仅含本机与不可控 iOS 设备时绝对不能停留在 P1"
  );
  assert(
    onlyMobileHar.byId.get("page-p3").classList.contains("is-active"),
    "仅含本机与不可控 iOS 设备时应回落至 P3 全部设备页"
  );
  assert.deepStrictEqual(
    onlyMobileHar.byId.get("sidebarDevices").querySelectorAll(".sidebar__row").map((r) => r.textContent),
    ["全部设备"],
    "仅含本机与不可控 iOS 设备时侧栏不得渲染该 iOS 设备"
  );
  onlyMobileHar.byId.get("p1Card").click();
  assert(
    !onlyMobileHar.invoked.some((x) => x.cmd === "open_session"),
    "仅含本机与不可控 iOS 设备时不得发起会话"
  );

  // 4) 仅含本机 + allowRemoteControl=true 的 Android 设备时：初始路由 #p1 应自动选中 Android 并停留在 P1
  const onlyAndroidHar = makeHarness({
    isTauri: true,
    hash: "#p1",
    myDevices: [tauriDevices[0], tauriDevices[4]],
  });
  for (let i = 0; i < 6; i++) await Promise.resolve();
  assert(onlyAndroidHar.byId.get("page-p1").classList.contains("is-active"), "可控 Android 应允许停留在 P1");
  assert.deepStrictEqual(
    onlyAndroidHar.byId.get("sidebarDevices").querySelectorAll(".sidebar__row").map((r) => r.textContent),
    ["Android 测试机", "全部设备"],
    "可控 Android 应出现在侧栏"
  );
}

run().catch((err) => {
  console.error(err);
  process.exit(1);
});
"###;

    let out = Command::new("node")
        .arg("-e")
        .arg(script)
        .env("RC_UI_DIR", &ui)
        .output()
        .expect("执行 node DOM 回归测试");

    assert!(
        out.status.success(),
        "all_devices Node DOM 回归测试失败:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
