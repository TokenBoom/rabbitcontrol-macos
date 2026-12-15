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

fn read_settings_scripts_in_html_order(ui: &std::path::Path, html: &str) -> Vec<(String, String)> {
    let mut scripts = Vec::new();
    let needle = "src=\"assets/js/settings";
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
        "settings.html 必须至少加载一个 assets/js/settings*.js 脚本"
    );
    assert_eq!(
        scripts.last().map(|(p, _)| p.as_str()),
        Some("assets/js/settings.js"),
        "settings.html 中 assets/js/settings.js 必须作为最后一个设置脚本加载"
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
        "id=\"fps-options-list\"",
        "id=\"codec-pref-seg\"",
        "id=\"codec-pref-hint\"",
        "id=\"screen-main-res-list\"",
        "id=\"screen-res-list\"",
        "id=\"screen-more-menu\"",
        "id=\"opt-still-refinement\"",
        "id=\"still-refinement-status\"",
        "data-value=\"4m\"",
    ] {
        assert!(html.contains(id), "session.html 缺少 {id}");
    }
    assert!(
        !html.contains("id=\"fps-more-menu\"") && !html.contains("id=\"menu-fps-more\""),
        "session.html 不得残留三级 #fps-more-menu 或 #menu-fps-more"
    );
    assert!(html.contains("流畅 4M"), "session.html 缺少 流畅 4M 文案");
    assert!(
        html.contains("静止画面无损文字锐化"),
        "session.html 缺少 静止画面无损文字锐化 开关"
    );
    assert!(
        css.contains(".sn-stage.is-cursor-hidden"),
        "session.css 缺少 .sn-stage.is-cursor-hidden 样式"
    );
    let settings_html =
        std::fs::read_to_string(ui.join("settings.html")).expect("读取 settings.html");
    let settings_scripts = read_settings_scripts_in_html_order(&ui, &settings_html);
    let settings_js = settings_scripts
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !settings_html.contains("opt-drag-send")
            && !settings_html.contains("rc.settings.v1")
            && !settings_js.contains("opt-drag-send")
            && !settings_js.contains("rc.settings.v1"),
        "settings.html / settings*.js 不得残留伪开关 opt-drag-send 或 rc.settings.v1 localStorage"
    );
    assert!(
        !settings_html.contains(".innerHTML")
            && !settings_html.contains(".insertAdjacentHTML")
            && !settings_js.contains(".innerHTML")
            && !settings_js.contains(".insertAdjacentHTML"),
        "settings.html / settings*.js 严禁使用 .innerHTML / .insertAdjacentHTML"
    );
    assert!(
        settings_html.contains("id=\"opt-still-refinement\"")
            && settings_html.contains("静止画面无损文字锐化")
            && settings_js.contains("stillRefinementEnabled"),
        "settings.html / settings*.js 缺少静止画面无损文字锐化开关与保存接线"
    );
    assert!(
        settings_html.contains("id=\"opt-codec-pref-seg\"")
            && settings_js.contains("saveCodecSelectionPref")
            && settings_html.contains("id=\"opt-conn-mode-seg\"")
            && settings_js.contains("saveConnectionMode"),
        "settings.html / settings*.js 缺少默认画质模式或默认连接模式三段切换与保存接线"
    );
    let overlay_js =
        std::fs::read_to_string(ui.join("assets/js/overlay.js")).expect("读取 overlay.js");
    assert!(
        !overlay_js.contains("data-rc-power") && !overlay_js.contains("openConfirm"),
        "overlay.js 不得残留伪重启/关机开关"
    );

    assert!(
        !css.contains(".sn-submenu--fps-more"),
        "session.css 应已清理不再使用的 .sn-submenu--fps-more 样式"
    );
    assert!(
        js.contains("PRIMARY_RESOLUTION_LIMIT = 4")
            && js.contains("buildFpsOptions")
            && js.contains("renderFpsMenuOptions")
            && js.contains("getMenuPresets"),
        "session.js 缺少外层 4 档分辨率收起或单层动态帧率渲染逻辑"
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

// 1) 校验 #quality-menu 使用单层动态容器 #fps-options-list，已移除 #fps-more-menu 与静态帧率按钮
const qMatch = html.match(/id="quality-menu"[\s\S]*?<\/section>/);
assert(qMatch, "Missing quality-menu");
assert(qMatch[0].includes('id="fps-options-list"'), "quality-menu must contain #fps-options-list");
assert(!html.includes('id="fps-more-menu"'), "fps-more-menu must be removed");
assert.strictEqual([...qMatch[0].matchAll(/data-group="fps"/g)].length, 0, "static fps buttons must be removed");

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
    let cur = this;
    while (cur) {
      for (const fn of cur.listeners[ev.type] || []) fn(ev);
      cur = cur.parentNode;
    }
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
      if (sel === ".sn-submenu__item, .sn-submenu__block") return el.classList.contains("sn-submenu__item") || el.classList.contains("sn-submenu__block");
      if (sel === ".sn-submenu__item") return el.classList.contains("sn-submenu__item");
      if (sel === ".sn-check") return el.classList.contains("sn-check");
      if (sel === ".sn-res-badge") return el.classList.contains("sn-res-badge");
      if (sel === "[data-codec-pref]") return el.hasAttribute("data-codec-pref");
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
for (let i = 0; i < 9; i++) {
  const s = new MockEl("span");
  if (i === 8) s.hidden = true;
  hudEl.appendChild(s);
}
const screenMainResList = reg("screen-main-res-list");
const screenResList = reg("screen-res-list");
const screenMoreEl = reg("screen-more-menu", "section", "sn-popover sn-submenu sn-submenu--res sn-submenu--nested");
screenMoreEl.hidden = true;
const screenMoreResList = reg("screen-more-res-list");
screenMoreEl.appendChild(screenMoreResList);

const qualityEl = reg("quality-menu", "section", "sn-popover sn-submenu");
qualityEl.hidden = true;
const fpsOptionsListEl = reg("fps-options-list", "div", "sn-fps-list");
qualityEl.appendChild(fpsOptionsListEl);
const codecPrefBlock = reg(null, "div", "sn-submenu__block");
const codecPrefSegEl = reg("codec-pref-seg", "div", "sn-seg", { role: "radiogroup" });
for (const [prefVal, label] of [["auto", "自动均衡"], ["office_clear", "办公清晰"], ["ultra_low_latency", "游戏模式"]]) {
  const b = reg(null, "button", prefVal === "auto" ? "sn-seg__btn is-active" : "sn-seg__btn", {
    role: "radio",
    "aria-checked": prefVal === "auto" ? "true" : "false",
    "data-codec-pref": prefVal,
  });
  b.textContent = label;
  codecPrefSegEl.appendChild(b);
}
const codecPrefHintEl = reg("codec-pref-hint", "p", "sn-submenu__hint");
codecPrefBlock.appendChild(codecPrefSegEl);
codecPrefBlock.appendChild(codecPrefHintEl);
qualityEl.appendChild(codecPrefBlock);

const stillRefinementBtn = reg("opt-still-refinement", "button", "sn-submenu__item", { "aria-checked": "true" });
stillRefinementBtn.appendChild(reg(null, "span", "sn-check"));
const stillRefinementStatusEl = reg("still-refinement-status", "span", "sn-menu__shortcut");
stillRefinementStatusEl.hidden = true;
stillRefinementBtn.appendChild(stillRefinementStatusEl);
qualityEl.appendChild(stillRefinementBtn);

const menuEl = reg("control-menu", "section", "sn-popover sn-menu");
menuEl.hidden = true;
const qualityItem = reg("menu-quality", "button", "sn-menu__item", { "data-submenu": "quality" });
menuEl.appendChild(qualityItem);
const ctrlBtn = reg("btn-control-center", "button", "sn-bar__ctrl");

[winEl, stageEl, toastEl, hudEl, screenMainResList, screenResList, screenMoreEl, qualityEl, menuEl, ctrlBtn].forEach((e) => root.appendChild(e));

let sessionUpdateCb = null;
const sentCommands = [];
const codecPrefCalls = [];
let codecPrefHandler = (pref) => Promise.resolve(pref);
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
      getAppPrefs: () => Promise.resolve({ resolutionWidth: 1280, resolutionHeight: 720, fps: 60, codecSelectionPref: "auto" }),
      setSessionCodecPref: (pref) => { codecPrefCalls.push(pref); return codecPrefHandler(pref); },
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
  atob: (s) => Buffer.from(s, "base64").toString("binary"),
  Uint8ClampedArray,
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

  // 5) 单层动态帧率菜单（240Hz / 165Hz / 144Hz / 60Hz 命中原生徽章）+ 容器事件委托 + ESC 层级关闭
  ctrlBtn.dispatchEvent({ type: "click" });
  qualityItem.dispatchEvent({ type: "click" });
  toastEl.textContent = "";
  const fps240List = fpsOptionsListEl.children.map((el) => el.getAttribute("data-value"));
  assert.deepStrictEqual(fps240List, ["240", "144", "120", "90", "60", "30"]);
  assert.strictEqual(fpsOptionsListEl.children[0].querySelector(".sn-res-badge").textContent, "屏幕原生");
  assert.strictEqual(fpsOptionsListEl.children[1].querySelector(".sn-res-badge"), null);
  fpsOptionsListEl.children[0].dispatchEvent({ type: "click" });
  assert.strictEqual(fpsOptionsListEl.children[0].getAttribute("aria-checked"), "true");
  assert.strictEqual(sentCommands[sentCommands.length - 1].fps, 240);

  for (const [cap, expectedList] of [
    [60, ["60", "30"]],
    [144, ["144", "120", "90", "60", "30"]],
    [165, ["165", "144", "120", "90", "60", "30"]],
  ]) {
    sessionUpdateCb({
      kind: "display_config",
      data: {
        width: 1920,
        height: 1080,
        fps: 60,
        native_width: 1920,
        native_height: 1080,
        max_fps: cap,
        codec: "hevc",
        supported_codecs: ["hevc", "h264"],
        client_supports_hevc: true,
        presets: [{ width: 1920, height: 1080, label: "1920 × 1080", is_native: true, is_hidpi: false }],
      },
    });
    assert.deepStrictEqual(
      fpsOptionsListEl.children.map((el) => el.getAttribute("data-value")),
      expectedList
    );
    const nativeBadges = fpsOptionsListEl.children.filter((el) => el.querySelector(".sn-res-badge"));
    assert.strictEqual(nativeBadges.length, 1);
    assert.strictEqual(nativeBadges[0].getAttribute("data-value"), String(cap));
    assert.strictEqual(nativeBadges[0].querySelector(".sn-res-badge").textContent, "屏幕原生");
  }

  // 6) 画质模式三档切换（游戏模式联动文字锐化提示 + 失败回滚 + 恢复）
  const segBtns = codecPrefSegEl.querySelectorAll("[data-codec-pref]");
  const btnAuto = segBtns[0];
  const btnOffice = segBtns[1];
  const btnGame = segBtns[2];
  assert.strictEqual(btnAuto.getAttribute("aria-checked"), "true");
  assert.strictEqual(stillRefinementStatusEl.hidden, true);

  btnGame.dispatchEvent({ type: "click" });
  await new Promise((r) => setTimeout(r, 10));
  assert.deepStrictEqual(codecPrefCalls, ["ultra_low_latency"]);
  assert.strictEqual(btnGame.getAttribute("aria-checked"), "true");
  assert(codecPrefHintEl.textContent.includes("已自动暂停静止画面无损锐化"));
  assert.strictEqual(stillRefinementBtn.getAttribute("aria-disabled"), "true");
  assert.strictEqual(stillRefinementStatusEl.hidden, false);
  assert.strictEqual(stillRefinementStatusEl.textContent, "游戏模式已暂停");

  // 失败回滚
  codecPrefHandler = () => Promise.reject("ipc failed");
  btnOffice.dispatchEvent({ type: "click" });
  await new Promise((r) => setTimeout(r, 10));
  assert.strictEqual(btnGame.getAttribute("aria-checked"), "true");
  assert.strictEqual(stillRefinementStatusEl.textContent, "游戏模式已暂停");
  assert(toastEl.textContent.includes("切换画质模式失败"));

  // 切回办公清晰后恢复文字锐化状态
  codecPrefHandler = (pref) => Promise.resolve(pref);
  btnOffice.dispatchEvent({ type: "click" });
  await new Promise((r) => setTimeout(r, 10));
  assert.strictEqual(btnOffice.getAttribute("aria-checked"), "true");
  assert(codecPrefHintEl.textContent.includes("优先文字清晰度"));
  assert.strictEqual(stillRefinementBtn.getAttribute("aria-disabled"), "false");
  assert.strictEqual(stillRefinementStatusEl.hidden, true);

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
    let cur = this;
    while (cur) {
      for (const fn of cur.listeners[ev.type] || []) fn(ev);
      cur = cur.parentNode;
    }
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
for (let i = 0; i < 9; i++) {
  const s = new MockEl("span");
  if (i === 8) s.hidden = true;
  hudEl.appendChild(s);
}
const secTransportModeEl = reg("sec-transport-mode", "span", "sn-sec-link__badge");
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
for (const brVal of ["auto", "150m", "100m", "60m", "30m", "14m", "8m", "4m"]) {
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
const fpsOptionsListEl = reg("fps-options-list", "div", "sn-fps-list");
qualityEl.appendChild(fpsOptionsListEl);

[
  winEl, stageEl, toastEl, hudEl, secTransportModeEl,
  screenMainResList, screenResList, screenMoreEl,
  qualityAdvisoryHintEl, screenAdvisoryHintEl, screenResAdvisoryHintEl,
  qualityEl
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
  atob: (s) => Buffer.from(s, "base64").toString("binary"),
  Uint8ClampedArray,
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
    "1512×982 HiDPI",
    "HiDPI 流 HUD 第 8 行应展示逻辑显示模式"
  );
  assert.strictEqual(hudEl.children[8].hidden, false, "HiDPI 流 HUD 第 9 行应可见");
  assert.strictEqual(
    hudEl.children[8].textContent,
    "3024×1964 · HEVC",
    "HiDPI 流 HUD 第 9 行应展示物理分辨率与编码器"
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
    "1512×982 HiDPI",
    "120Hz 原生 HiDPI 直出 3024x1964 时 HUD 第 8 行应保持显示 1512×982 HiDPI"
  );
  assert.strictEqual(hudEl.children[8].hidden, false);
  assert.strictEqual(hudEl.children[8].textContent, "3024×1964 · HEVC");
  const bitratesAfter120 = sentCommands.filter((c) => c.type === "set_bitrate");
  assert.strictEqual(bitratesAfter120.length, bitrateCountBefore120 + 1, "120Hz 回传必须全新下发 36M 上限");
  assert.strictEqual(bitratesAfter120[bitratesAfter120.length - 1].bps, 36000000);

  // 5b) 3840x2160@120 HEVC 不再误报静态 750M 高载提示（真实过载由 Compute-BWE 经 adaptive_reason 上报），
  //     而同分辨率 H.264 仍保留升 HEVC 引导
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
    true,
    "3840x2160@120 HEVC must NOT show static 750M false advisory"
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
  assert.strictEqual(hudEl.children[7].textContent, "1512×982 HiDPI");
  assert.strictEqual(hudEl.children[8].hidden, false);
  assert.strictEqual(hudEl.children[8].textContent, "3024×1964 · HEVC");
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
  assert.strictEqual(hudEl.children[7].textContent, "1512×982 HiDPI");
  assert.strictEqual(hudEl.children[8].hidden, false);
  assert.strictEqual(hudEl.children[8].textContent, "3024×1964 · HEVC");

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

  // 7) 切到固定档 4m / 14m 后再切回 auto，应即时按当前流尺寸计算并保存 bitrateBps=36000000
  const brOpts = qualityEl.querySelectorAll('.sn-submenu__item[data-group="bitrate"]');
  const autoBrOpt = brOpts.find((el) => el.getAttribute("data-value") === "auto");
  const m4BrOpt = brOpts.find((el) => el.getAttribute("data-value") === "4m");
  const m14BrOpt = brOpts.find((el) => el.getAttribute("data-value") === "14m");
  const lastBitrateBps = () => {
    const c = [...sentCommands].reverse().find((x) => x.type === "set_bitrate");
    return c ? c.bps : undefined;
  };
  const lastStillRefine = () => {
    const c = [...sentCommands].reverse().find((x) => x.type === "set_still_refinement_enabled");
    return c ? c.enabled : undefined;
  };
  m4BrOpt.dispatchEvent({ type: "click" });
  assert.strictEqual(lastBitrateBps(), 4000000);
  assert.strictEqual(lastStillRefine(), true);
  m14BrOpt.dispatchEvent({ type: "click" });
  assert.strictEqual(lastBitrateBps(), 14000000);
  autoBrOpt.dispatchEvent({ type: "click" });
  const lastSavedPref = savedPrefs[savedPrefs.length - 1];
  assert.strictEqual(lastSavedPref.bitratePreset, "auto");
  assert.strictEqual(lastSavedPref.bitrateBps, 36000000);
  assert.strictEqual(lastBitrateBps(), 36000000);
  assert.strictEqual(lastStillRefine(), false);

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
  assert.strictEqual(hudEl.children[7].textContent, "1920×1200 · HEVC");
  assert.strictEqual(hudEl.children[8].hidden, true);
  assert.strictEqual(hudEl.children[8].textContent, "");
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
  assert.strictEqual(hudEl.children[7].textContent, "1920×1200 · HEVC");
  assert.strictEqual(hudEl.children[8].hidden, true);
  assert.strictEqual(hudEl.children[8].textContent, "");

  // 7) Route C TCP P2P / UDP P2P / TCP Relay HUD 与安全盾传输标签渲染校验
  sessionUpdateCb({
    kind: "hud",
    data: {
      elapsed: "00:00:08",
      transport: "TCP P2P",
      fps: 60,
      bitrate_kbps: 12000,
      resolution: "1920x1200",
      display_width: 0,
      display_height: 0,
      display_hidpi: false,
      resolution_label: "1920x1200",
    },
  });
  assert.strictEqual(hudEl.children[1].textContent, "TCP P2P");
  assert.strictEqual(secTransportModeEl.textContent, "TCP P2P");
  assert.strictEqual(secTransportModeEl.getAttribute("data-direct"), "true");

  sessionUpdateCb({
    kind: "hud",
    data: {
      elapsed: "00:00:09",
      transport: "TCP Relay",
      fps: 60,
      bitrate_kbps: 8000,
      resolution: "1920x1200",
      display_width: 0,
      display_height: 0,
      display_hidpi: false,
      resolution_label: "1920x1200",
    },
  });
  assert.strictEqual(hudEl.children[1].textContent, "TCP Relay");
  assert.strictEqual(secTransportModeEl.textContent, "mTLS Relay");
  assert.strictEqual(secTransportModeEl.getAttribute("data-direct"), "false");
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

#[test]
fn three_mode_cursor_visibility_and_startup_rollback_in_node_dom_harness() {
    let ui = ui_dir();
    let script = r#"
const assert = require("assert");
const fs = require("fs");
const path = require("path");
const vm = require("vm");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "session.html"), "utf8");
const scriptMatches = [...html.matchAll(/<script\s+src="([^"]+)"><\/script>/g)];
const sessionScripts = scriptMatches
  .map((m) => m[1])
  .filter((rel) => !rel.endsWith("/bridge.js") && rel !== "assets/js/bridge.js")
  .map((rel) => ({ rel, code: fs.readFileSync(path.join(uiDir, rel), "utf8") }));

class MockClassList {
  constructor(el) { this.el = el; this.set = new Set(); }
  add(...cs) { cs.forEach((c) => this.set.add(c)); }
  remove(...cs) { cs.forEach((c) => this.set.delete(c)); }
  toggle(c, f) {
    if (f === undefined) {
      if (this.set.has(c)) { this.set.delete(c); return false; }
      this.set.add(c); return true;
    }
    if (f) this.set.add(c); else this.set.delete(c);
    return Boolean(f);
  }
  contains(c) { return this.set.has(c); }
}

class MockEl {
  constructor(tag = "div", id = null) {
    this.tagName = tag.toUpperCase();
    this.id = id;
    this.attrs = {};
    this.children = [];
    this.parentNode = null;
    this.hidden = false;
    this.checked = false;
    this.value = "off";
    this.textContent = "";
    this.style = {};
    this.listeners = {};
    this.classList = new MockClassList(this);
  }
  set className(v) {
    this.classList.set = new Set(String(v || "").split(/\s+/).filter(Boolean));
  }
  get className() { return [...this.classList.set].join(" "); }
  setAttribute(k, v) { this.attrs[k] = String(v); if (k === "id") this.id = String(v); }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  removeAttribute(k) { delete this.attrs[k]; }
  appendChild(c) { c.parentNode = this; this.children.push(c); return c; }
  addEventListener(t, cb) { (this.listeners[t] = this.listeners[t] || []).push(cb); }
  dispatchEvent(ev) {
    const evt = { type: ev.type, target: this, preventDefault: () => {}, stopPropagation: () => {} };
    for (const cb of (this.listeners[ev.type] || [])) cb.call(this, evt);
  }
  querySelectorAll(sel) {
    const out = [];
    const walk = (node) => {
      for (const ch of node.children) {
        if (sel === "[data-mouse-mode]" && ch.getAttribute("data-mouse-mode") != null) out.push(ch);
        walk(ch);
      }
    };
    walk(this);
    return out;
  }
  querySelector() { return null; }
  closest() { return null; }
  getBoundingClientRect() { return { left: 0, top: 0, width: 1280, height: 720 }; }
  getContext(kind) {
    if (this.tagName !== "CANVAS" || kind !== "2d") return null;
    const canvas = this;
    return {
      createImageData(w, h) { return { width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }; },
      putImageData(img) { canvas._img = img; },
      drawImage() {},
    };
  }
  toDataURL(mime) {
    return `data:${mime};base64,MOCK_${this.width}x${this.height}`;
  }
}

const byId = new Map();
function reg(id, tag = "div") {
  const el = new MockEl(tag, id);
  if (id) byId.set(id, el);
  return el;
}

const winEl = reg("session-window");
const stageEl = reg("session-stage");
const toastEl = reg("session-toast");
const hudEl = reg("session-hud");
for (let i = 0; i < 8; i++) hudEl.appendChild(reg(null, "span"));
const secPrivacy = reg("sec-privacy", "select");
secPrivacy.value = "off";
const secMute = reg("sec-mute", "input");
const secLock = reg("sec-lock", "input");
const mouseModeMenu = reg("mouse-mode-menu", "section");
for (const m of ["smart", "remote", "local"]) {
  const b = reg(null, "button");
  b.setAttribute("data-mouse-mode", m);
  mouseModeMenu.appendChild(b);
}
const menuMouseModeVal = reg("menu-mouse-mode-val", "span");

let sessionUpdateCb = null;
const windowListeners = {};
const sandbox = {
  window: {
    location: { search: "", hash: "" },
    addEventListener: (t, cb) => { (windowListeners[t] = windowListeners[t] || []).push(cb); },
    dispatchEvent: (ev) => {
      for (const cb of (windowListeners[ev.type] || [])) cb.call(sandbox.window, ev);
    },
    getComputedStyle: () => ({ lineHeight: "20px" }),
    setTimeout, clearTimeout,
    setInterval: () => 1, clearInterval: () => {},
    RCBridge: {
      isTauri: true,
      onSessionUpdate: (cb) => { sessionUpdateCb = cb; return Promise.resolve(); },
      sessionSnapshot: () => Promise.resolve(null),
      getAppPrefs: () => Promise.resolve({
        privacyMode: "black",
        hostMuteOnConnect: true,
        mouseMode: "local",
        bitratePreset: "4m",
        bitrateBps: 4000000,
        fps: 60
      }),
      setSessionPrivacyMode: () => Promise.reject("观看模式下不可修改被控端防窥隐私设置"),
      setSessionHostMute: () => Promise.reject("观看模式下不可修改被控端声音与静音设置"),
      setSessionPeripherals: () => Promise.reject("观看模式下不可修改被控端外设与快捷键设置"),
      saveStreamPrefs: () => Promise.resolve({}),
      sessionCommand: () => Promise.resolve(),
      stageRect: () => Promise.resolve(),
      listSessionDisplays: () => Promise.resolve(),
      sendInputEvent: () => Promise.resolve(),
    },
  },
  document: {
    readyState: "complete",
    body: reg("body"),
    title: "",
    getElementById: (id) => byId.get(id) || null,
    querySelectorAll: () => [],
    querySelector: () => null,
    createElement: (tag) => new MockEl(tag),
    createElementNS: (_ns, tag) => new MockEl(tag),
    addEventListener: () => {},
  },
  URLSearchParams,
  atob: (s) => Buffer.from(s, "base64").toString("binary"),
  Uint8ClampedArray,
  console,
};
sandbox.window.window = sandbox.window;
const vmCtx = vm.createContext(sandbox);
for (const s of sessionScripts) {
  vm.runInContext(s.code, vmCtx, { filename: s.rel });
}

(async () => {
  await new Promise((r) => setTimeout(r, 25));

  // 1) M4: 启动自动应用失败时，必须回滚到 pre-prefs 默认值 ("off" / false / "smart")
  sessionUpdateCb({ kind: "negotiated", data: { width: 1920, height: 1080, fps: 60, watch_only: false } });
  await new Promise((r) => setTimeout(r, 30));
  assert.strictEqual(secPrivacy.value, "off", "M4 rollback must reset privacy select to off");
  assert.strictEqual(secMute.checked, false, "M4 rollback must reset host mute to false");
  assert.strictEqual(menuMouseModeVal.textContent, "智能鼠标", "M4 rollback must reset mouseMode to smart");

  // 2) 智能鼠标 + CursorShapeState：WindowServer CSS/DOM 硬件光标路径（含 Retina 2x 缩放与 shapeId 缓存复用）
  assert(!stageEl.classList.contains("is-cursor-hidden"), "smart with no custom shape keeps local DOM fallback visible");
  assert.strictEqual(stageEl.style.cursor || "", "");
  const rgba64 = Buffer.alloc(64 * 64 * 4, 255).toString("base64");
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: {
      visible: true,
      has_custom_shape: true,
      shape_id: 101,
      width: 64,
      height: 64,
      hotspot_x: 16,
      hotspot_y: 12,
      rgba_b64: rgba64,
    },
  });
  assert(!stageEl.classList.contains("is-cursor-hidden"), "smart + visible custom shape uses CSS cursor without hiding stage");
  assert.strictEqual(
    stageEl.style.cursor,
    'url("data:image/png;base64,MOCK_32x32") 8 6, auto',
    "Retina 64x64 cursor downscales to 32x32 CSS cursor with scaled hotspot"
  );

  // 2b) 切到另一个 shape_id 后再切回 101（rgba_b64 = null）应命中前端缓存
  const rgba24 = Buffer.alloc(24 * 24 * 4, 200).toString("base64");
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: {
      visible: true,
      has_custom_shape: true,
      shape_id: 102,
      width: 24,
      height: 24,
      hotspot_x: 4,
      hotspot_y: 5,
      rgba_b64: rgba24,
    },
  });
  assert.strictEqual(stageEl.style.cursor, 'url("data:image/png;base64,MOCK_24x24") 4 5, auto');
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: {
      visible: true,
      has_custom_shape: true,
      shape_id: 101,
      width: 64,
      height: 64,
      hotspot_x: 16,
      hotspot_y: 12,
      rgba_b64: null,
    },
  });
  assert.strictEqual(
    stageEl.style.cursor,
    'url("data:image/png;base64,MOCK_32x32") 8 6, auto',
    "repeat shape_id with rgba_b64=null must hit CSS cursor cache"
  );

  // 2c) All-zero-alpha (fully transparent) bitmap must be rejected and must NOT overwrite stage.style.cursor
  const rgbaZeroAlpha = Buffer.alloc(24 * 24 * 4, 0).toString("base64");
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: {
      visible: true,
      has_custom_shape: true,
      shape_id: 103,
      width: 24,
      height: 24,
      hotspot_x: 0,
      hotspot_y: 0,
      rgba_b64: rgbaZeroAlpha,
    },
  });
  assert(!stageEl.classList.contains("is-cursor-hidden"), "transparent cursor bitmap must not hide stage cursor");
  assert.strictEqual(stageEl.style.cursor || "", "", "transparent cursor bitmap must fall back to local default cursor");

  // 2d) 方案 B 显式 scale_pct=200 的小尺寸 Retina 光标（如 macOS Terminal.app 18x36 I-Beam，逻辑 9x18 pt）：
  //     不再被旧 <=36px 启发式误判成 1x 放大一倍，而是输出无损 Retina -webkit-image-set（1x=9x18, 2x=18x36）+ 逻辑热点 (4, 9)
  const rgbaTermIbeam = Buffer.alloc(18 * 36 * 4, 255).toString("base64");
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: {
      visible: true,
      has_custom_shape: true,
      shape_id: 104,
      width: 18,
      height: 36,
      hotspot_x: 8,
      hotspot_y: 18,
      scale_pct: 200,
      rgba_b64: rgbaTermIbeam,
    },
  });
  assert.strictEqual(
    stageEl.style.cursor,
    '-webkit-image-set(url("data:image/png;base64,MOCK_9x18") 1x, url("data:image/png;base64,MOCK_18x36") 2x) 4 9, url("data:image/png;base64,MOCK_9x18") 4 9, auto',
    "Terminal 18x36 @ scale_pct=200 must render crisp Retina 2x cursor at 9x18 logical pt with hotspot (4, 9)"
  );

  // 2e) 显式 scale_pct=100 的 1x 大尺寸光标（如 48x48 @ 1x）不得再被旧 >36px 启发式错误缩半
  const rgba48OneX = Buffer.alloc(48 * 48 * 4, 255).toString("base64");
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: {
      visible: true,
      has_custom_shape: true,
      shape_id: 105,
      width: 48,
      height: 48,
      hotspot_x: 10,
      hotspot_y: 12,
      scale_pct: 100,
      rgba_b64: rgba48OneX,
    },
  });
  assert.strictEqual(
    stageEl.style.cursor,
    'url("data:image/png;base64,MOCK_48x48") 10 12, auto',
    "explicit scale_pct=100 cursor must keep exact 1x dimensions even above 36px"
  );

  // Restore shape 101, verify smart + visible=false keeps local OS cursor visible (NEVER cursor:none)
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: { visible: true, has_custom_shape: true, shape_id: 101, width: 64, height: 64, hotspot_x: 16, hotspot_y: 12, rgba_b64: null },
  });
  assert.strictEqual(stageEl.style.cursor, 'url("data:image/png;base64,MOCK_32x32") 8 6, auto');

  // Verify pointerenter & window focus invoke cursor visibility sync immediately without click
  stageEl.style.cursor = "stale-cursor";
  stageEl.dispatchEvent({ type: "pointerenter" });
  assert.strictEqual(
    stageEl.style.cursor,
    'url("data:image/png;base64,MOCK_32x32") 8 6, auto',
    "pointerenter must immediately sync cursor visibility/shape without click"
  );
  stageEl.style.cursor = "stale-cursor";
  sandbox.window.dispatchEvent({ type: "focus" });
  assert.strictEqual(
    stageEl.style.cursor,
    'url("data:image/png;base64,MOCK_32x32") 8 6, auto',
    "window focus must immediately sync cursor visibility/shape without click"
  );

  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: { visible: false, has_custom_shape: false, shape_id: 0, width: 0, height: 0, hotspot_x: 0, hotspot_y: 0, rgba_b64: null },
  });
  assert(!stageEl.classList.contains("is-cursor-hidden"), "smart + visible=false must keep local DOM cursor visible");
  assert.strictEqual(stageEl.style.cursor, "");

  // 3) 观看模式下 smart 不隐藏本地 DOM 光标，也不套用自定义 CSS 光标
  sessionUpdateCb({ kind: "negotiated", data: { width: 1920, height: 1080, fps: 60, watch_only: true } });
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: { visible: true, has_custom_shape: true, shape_id: 101, width: 64, height: 64, hotspot_x: 16, hotspot_y: 12, rgba_b64: null },
  });
  assert(!stageEl.classList.contains("is-cursor-hidden"), "watch_only must keep local DOM cursor visible in smart mode");
  assert.strictEqual(stageEl.style.cursor, "");

  // 4) 使用主控端鼠标 (local) 即使远端 visible=false 也绝不隐藏本地 DOM 光标
  sessionUpdateCb({ kind: "negotiated", data: { width: 1920, height: 1080, fps: 60, watch_only: false } });
  sessionUpdateCb({ kind: "mouse_mode_state", data: { mode: "local" } });
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: { visible: false, has_custom_shape: true, shape_id: 101, width: 64, height: 64, hotspot_x: 16, hotspot_y: 12, rgba_b64: null },
  });
  assert(!stageEl.classList.contains("is-cursor-hidden"), "local mode never hides local DOM cursor");
  assert(stageEl.classList.contains("is-local-cursor"));
  assert.strictEqual(stageEl.style.cursor, "");

  // 5) 使用被控端鼠标 (remote) 隐藏本地 DOM 光标
  sessionUpdateCb({ kind: "mouse_mode_state", data: { mode: "remote" } });
  assert(stageEl.classList.contains("is-remote-cursor") && stageEl.classList.contains("is-cursor-hidden"));
  assert.strictEqual(stageEl.style.cursor, "");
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
        "Node 3-mode cursor & M4 rollback DOM 测试失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn still_refinement_menu_toggle_peer_capability_and_rollback_in_node_dom_harness() {
    let ui = ui_dir();
    let script = r#"
