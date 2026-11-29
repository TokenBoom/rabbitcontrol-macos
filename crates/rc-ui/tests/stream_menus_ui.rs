//! `#11` 分辨率默认采用被控端当前系统分辨率 + 分辨率/帧率二级「更多」收起菜单契约与 DOM 回归测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

fn read_session_scripts_in_html_order(ui: &std::path::Path, html: &str) -> Vec<(String, String)> {
    let mut scripts = Vec::new();
    let needle = "src=\"assets/js/session";
    let mut rest = html;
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

#[test]
fn stream_menus_html_css_js_contracts_hold() {
    let ui = ui_dir();
    let html = std::fs::read_to_string(ui.join("session.html")).expect("读取 session.html");
    let css =
        std::fs::read_to_string(ui.join("assets/css/pages/session.css")).expect("读取 session.css");
    let session_scripts = read_session_scripts_in_html_order(&ui, &html);
    let js = session_scripts
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    for id in [
        "id=\"quality-menu\"",
        "id=\"menu-fps-more\"",
        "id=\"menu-fps-more-check\"",
        "id=\"menu-fps-more-val\"",
        "id=\"fps-more-menu\"",
        "id=\"screen-main-res-list\"",
        "id=\"screen-res-list\"",
        "id=\"screen-more-menu\"",
    ] {
        assert!(html.contains(id), "session.html 缺少 {id}");
    }

    assert!(
        css.contains(".sn-submenu--fps-more"),
        "session.css 缺少 .sn-submenu--fps-more 样式"
    );
    assert!(
        js.contains("PRIMARY_RESOLUTION_LIMIT = 4")
            && js.contains("getAllFpsOptions")
            && js.contains("getMenuPresets"),
        "session.js 缺少外层 4 档分辨率收起或跨菜单帧率同步逻辑"
    );
}

#[test]
fn resolution_and_fps_more_menus_work_in_node_dom_harness() {
    let ui = ui_dir();
    let script = r#"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "session.html"), "utf8");
const sessionScriptPaths = [...html.matchAll(/<script\s+src="(assets\/js\/session(?:-[^"]+)?\.js)"/g)].map((m) => m[1]);
assert(
  sessionScriptPaths.length > 0 && sessionScriptPaths[sessionScriptPaths.length - 1] === "assets/js/session.js",
  "session.html 必须按序加载 session*.js 且以 assets/js/session.js 结尾"
);
const sessionScripts = sessionScriptPaths.map((rel) => ({
  rel,
  code: fs.readFileSync(path.join(uiDir, rel), "utf8"),
}));

// 1) 校验 #quality-menu 外层仅含 120/90/60/30，#fps-more-menu 含 380/240/144
const qMatch = html.match(/id="quality-menu"[\s\S]*?<\/section>/);
const fMatch = html.match(/id="fps-more-menu"[\s\S]*?<\/section>/);
assert(qMatch && fMatch, "Missing quality-menu or fps-more-menu");
const qFps = [...qMatch[0].matchAll(/data-group="fps"\s+data-value="(\d+)"/g)].map((m) => m[1]);
const fFps = [...fMatch[0].matchAll(/data-group="fps"\s+data-value="(\d+)"/g)].map((m) => m[1]);
assert.deepStrictEqual(qFps, ["120", "90", "60", "30"]);
assert.deepStrictEqual(fFps, ["380", "240", "144"]);

class MockEl {
  constructor(tag = "div") {
    this.tagName = tag.toUpperCase();
    this.attributes = {};
    this.children = [];
    this.parentNode = null;
    this.hidden = false;
    this.style = {};
    this.listeners = {};
    this._text = "";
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
  set textContent(v) { this._text = String(v); this.children = []; }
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
  closest(sel) {
    if (!sel.startsWith(".")) return null;
    const cls = sel.slice(1);
    let cur = this;
    while (cur) { if (cur.classList.contains(cls)) return cur; cur = cur.parentNode; }
    return null;
  }
  getBoundingClientRect() { return { left: 0, top: 0, right: 1280, bottom: 800, width: 1280, height: 800 }; }
  get offsetWidth() { return 220; }
  get offsetHeight() { return 200; }
  querySelectorAll(sel) {
    const out = [];
    const match = (el) => {
      if (sel === '.sn-submenu__item[data-group="fps"]') return el.classList.contains("sn-submenu__item") && el.getAttribute("data-group") === "fps";
      if (sel === ".sn-submenu__item[data-group]") return el.classList.contains("sn-submenu__item") && el.hasAttribute("data-group");
      if (sel === ".sn-submenu__item") return el.classList.contains("sn-submenu__item");
      if (sel === ".sn-check") return el.classList.contains("sn-check");
      if (sel === ".sn-menu__item") return el.classList.contains("sn-menu__item");
      if (sel === ".sn-submenu__block") return el.classList.contains("sn-submenu__block");
      if (/^[a-zA-Z0-9-]+$/.test(sel)) return el.tagName === sel.toUpperCase();
      return false;
    };
    const walk = (n) => { for (const c of n.children) { if (match(c)) out.push(c); walk(c); } };
    walk(this);
    return out;
  }
  querySelector(sel) { return this.querySelectorAll(sel)[0] || null; }
}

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
qualityEl.appendChild(reg(null, "div", "sn-submenu__block"));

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

const menuEl = reg("control-menu", "section", "sn-popover sn-menu");
menuEl.hidden = true;
const qualityItem = reg("menu-quality", "button", "sn-menu__item", { "data-submenu": "quality" });
menuEl.appendChild(qualityItem);
const ctrlBtn = reg("btn-control-center", "button", "sn-bar__ctrl");

[winEl, stageEl, toastEl, hudEl, screenMainResList, screenResList, screenMoreEl, qualityEl, fpsMoreEl, menuEl, ctrlBtn].forEach((e) => root.appendChild(e));

let sessionUpdateCb = null;
const sentCommands = [];
const docListeners = {};
const sandbox = {
  window: {
    location: { search: "", hash: "" },
    addEventListener: () => {},
    getComputedStyle: () => ({ lineHeight: "20px" }),
    setTimeout,
    clearTimeout,
    setInterval: () => 1,
    clearInterval: () => {},
    RCBridge: {
      isTauri: true,
      onSessionUpdate: (cb) => { sessionUpdateCb = cb; return Promise.resolve(); },
      sessionSnapshot: () => Promise.resolve(null),
      getAppPrefs: () => Promise.resolve({ resolutionWidth: 1280, resolutionHeight: 720, fps: 60 }),
      sessionCommand: (cmd) => { sentCommands.push(cmd); return Promise.resolve(); },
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
    addEventListener: (t, fn) => (docListeners[t] ||= []).push(fn),
  },
  URLSearchParams,
  console,
};
sandbox.window.window = sandbox.window;
const vmCtx = vm.createContext(sandbox);
for (const s of sessionScripts) {
  vm.runInContext(s.code, vmCtx, { filename: s.rel });
}

(async () => {
  await new Promise((r) => setTimeout(r, 20));
  // 2) 历史 prefs.resolutionWidth=1280x720 绝不可自动下发覆盖被控端
  assert.strictEqual(sentCommands.filter((c) => c.type === "set_stream_params").length, 0);

  // 3) 即使被控端当前分辨率为未列在 presets 中的非标准缩放值 (1620x1050)，也必须作为首项保留并勾选
  sessionUpdateCb({
    kind: "display_config",
    data: {
      width: 1620,
      height: 1050,
      fps: 60,
      native_width: 1620,
      native_height: 1050,
      max_fps: 120,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      presets: [
        { width: 3024, height: 1964, label: "3024 × 1964", is_native: false, is_hidpi: false },
        { width: 2560, height: 1600, label: "2560 × 1600", is_native: false, is_hidpi: false },
        { width: 1920, height: 1200, label: "1920 × 1200", is_native: false, is_hidpi: false },
        { width: 1512, height: 982, label: "1512 × 982 (HiDPI)", is_native: false, is_hidpi: true },
        { width: 1280, height: 800, label: "1280 × 800", is_native: false, is_hidpi: false },
      ],
    },
  });
  assert.strictEqual(screenMainResList.children.length, 5);
  assert(screenMainResList.children[0].textContent.includes("1620 × 1050"));
  assert.strictEqual(screenMainResList.children[0].getAttribute("aria-checked"), "true");
  assert(screenMainResList.children[4].textContent.includes("更多"));

  // 4) 16:9 6 档预设外层只放 4 项（原生 + 常用标准档），其余进「更多」
  sessionUpdateCb({
    kind: "display_config",
    data: {
      width: 1920,
      height: 1080,
      fps: 60,
      native_width: 1920,
      native_height: 1080,
      max_fps: 240,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      presets: [
        { width: 3840, height: 2160, label: "3840 × 2160", is_native: false, is_hidpi: false },
        { width: 2560, height: 1440, label: "2560 × 1440", is_native: false, is_hidpi: false },
        { width: 1920, height: 1080, label: "1920 × 1080", is_native: true, is_hidpi: false },
        { width: 1600, height: 900, label: "1600 × 900", is_native: false, is_hidpi: false },
        { width: 1280, height: 720, label: "1280 × 720", is_native: false, is_hidpi: false },
        { width: 960, height: 540, label: "960 × 540", is_native: false, is_hidpi: false },
      ],
    },
  });
  assert.strictEqual(screenMainResList.children.length, 5);
  assert.strictEqual(screenResList.children.length, 5);
  assert(screenMainResList.children[0].textContent.includes("1920 × 1080"));
  assert(screenMainResList.children[1].textContent.includes("3840 × 2160"));
  assert(screenMainResList.children[2].textContent.includes("2560 × 1440"));
  assert(screenMainResList.children[3].textContent.includes("1280 × 720"));

  // 点「更多」中 1600x900 后，外层「更多」显示勾选与 1600×900 提示
  screenMainResList.children[4].dispatchEvent({ type: "click" });
  assert.strictEqual(screenMoreResList.children.length, 2);
  screenMoreResList.children[0].dispatchEvent({ type: "click" });
  assert.strictEqual(screenMainResList.children[4].querySelector(".sn-check").hidden, false);
  assert(screenMainResList.children[4].textContent.includes("1600×900"));

  // 5) 帧率二级「更多帧率」与 ESC 层级关闭
  ctrlBtn.dispatchEvent({ type: "click" });
  qualityItem.dispatchEvent({ type: "click" });
  toastEl.textContent = "";
  menuFpsMore.dispatchEvent({ type: "click" });
  assert.strictEqual(fpsMoreEl.hidden, false);
  assert(!toastEl.textContent.includes("下次连接"));

  const btn144 = fpsMoreEl.querySelectorAll('.sn-submenu__item[data-group="fps"]')[2];
  btn144.dispatchEvent({ type: "click" });
  assert.strictEqual(btn144.getAttribute("aria-checked"), "true");
  assert.strictEqual(menuFpsMoreCheck.hidden, false);
  assert.strictEqual(menuFpsMoreVal.textContent, "144 帧");

  for (const fn of docListeners.keydown || []) fn({ key: "Escape", preventDefault: () => {} });
  assert.strictEqual(fpsMoreEl.hidden, true);
  assert.strictEqual(qualityEl.hidden, false);
  for (const fn of docListeners.keydown || []) fn({ key: "Escape", preventDefault: () => {} });
  assert.strictEqual(qualityEl.hidden, true);
  assert.strictEqual(menuEl.hidden, false);
  for (const fn of docListeners.keydown || []) fn({ key: "Escape", preventDefault: () => {} });
  assert.strictEqual(menuEl.hidden, true);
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
        "Node DOM 行为测试失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn hidpi_display_matching_auto_bitrate_and_fps_switch_work_in_node_dom_harness() {
    let ui = ui_dir();
    let script = r#"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "session.html"), "utf8");
const sessionScriptPaths = [...html.matchAll(/<script\s+src="(assets\/js\/session(?:-[^"]+)?\.js)"/g)].map((m) => m[1]);
assert(
  sessionScriptPaths.length > 0 && sessionScriptPaths[sessionScriptPaths.length - 1] === "assets/js/session.js",
  "session.html 必须按序加载 session*.js 且以 assets/js/session.js 结尾"
);
const sessionScripts = sessionScriptPaths.map((rel) => ({
  rel,
  code: fs.readFileSync(path.join(uiDir, rel), "utf8"),
}));

// 1) session.html 默认勾选 auto，14m 为未勾选
const autoBtnMatch = html.match(/<button[^>]*data-group="bitrate"\s+data-value="auto"[^>]*>[\s\S]*?<\/button>/);
const m14BtnMatch = html.match(/<button[^>]*data-group="bitrate"\s+data-value="14m"[^>]*>[\s\S]*?<\/button>/);
assert(autoBtnMatch && m14BtnMatch, "Missing auto or 14m bitrate option");
assert(autoBtnMatch[0].includes('aria-checked="true"'), "auto should default to aria-checked=true");
assert(!autoBtnMatch[0].includes('<span class="sn-check" hidden>'), "auto check should not be hidden");
assert(m14BtnMatch[0].includes('aria-checked="false"'), "14m should default to aria-checked=false");
assert(m14BtnMatch[0].includes('<span class="sn-check" hidden>'), "14m check should be hidden");

class MockEl {
  constructor(tag = "div") {
    this.tagName = tag.toUpperCase();
    this.attributes = {};
    this.children = [];
    this.parentNode = null;
    this.hidden = false;
    this.style = {};
    this.listeners = {};
    this._text = "";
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
  set textContent(v) { this._text = String(v); this.children = []; }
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
  closest(sel) {
    if (!sel.startsWith(".")) return null;
    const cls = sel.slice(1);
    let cur = this;
    while (cur) { if (cur.classList.contains(cls)) return cur; cur = cur.parentNode; }
    return null;
  }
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
      if (sel === ".sn-menu__item") return el.classList.contains("sn-menu__item");
      if (sel === ".sn-submenu__block") return el.classList.contains("sn-submenu__block");
      if (/^[a-zA-Z0-9-]+$/.test(sel)) return el.tagName === sel.toUpperCase();
      return false;
    };
    const walk = (n) => { for (const c of n.children) { if (match(c)) out.push(c); walk(c); } };
    walk(this);
    return out;
  }
  querySelector(sel) { return this.querySelectorAll(sel)[0] || null; }
}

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
for (const brVal of ["auto", "150m", "100m", "60m", "30m", "14m", "8m"]) {
  const b = reg(null, "button", "sn-submenu__item", {
    "data-group": "bitrate",
    "data-value": brVal,
    "aria-checked": brVal === "auto" ? "true" : "false",
  });
  const ck = reg(null, "span", "sn-check");
  ck.hidden = brVal !== "auto";
  b.appendChild(ck);
  qualityEl.appendChild(b);
}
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
const sandbox = {
  window: {
    location: { search: "", hash: "" },
    addEventListener: () => {},
    getComputedStyle: () => ({ lineHeight: "20px" }),
    setTimeout,
    clearTimeout,
    setInterval: () => 1,
    clearInterval: () => {},
    RCBridge: {
      isTauri: true,
      onSessionUpdate: (cb) => { sessionUpdateCb = cb; return Promise.resolve(); },
      sessionSnapshot: () => Promise.resolve(null),
      getAppPrefs: () => Promise.resolve({ bitratePreset: "auto", bitrateBps: 14000000, fps: 60 }),
      saveStreamPrefs: (patch) => { savedPrefs.push(patch); return Promise.resolve({}); },
      sessionCommand: (cmd) => { sentCommands.push(cmd); return Promise.resolve(); },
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

(async () => {
  await new Promise((r) => setTimeout(r, 20));

  // 2) HiDPI 物理流 3024x1964@60，OS 显示模式 1512x982 (HiDPI)
  //    高亮 1512x982 (HiDPI)，不注入第 5 项；同时存在同宽高非 HiDPI 项时只勾选 HiDPI 项
  //    并自动下发 auto 推荐码率 16 Mbps，且无误告警（fps < 90 始终 optimal）
  sessionUpdateCb({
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
      presets: [
        { width: 3024, height: 1964, label: "3024 × 1964", is_native: false, is_hidpi: false },
        { width: 1920, height: 1200, label: "1920 × 1200", is_native: false, is_hidpi: false },
        { width: 1512, height: 982, label: "1512 × 982 (HiDPI)", is_native: true, is_hidpi: true },
        { width: 1512, height: 982, label: "1512 × 982", is_native: false, is_hidpi: false },
      ],
    },
  });
  assert.strictEqual(screenMainResList.children.length, 4, "must not inject 5th unlisted item");
  const checkedItems = screenMainResList.children.filter((el) => el.getAttribute("aria-checked") === "true");
  assert.strictEqual(checkedItems.length, 1);
  assert(checkedItems[0].textContent.includes("1512 × 982 (HiDPI)"));
  assert.strictEqual(qualityAdvisoryHintEl.hidden, true, "3024x1964@60 HEVC should be optimal");
  assert.strictEqual(
    hudEl.children[7].textContent,
    "1512×982 HiDPI (3024x1964) · HEVC",
    "HiDPI 流应同步展示逻辑显示模式与物理编码分辨率"
  );

  const bitratesAfter60 = sentCommands.filter((c) => c.type === "set_bitrate");
  assert.strictEqual(bitratesAfter60.length, 1);
  assert.strictEqual(bitratesAfter60[0].bps, 16000000);

  // 3) 3024x1964@90 HEVC (534.5M px/s <= 750M px/s 预算) 判定 optimal 且 auto 码率 24 Mbps
  sessionUpdateCb({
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
      presets: [
        { width: 3024, height: 1964, label: "3024 × 1964", is_native: false, is_hidpi: false },
        { width: 1512, height: 982, label: "1512 × 982 (HiDPI)", is_native: true, is_hidpi: true },
      ],
    },
  });
  assert.strictEqual(
    qualityAdvisoryHintEl.hidden,
    true,
    "3024x1964@90 HEVC is within 750M px/s budget and should be optimal"
  );
  const bitratesAfter90 = sentCommands.filter((c) => c.type === "set_bitrate");
  assert.strictEqual(bitratesAfter90[bitratesAfter90.length - 1].bps, 24000000);

  // 4) 切帧率至 120fps 时必须发送 width:0, height:0, fps:120（不可传 3024x1964）
  const fps120Btn = qualityEl.querySelectorAll('.sn-submenu__item[data-group="fps"]')[0];
  fps120Btn.dispatchEvent({ type: "click" });
  const streamParamsAfterFps = sentCommands.filter((c) => c.type === "set_stream_params");
  assert.strictEqual(streamParamsAfterFps.length, 1);
  assert.strictEqual(streamParamsAfterFps[0].type, "set_stream_params");
  assert.strictEqual(streamParamsAfterFps[0].width, 0);
  assert.strictEqual(streamParamsAfterFps[0].height, 0);
  assert.strictEqual(streamParamsAfterFps[0].fps, 120);

  // 5) 14" MBP 原生 1:1 3024x1964@120 HEVC (712.7M px/s <= 750M px/s) 回传：判定 optimal，且新发 auto 码率上限 36 Mbps
  const bitrateCountBefore120 = sentCommands.filter((c) => c.type === "set_bitrate").length;
  sessionUpdateCb({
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
      presets: [
        { width: 1512, height: 982, label: "1512 × 982 (HiDPI)", is_native: true, is_hidpi: true },
        { width: 1920, height: 1200, label: "1920 × 1200", is_native: false, is_hidpi: false },
      ],
    },
  });
  assert.strictEqual(qualityAdvisoryHintEl.hidden, true, "3024x1964@120 HEVC should be optimal");
  assert.strictEqual(
    hudEl.children[7].textContent,
    "1512×982 HiDPI (3024x1964) · HEVC",
    "120Hz 原生 HiDPI 直出 3024x1964 时 HUD 应保持显示 1512×982 HiDPI (3024x1964)"
  );
  const bitratesAfter120 = sentCommands.filter((c) => c.type === "set_bitrate");
  assert.strictEqual(bitratesAfter120.length, bitrateCountBefore120 + 1, "120Hz 回传必须全新下发 36M 上限");
  assert.strictEqual(bitratesAfter120[bitratesAfter120.length - 1].bps, 36000000);

  // 5b) 3840x2160@120 HEVC (995.3M px/s > 750M px/s 预算) 应展示高刷超预算告警
  sessionUpdateCb({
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
      presets: [
        { width: 1920, height: 1080, label: "1920 × 1080 (HiDPI)", is_native: true, is_hidpi: true },
        { width: 2560, height: 1440, label: "2560 × 1440", is_native: false, is_hidpi: false },
      ],
    },
  });
  assert.strictEqual(
    qualityAdvisoryHintEl.hidden,
    false,
    "3840x2160@120 HEVC exceeds 750M px/s budget and must show over-budget advisory"
  );

  // 回到 14" MBP 3024x1964@120 后再测 HUD 与 Toast 展示
  sessionUpdateCb({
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
      presets: [
        { width: 1512, height: 982, label: "1512 × 982 (HiDPI)", is_native: true, is_hidpi: true },
        { width: 1920, height: 1200, label: "1920 × 1200", is_native: false, is_hidpi: false },
      ],
    },
  });
  sessionUpdateCb({
    kind: "hud",
    data: {
      elapsed: "00:00:05",
      transport: "UDP LAN",
      fps: 120,
      bitrate_kbps: 5800,
      rtt_ms: 1.2,
      frame_ms: 8.3,
      loss_pct: 0,
      resolution: "3024x1964",
      display_width: 1512,
      display_height: 982,
      display_hidpi: true,
      resolution_label: "1512×982 HiDPI (3024x1964)",
    },
  });
  assert.strictEqual(hudEl.children[7].textContent, "1512×982 HiDPI (3024x1964) · HEVC");
  // 旧版仅含 resolution 的 HudPayload 在 DisplayConfig 已到达时仍保留 HiDPI 双分辨率展示
  sessionUpdateCb({
    kind: "hud",
    data: {
      elapsed: "00:00:06",
      transport: "UDP LAN",
      fps: 120,
      bitrate_kbps: 5800,
      resolution: "3024x1964",
    },
  });
  assert.strictEqual(hudEl.children[7].textContent, "1512×982 HiDPI (3024x1964) · HEVC");

  // 6) 主动切分辨率至 1512x982 后收到 HiDPI 物理直出 DisplayConfig，应弹出双尺寸确认 Toast
  toastEl.textContent = "";
  const hidpiResBtn = screenMainResList.children.find((el) => el.textContent.includes("1512 × 982 (HiDPI)"));
  assert(hidpiResBtn, "1512x982 HiDPI button must exist");
  hidpiResBtn.dispatchEvent({ type: "click" });
  sessionUpdateCb({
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
      presets: [
        { width: 1512, height: 982, label: "1512 × 982 (HiDPI)", is_native: true, is_hidpi: true },
        { width: 1920, height: 1200, label: "1920 × 1200", is_native: false, is_hidpi: false },
      ],
    },
  });
  assert.strictEqual(toastEl.textContent, "当前分辨率：1512×982（物理输出 3024×1964）");

  // 7) 切到固定档 14m 后再切回 auto，应即时按当前流尺寸计算并保存 bitrateBps=36000000
  const brOpts = qualityEl.querySelectorAll('.sn-submenu__item[data-group="bitrate"]');
  const autoBrOpt = brOpts.find((el) => el.getAttribute("data-value") === "auto");
  const m14BrOpt = brOpts.find((el) => el.getAttribute("data-value") === "14m");
  m14BrOpt.dispatchEvent({ type: "click" });
  assert.strictEqual(sentCommands[sentCommands.length - 1].bps, 14000000);
  autoBrOpt.dispatchEvent({ type: "click" });
  const lastSavedPref = savedPrefs[savedPrefs.length - 1];
  assert.strictEqual(lastSavedPref.bitratePreset, "auto");
  assert.strictEqual(lastSavedPref.bitrateBps, 36000000);
  assert.strictEqual(sentCommands[sentCommands.length - 1].bps, 36000000);

  // 8) 非 HiDPI 或逻辑尺寸与流像素一致时保持简洁单分辨率，不重复拼接
  sessionUpdateCb({
    kind: "display_config",
    data: {
      width: 1920,
      height: 1200,
      display_width: 1920,
      display_height: 1200,
      display_hidpi: false,
      fps: 60,
      native_width: 1512,
      native_height: 982,
      max_fps: 120,
      codec: "hevc",
      supported_codecs: ["hevc", "h264"],
      client_supports_hevc: true,
      presets: [
        { width: 1920, height: 1200, label: "1920 × 1200", is_native: false, is_hidpi: false },
      ],
    },
  });
  assert.strictEqual(hudEl.children[7].textContent, "1920x1200 · HEVC");
  sessionUpdateCb({
    kind: "hud",
    data: {
      elapsed: "00:00:07",
      transport: "UDP LAN",
      fps: 60,
      bitrate_kbps: 20000,
      resolution: "1920x1200",
      display_width: 0,
      display_height: 0,
      display_hidpi: false,
      resolution_label: "1920x1200",
    },
  });
  assert.strictEqual(hudEl.children[7].textContent, "1920x1200 · HEVC");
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
        "Node HiDPI/AutoBitrate DOM 行为测试失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