const assert = require("assert");
const fs = require("fs");
const path = require("path");
const vm = require("vm");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "session.html"), "utf8");
const scriptMatches = [...html.matchAll(/<script\s+src="([^"]+)"><\/script>/g)];
const sessionScripts = scriptMatches
  .map((m) => m[1])
  .filter((rel) => !rel.endsWith("/bridge.js") && rel !== "assets/js/bridge.js")
  .map((rel) => ({ rel, code: fs.readFileSync(path.join(uiDir, rel), "utf8") }));

class MockClassList {
  constructor(el) { this.el = el; this.set = new Set(); }
  add(...cs) { cs.forEach((c) => this.set.add(c)); }
  remove(...cs) { cs.forEach((c) => this.set.delete(c)); }
  toggle(c, f) {
    if (f === undefined) {
      if (this.set.has(c)) { this.set.delete(c); return false; }
      this.set.add(c); return true;
    }
    if (f) this.set.add(c); else this.set.delete(c);
    return Boolean(f);
  }
  contains(c) { return this.set.has(c); }
}

class MockEl {
  constructor(tag = "div", id = null, className = "", attrs = {}) {
    this.tagName = tag.toUpperCase();
    this.id = id;
    this.attrs = { ...attrs };
    this.children = [];
    this.parentNode = null;
    this.hidden = false;
    this.textContent = "";
    this.style = {};
    this.listeners = {};
    this.classList = new MockClassList(this);
    this.className = className;
  }
  set className(v) { this.classList.set = new Set(String(v || "").split(/\s+/).filter(Boolean)); }
  get className() { return [...this.classList.set].join(" "); }
  setAttribute(k, v) { this.attrs[k] = String(v); if (k === "id") this.id = String(v); }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  removeAttribute(k) { delete this.attrs[k]; }
  appendChild(c) { c.parentNode = this; this.children.push(c); return c; }
  addEventListener(t, cb) { (this.listeners[t] = this.listeners[t] || []).push(cb); }
  dispatchEvent(ev) {
    const evt = { type: ev.type, target: this, preventDefault: () => {}, stopPropagation: () => {} };
    for (const cb of (this.listeners[ev.type] || [])) cb.call(this, evt);
  }
  querySelectorAll(sel) {
    const out = [];
    const groupMatch = sel.match(/\[data-group="([^"]+)"\]/);
    const walk = (node) => {
      for (const ch of node.children) {
        if (sel.includes(".sn-submenu__item") && ch.classList.contains("sn-submenu__item")) {
          if (groupMatch) {
            if (ch.getAttribute("data-group") === groupMatch[1]) out.push(ch);
          } else if (!sel.includes("[data-group]") || ch.hasAttribute("data-group")) {
            out.push(ch);
          }
        }
        walk(ch);
      }
    };
    walk(this);
    return out;
  }
  querySelector(sel) {
    if (sel === ".sn-check") return this.children.find((c) => c.classList.contains("sn-check")) || null;
    return null;
  }
  closest() { return null; }
  getBoundingClientRect() { return { left: 0, top: 0, width: 1280, height: 720 }; }
}

const byId = new Map();
function reg(id, tag = "div", cls = "", attrs = {}) {
  const el = new MockEl(tag, id, cls, attrs);
  if (id) byId.set(id, el);
  return el;
}

const winEl = reg("session-window");
const stageEl = reg("session-stage");
const toastEl = reg("session-toast");
const hudEl = reg("session-hud");
for (let i = 0; i < 8; i++) hudEl.appendChild(reg(null, "span"));
const qualityEl = reg("quality-menu", "section", "sn-popover sn-submenu");
const optStill = reg("opt-still-refinement", "button", "sn-submenu__item", {
  role: "menuitemcheckbox",
  "aria-checked": "true",
});
const stillCk = reg(null, "span", "sn-check");
const stillLbl = reg(null, "span", "sn-menu__label");
stillLbl.textContent = "静止画面无损文字锐化";
const stillStatus = reg("still-refinement-status", "span", "sn-menu__shortcut");
stillStatus.hidden = true;
stillStatus.textContent = "对端暂不支持";
optStill.appendChild(stillCk);
optStill.appendChild(stillLbl);
optStill.appendChild(stillStatus);
qualityEl.appendChild(optStill);

let sessionUpdateCb = null;
let rejectNextSave = false;
const savedPatches = [];
const sentCmds = [];
const sandbox = {
  window: {
    location: { search: "", hash: "" },
    addEventListener: () => {},
    getComputedStyle: () => ({ lineHeight: "20px" }),
    setTimeout, clearTimeout,
    setInterval: () => 1, clearInterval: () => {},
    RCBridge: {
      isTauri: true,
      onSessionUpdate: (cb) => { sessionUpdateCb = cb; return Promise.resolve(); },
      sessionSnapshot: () => Promise.resolve(null),
      getAppPrefs: () => Promise.resolve({ stillRefinementEnabled: false, bitratePreset: "auto", fps: 60 }),
      saveStreamPrefs: (patch) => {
        if (rejectNextSave) return Promise.reject("disk readonly");
        savedPatches.push(patch);
        return Promise.resolve({ stillRefinementEnabled: Boolean(patch.stillRefinementEnabled) });
      },
      sessionCommand: (cmd) => { sentCmds.push(cmd); return Promise.resolve(); },
      stageRect: () => Promise.resolve(),
      listSessionDisplays: () => Promise.resolve(),
      sendInputEvent: () => Promise.resolve(),
    },
  },
  document: {
    readyState: "complete",
    body: reg("body"),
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
  await new Promise((r) => setTimeout(r, 25));
  assert.strictEqual(optStill.getAttribute("aria-checked"), "false", "initial prefs must sync false");
  assert.strictEqual(stillCk.hidden, true);
  assert.strictEqual(stillStatus.hidden, true);

  // 1) Active session + click toggles true -> persists StreamPrefsPatch & dispatches live sessionCommand
  sessionUpdateCb({ kind: "negotiated", data: { width: 1920, height: 1080, fps: 60, watch_only: false } });
  optStill.dispatchEvent({ type: "click" });
  await new Promise((r) => setTimeout(r, 15));
  assert.strictEqual(optStill.getAttribute("aria-checked"), "true");
  assert.strictEqual(stillCk.hidden, false);
  assert.strictEqual(
    JSON.stringify(savedPatches[savedPatches.length - 1]),
    JSON.stringify({ stillRefinementEnabled: true })
  );
  assert.strictEqual(
    JSON.stringify(sentCmds[sentCmds.length - 1]),
    JSON.stringify({ type: "set_still_refinement_enabled", enabled: true })
  );

  // 2) Legacy peer HostVersion (<0.2.15 macOS, incl. Track A 0.2.14) surfaces unsupported badge/tooltip without blocking local pref save
  sessionUpdateCb({ kind: "host_version", data: { version: "0.2.14", arch: "arm64", os: "macos", updateCapable: true, isOwnerSession: true } });
  assert.strictEqual(stillStatus.hidden, false, "0.2.14 peer must show unsupported badge");
  assert(optStill.title.includes("暂不支持"), "tooltip must note unsupported peer");
  optStill.dispatchEvent({ type: "click" });
  await new Promise((r) => setTimeout(r, 15));
  assert.strictEqual(optStill.getAttribute("aria-checked"), "false");
  assert.strictEqual(
    JSON.stringify(savedPatches[savedPatches.length - 1]),
    JSON.stringify({ stillRefinementEnabled: false })
  );

  // 2b) Track B peer HostVersion (>=0.2.15 macOS) reports supported and hides unsupported badge
  sessionUpdateCb({ kind: "host_version", data: { version: "0.2.15", arch: "arm64", os: "macos", updateCapable: true, isOwnerSession: true } });
  assert.strictEqual(stillStatus.hidden, true, "0.2.15 peer must hide unsupported badge");
  assert(!optStill.title.includes("暂不支持"), "0.2.15 peer tooltip must not report unsupported");

  // 3) Save failure rolls back UI checkmark cleanly
  rejectNextSave = true;
  optStill.dispatchEvent({ type: "click" });
  await new Promise((r) => setTimeout(r, 15));
  assert.strictEqual(optStill.getAttribute("aria-checked"), "false", "failed save must roll back aria-checked");
  assert(toastEl.textContent.includes("失败"));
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
        "Node still-refinement DOM 行为测试失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn smart_cursor_image_preload_raf_flip_and_first_hover_refresh() {
    let ui = ui_dir();
    let script = r#"
const assert = require("assert");
const fs = require("fs");
const path = require("path");
const vm = require("vm");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "session.html"), "utf8");
const scriptMatches = [...html.matchAll(/<script\s+src="([^"]+)"><\/script>/g)];
const sessionScripts = scriptMatches
  .map((m) => m[1])
  .filter((rel) => !rel.endsWith("/bridge.js") && rel !== "assets/js/bridge.js")
  .map((rel) => ({ rel, code: fs.readFileSync(path.join(uiDir, rel), "utf8") }));

class MockClassList {
  constructor(el) { this.el = el; this.set = new Set(); }
  add(...cs) { cs.forEach((c) => this.set.add(c)); }
  remove(...cs) { cs.forEach((c) => this.set.delete(c)); }
  toggle(c, f) {
    if (f === undefined) {
      if (this.set.has(c)) { this.set.delete(c); return false; }
      this.set.add(c); return true;
    }
    if (f) this.set.add(c); else this.set.delete(c);
    return Boolean(f);
  }
  contains(c) { return this.set.has(c); }
}

let toDataUrlCount = 0;
class MockEl {
  constructor(tag = "div", id = null) {
    this.tagName = tag.toUpperCase();
    this.id = id;
    this.attrs = {};
    this.children = [];
    this.parentNode = null;
    this.hidden = false;
    this.textContent = "";
    this.style = {};
    this.listeners = {};
    this.classList = new MockClassList(this);
  }
  set className(v) { this.classList.set = new Set(String(v || "").split(/\s+/).filter(Boolean)); }
  get className() { return [...this.classList.set].join(" "); }
  setAttribute(k, v) { this.attrs[k] = String(v); if (k === "id") this.id = String(v); }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  removeAttribute(k) { delete this.attrs[k]; }
  appendChild(c) { c.parentNode = this; this.children.push(c); return c; }
  addEventListener(t, cb) { (this.listeners[t] = this.listeners[t] || []).push(cb); }
  dispatchEvent(ev) {
    const evt = {
      type: ev.type,
      target: this,
      clientX: ev.clientX || 0,
      clientY: ev.clientY || 0,
      preventDefault: () => {},
      stopPropagation: () => {},
    };
    for (const cb of (this.listeners[ev.type] || [])) cb.call(this, evt);
  }
  querySelectorAll() { return []; }
  querySelector() { return null; }
  closest() { return null; }
  contains() { return false; }
  getBoundingClientRect() { return { left: 0, top: 0, width: 1280, height: 720 }; }
  getContext(kind) {
    if (this.tagName !== "CANVAS" || kind !== "2d") return null;
    return {
      createImageData(w, h) { return { width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }; },
      putImageData() {},
      drawImage() {},
    };
  }
  toDataURL(mime) {
    toDataUrlCount += 1;
    return `data:${mime};base64,MOCK_${this.width}x${this.height}`;
  }
}

const byId = new Map();
function reg(id, tag = "div") {
  const el = new MockEl(tag, id);
  if (id) byId.set(id, el);
  return el;
}

const winEl = reg("session-window");
const stageEl = reg("session-stage");
reg("session-toast");
const hudEl = reg("session-hud");
for (let i = 0; i < 8; i++) hudEl.appendChild(reg(null, "span"));

let sessionUpdateCb = null;
let rafNextId = 1;
const rafQueue = new Map();
const preloadedImages = [];
class MockImage {
  constructor() {
    this.onload = null;
    this.onerror = null;
    this.naturalWidth = 0;
    this._src = "";
    preloadedImages.push(this);
  }
  set src(v) { this._src = v; }
  get src() { return this._src; }
}

const windowListeners = {};
const sandbox = {
  Image: MockImage,
  window: {
    location: { search: "", hash: "" },
    addEventListener: (t, cb) => { (windowListeners[t] = windowListeners[t] || []).push(cb); },
    dispatchEvent: (ev) => {
      for (const cb of (windowListeners[ev.type] || [])) cb.call(sandbox.window, ev);
    },
    getComputedStyle: () => ({ lineHeight: "20px" }),
    setTimeout, clearTimeout,
    setInterval: () => 1, clearInterval: () => {},
    requestAnimationFrame: (cb) => {
      const id = rafNextId++;
      rafQueue.set(id, cb);
      return id;
    },
    cancelAnimationFrame: (id) => {
      rafQueue.delete(id);
    },
    RCBridge: {
      isTauri: true,
      onSessionUpdate: (cb) => { sessionUpdateCb = cb; return Promise.resolve(); },
      sessionSnapshot: () => Promise.resolve(null),
      getAppPrefs: () => Promise.resolve({ mouseMode: "smart", bitratePreset: "auto", fps: 60 }),
      saveStreamPrefs: () => Promise.resolve({}),
      sessionCommand: () => Promise.resolve(),
      stageRect: () => Promise.resolve(),
      listSessionDisplays: () => Promise.resolve(),
      sendInputEvent: () => Promise.resolve(),
    },
  },
  document: {
    readyState: "complete",
    body: reg("body"),
    title: "",
    getElementById: (id) => byId.get(id) || null,
    querySelectorAll: () => [],
    querySelector: () => null,
    createElement: (tag) => new MockEl(tag),
    createElementNS: (_ns, tag) => new MockEl(tag),
    addEventListener: () => {},
  },
  URLSearchParams,
  atob: (s) => Buffer.from(s, "base64").toString("binary"),
  Uint8ClampedArray,
  console,
};
sandbox.window.window = sandbox.window;
const vmCtx = vm.createContext(sandbox);
for (const s of sessionScripts) {
  vm.runInContext(s.code, vmCtx, { filename: s.rel });
}

function flushOneRafFrame() {
  const entries = [...rafQueue.entries()];
  rafQueue.clear();
  for (const [, cb] of entries) cb(16);
}

(async () => {
  await new Promise((r) => setTimeout(r, 25));
  sessionUpdateCb({ kind: "negotiated", data: { width: 1920, height: 1080, fps: 60, watch_only: false } });

  // 1) Image preload gating: must NOT insert into cache before img.onload or when naturalWidth == 0
  const rgba24 = Buffer.alloc(24 * 24 * 4, 255).toString("base64");
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: { visible: true, has_custom_shape: true, shape_id: 701, width: 24, height: 24, hotspot_x: 4, hotspot_y: 5, rgba_b64: rgba24 },
  });
  assert.strictEqual(preloadedImages.length, 1);
  assert.strictEqual(stageEl.style.cursor || "", "", "must wait for Image.onload before applying CSS cursor");

  // Duplicate packet while preloading skips re-decode
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: { visible: true, has_custom_shape: true, shape_id: 701, width: 24, height: 24, hotspot_x: 4, hotspot_y: 5, rgba_b64: rgba24 },
  });
  assert.strictEqual(toDataUrlCount, 1, "in-flight preload must skip duplicate decode");

  // onload with naturalWidth == 0 must NOT cache
  preloadedImages[0].naturalWidth = 0;
  preloadedImages[0].onload();
  assert.strictEqual(stageEl.style.cursor || "", "");

  // Valid preload completes -> caches & calls syncCursorVisibility(true) immediately
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: { visible: true, has_custom_shape: true, shape_id: 701, width: 24, height: 24, hotspot_x: 4, hotspot_y: 5, rgba_b64: rgba24 },
  });
  assert.strictEqual(preloadedImages.length, 2);
  preloadedImages[1].naturalWidth = 24;
  preloadedImages[1].onload();
  const expectedCursor = 'url("data:image/png;base64,MOCK_24x24") 4 5, auto';
  assert.strictEqual(stageEl.style.cursor, expectedCursor);

  // Cached shape skips re-decoding on repeat updates
  const decodeBefore = toDataUrlCount;
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: { visible: true, has_custom_shape: true, shape_id: 701, width: 24, height: 24, hotspot_x: 4, hotspot_y: 5, rgba_b64: rgba24 },
  });
  assert.strictEqual(toDataUrlCount, decodeBefore, "cached shape_id must skip re-decoding");

  // 2) First pointermove triggers double-rAF cursor flip ('default' -> 1st rAF still 'default' -> 2nd rAF expectedCursor) without click
  rafQueue.clear();
  stageEl.dispatchEvent({ type: "pointermove", clientX: 50, clientY: 50 });
  assert.strictEqual(stageEl.style.cursor, "default", "first pointermove flip must set 'default' before 1st rAF");
  assert.strictEqual(rafQueue.size, 1);
  flushOneRafFrame();
  assert.strictEqual(stageEl.style.cursor, "default", "cursor must remain 'default' after 1st rAF");
  assert.strictEqual(rafQueue.size, 1, "2nd rAF must be scheduled");
  flushOneRafFrame();
  assert.strictEqual(stageEl.style.cursor, expectedCursor, "2nd rAF must restore target cursor");
  assert.strictEqual(rafQueue.size, 0);

  // Second pointermove does NOT re-trigger cursor flip once flag cleared
  await new Promise((r) => setTimeout(r, 10));
  stageEl.dispatchEvent({ type: "pointermove", clientX: 60, clientY: 60 });
  assert.strictEqual(stageEl.style.cursor, expectedCursor);
  assert.strictEqual(rafQueue.size, 0);

  // 3) Mid-flight cancellation during outer rAF and inner rAF via cursorRefreshSeq
  stageEl.dispatchEvent({ type: "pointerenter" });
  assert.strictEqual(stageEl.style.cursor, "default");
  assert.strictEqual(rafQueue.size, 1);
  const staleOuterEntry = [...rafQueue.entries()][0];
  // Advance 1st rAF -> schedules inner rAF while cursor stays 'default'
  flushOneRafFrame();
  assert.strictEqual(stageEl.style.cursor, "default");
  assert.strictEqual(rafQueue.size, 1);
  const staleInnerEntry = [...rafQueue.entries()][0];
  // Newer update arrives before inner rAF runs (visible=false -> fallback to local '')
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: { visible: false, has_custom_shape: false, shape_id: 0, width: 0, height: 0, hotspot_x: 0, hotspot_y: 0, rgba_b64: null },
  });
  assert.strictEqual(stageEl.style.cursor, "");
  assert.strictEqual(rafQueue.size, 0, "stale inner rAF must be cancelled");
  // Even if stale outer or inner rAF callbacks run directly, cursorRefreshSeq guard must ignore them
  staleOuterEntry[1](16);
  assert.strictEqual(rafQueue.size, 0, "stale outer rAF must not schedule inner rAF");
  staleInnerEntry[1](32);
  assert.strictEqual(stageEl.style.cursor, "", "cursorRefreshSeq guard must prevent stale inner rAF overwrite");

  // 4) 2-image Retina preload (scale_pct=200, Terminal 18x36) + 1-of-2 failure retry safety +
  //    WKWebView CSSOM canonicalization ('-webkit-image-set(' -> 'image-set(') double-rAF refresh
  let canonicalCursor = "";
  Object.defineProperty(stageEl.style, "cursor", {
    configurable: true,
    get() {
      return canonicalCursor;
    },
    set(v) {
      const s = String(v || "");
      canonicalCursor = s.replace(/^-webkit-image-set\(/, "image-set(");
    },
  });
  const rgbaTerm = Buffer.alloc(18 * 36 * 4, 255).toString("base64");
  const imgStartA = preloadedImages.length;
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: {
      visible: true,
      has_custom_shape: true,
      shape_id: 702,
      width: 18,
      height: 36,
      hotspot_x: 8,
      hotspot_y: 18,
      scale_pct: 200,
      rgba_b64: rgbaTerm,
    },
  });
  assert.strictEqual(preloadedImages.length - imgStartA, 2, "Retina 2x cursor must preload both 1x and 2x images");
  // Simulate image #1 failing -> retry starts immediately; stale image #2 error must NOT clobber retry guard
  preloadedImages[imgStartA].onerror();
  const imgStartB = preloadedImages.length;
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: {
      visible: true,
      has_custom_shape: true,
      shape_id: 702,
      width: 18,
      height: 36,
      hotspot_x: 8,
      hotspot_y: 18,
      scale_pct: 200,
      rgba_b64: rgbaTerm,
    },
  });
  assert.strictEqual(preloadedImages.length - imgStartB, 2, "retry after failure must spawn 2 new Image loads");
  preloadedImages[imgStartA + 1].onerror(); // stale image #2 from attempt A
  // Duplicate update while attempt B is still in-flight must still be deduped (retry guard intact!)
  sessionUpdateCb({
    kind: "cursor_shape_state",
    data: {
      visible: true,
      has_custom_shape: true,
      shape_id: 702,
      width: 18,
      height: 36,
      hotspot_x: 8,
      hotspot_y: 18,
      scale_pct: 200,
      rgba_b64: rgbaTerm,
    },
  });
  assert.strictEqual(preloadedImages.length - imgStartB, 2, "stale onerror must not clear active retry guard");
  // Only 1 of 2 images loaded -> must NOT apply yet
  preloadedImages[imgStartB].naturalWidth = 9;
  preloadedImages[imgStartB].onload();
  assert.strictEqual(stageEl.style.cursor, "", "must wait for both 1x and 2x onload");
  // 2nd image loads -> applies canonicalized image-set cursor
  preloadedImages[imgStartB + 1].naturalWidth = 18;
  preloadedImages[imgStartB + 1].onload();
  const expectedCanonical =
    'image-set(url("data:image/png;base64,MOCK_9x18") 1x, url("data:image/png;base64,MOCK_18x36") 2x) 4 9, url("data:image/png;base64,MOCK_9x18") 4 9, auto';
  assert.strictEqual(stageEl.style.cursor, expectedCanonical);
  // pointerenter must STILL execute double-rAF flip despite CSSOM '-webkit-image-set' -> 'image-set' canonicalization
  rafQueue.clear();
  stageEl.dispatchEvent({ type: "pointerenter" });
  assert.strictEqual(stageEl.style.cursor, "default", "canonicalized image-set cursor must still trigger double-rAF flip");
  assert.strictEqual(rafQueue.size, 1);
  flushOneRafFrame();
  assert.strictEqual(stageEl.style.cursor, "default");
  assert.strictEqual(rafQueue.size, 1);
  flushOneRafFrame();
  assert.strictEqual(stageEl.style.cursor, expectedCanonical);
  assert.strictEqual(rafQueue.size, 0);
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
        "Node smart-cursor preload & rAF flip 测试失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
