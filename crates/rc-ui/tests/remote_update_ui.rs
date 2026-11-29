//! 远控会话与主界面「更新弹窗」Markdown 渲染及全链路静态契约与 DOM 行为回归测试。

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

fn read_overlay_scripts_in_html_order(ui: &std::path::Path, html: &str) -> Vec<(String, String)> {
    let mut scripts = Vec::new();
    let needle = "src=\"assets/js/overlay";
    let mut rest = html;
    while let Some(pos) = rest.find(needle) {
        let after_quote = &rest[pos + 5..];
        let end = after_quote.find('"').expect("未闭合的 <script src>");
        let rel = &after_quote[..end];
        if rel == "assets/js/overlay.js"
            || (rel.starts_with("assets/js/overlay-") && rel.ends_with(".js"))
        {
            let content = std::fs::read_to_string(ui.join(rel))
                .unwrap_or_else(|e| panic!("读取 {rel} 失败: {e}"));
            scripts.push((rel.to_string(), content));
        }
        rest = &after_quote[end + 1..];
    }
    assert!(
        !scripts.is_empty(),
        "index.html 必须至少加载一个 assets/js/overlay*.js 脚本"
    );
    assert_eq!(
        scripts.last().map(|(p, _)| p.as_str()),
        Some("assets/js/overlay.js"),
        "index.html 中 assets/js/overlay.js 必须作为最后一个浮层脚本加载"
    );
    scripts
}

#[test]
fn remote_update_html_css_js_contracts_hold() {
    let ui = ui_dir();
    let index_html = std::fs::read_to_string(ui.join("index.html")).expect("读取 index.html");
    let html = std::fs::read_to_string(ui.join("session.html")).expect("读取 session.html");
    let css =
        std::fs::read_to_string(ui.join("assets/css/pages/session.css")).expect("读取 session.css");
    let main_css =
        std::fs::read_to_string(ui.join("assets/css/pages/main.css")).expect("读取 main.css");
    let overlay_css =
        std::fs::read_to_string(ui.join("assets/css/pages/overlay.css")).expect("读取 overlay.css");
    let md_css = std::fs::read_to_string(ui.join("assets/css/components/markdown.css"))
        .expect("读取 markdown.css");
    let md_js =
        std::fs::read_to_string(ui.join("assets/js/markdown.js")).expect("读取 markdown.js");
    let overlay_scripts = read_overlay_scripts_in_html_order(&ui, &index_html);
    let overlay_js = overlay_scripts
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let app_scripts = read_app_scripts_in_html_order(&ui, &index_html);
    let app_js = app_scripts
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let session_scripts = read_session_scripts_in_html_order(&ui, &html);
    let js = session_scripts
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let bridge = std::fs::read_to_string(ui.join("assets/js/bridge.js")).expect("读取 bridge.js");

    for id in [
        "id=\"more-menu\"",
        "id=\"btn-menu-remote-update\"",
        "id=\"btn-remote-update\"",
        "id=\"remote-update-modal-backdrop\"",
        "id=\"btn-remote-update-confirm\"",
        "id=\"btn-remote-update-cancel\"",
        "id=\"btn-remote-update-close\"",
        "class=\"sn-update-notes rc-md\" id=\"remote-update-notes\"",
    ] {
        assert!(html.contains(id), "session.html 缺少 {id}");
    }
    assert!(
        !html.contains("<pre class=\"sn-update-notes\""),
        "session.html 不应再使用 <pre> 作为 remote-update-notes 容器"
    );

    assert!(
        index_html.contains("assets/css/components/markdown.css")
            && html.contains("assets/css/components/markdown.css"),
        "index.html 与 session.html 均必须引入 markdown.css"
    );
    let idx_md_pos = index_html
        .find("assets/js/markdown.js")
        .expect("index.html 必须引入 markdown.js");
    for (rel, _) in &overlay_scripts {
        let pos = index_html
            .find(rel.as_str())
            .unwrap_or_else(|| panic!("index.html 必须引入 {rel}"));
        assert!(
            idx_md_pos < pos,
            "index.html 中 markdown.js 必须在 {rel} 之前加载"
        );
    }
    let idx_overlay_pos = index_html
        .find("assets/js/overlay.js")
        .expect("index.html 必须引入 overlay.js");
    for (rel, _) in &app_scripts {
        let pos = index_html
            .find(rel.as_str())
            .unwrap_or_else(|| panic!("index.html 必须引入 {rel}"));
        assert!(
            idx_md_pos < pos,
            "index.html 中 markdown.js 必须在 {rel} 之前加载"
        );
    }
    let idx_app_pos = index_html
        .find("assets/js/app.js")
        .expect("index.html 必须引入 app.js");
    assert!(
        idx_md_pos < idx_overlay_pos && idx_md_pos < idx_app_pos,
        "index.html 中 markdown.js 必须在 overlay.js 与 app.js 之前加载"
    );

    let sn_md_pos = html
        .find("assets/js/markdown.js")
        .expect("session.html 必须引入 markdown.js");
    for (rel, _) in &session_scripts {
        let pos = html
            .find(rel.as_str())
            .unwrap_or_else(|| panic!("session.html 必须引入 {rel}"));
        assert!(
            sn_md_pos < pos,
            "session.html 中 markdown.js 必须在 {rel} 之前加载"
        );
    }
    let sn_js_pos = html
        .find("assets/js/session.js")
        .expect("session.html 必须引入 session.js");
    assert!(
        sn_md_pos < sn_js_pos,
        "session.html 中 markdown.js 必须在 session.js 之前加载"
    );

    assert!(
        !md_js.contains(".innerHTML") && !md_js.contains(".insertAdjacentHTML"),
        "markdown.js 严禁使用 .innerHTML / .insertAdjacentHTML"
    );
    assert!(
        !md_js.contains("(?<"),
        "markdown.js 严禁使用 ES2018 lookbehind（兼容 macOS 13.0–13.2 WKWebView）"
    );
    assert!(
        !md_css.contains('#') && !md_css.contains("rgb(") && !md_css.contains("rgba("),
        "markdown.css 严禁裸写色值，必须全部引用 tokens.css 变量"
    );
    assert!(
        overlay_js.contains("rc-update__notes rc-md")
            && app_js.contains("rc-modal__notes rc-md")
            && overlay_js.contains("RCMarkdown")
            && app_js.contains("RCMarkdown")
            && js.contains("RCMarkdown"),
        "三个更新弹窗均必须接入 .rc-md 容器与 RCMarkdown.renderTo"
    );
    assert!(
        overlay_css.contains(".rc-update__notes")
            && main_css.contains(".rc-modal__notes")
            && css.contains(".sn-update-notes"),
        "三个更新弹窗说明容器样式应保留"
    );

    assert!(
        css.contains(".sn-modal-backdrop[hidden]") && css.contains("display: none;"),
        "session.css 必须确保 .sn-modal-backdrop[hidden] 隐藏弹窗"
    );
    assert!(
        css.contains("z-index: 9200;")
            && css.contains("z-index: 8120;")
            && css.contains("z-index: 8110;")
            && css.contains("z-index: 8100;")
            && css.contains("z-index: 8000;"),
        "session.css 层级顺序应保持 modal(9200) > nested(8120) > submenu(8110) > popover(8100) > fullscreen(8000)"
    );

    assert!(
        !js.contains("closeAllPopovers"),
        "session.js 严禁调用不存在的 closeAllPopovers()"
    );
    assert!(
        js.contains("closePopover();") && js.contains("Bridge.triggerRemoteUpdate("),
        "session.js 必须调用 closePopover() 与 Bridge.triggerRemoteUpdate()"
    );
    assert!(
        bridge.contains("invoke(\"trigger_remote_update\""),
        "bridge.js 必须透传 trigger_remote_update IPC"
    );
}

#[test]
fn remote_update_menu_and_modal_flow_passes_in_node_dom_harness() {
    let ui = ui_dir();
    let script = r########"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "session.html"), "utf8");
const bridgeCode = fs.readFileSync(path.join(uiDir, "assets/js/bridge.js"), "utf8");
const markdownCode = fs.readFileSync(path.join(uiDir, "assets/js/markdown.js"), "utf8");
const sessionScriptPaths = [...html.matchAll(/<script\s+src="(assets\/js\/session(?:-[^"]+)?\.js)"/g)].map((m) => m[1]);
assert(
  sessionScriptPaths.length > 0 && sessionScriptPaths[sessionScriptPaths.length - 1] === "assets/js/session.js",
  "session.html 必须按序加载 session*.js 且以 assets/js/session.js 结尾"
);
const sessionScripts = sessionScriptPaths.map((rel) => ({
  rel,
  code: fs.readFileSync(path.join(uiDir, rel), "utf8"),
}));

function runScenario({ initialCachedRelease, checkUpdatesRelease }) {
  function makeClassList() {
    const set = new Set();
    return {
      _set: set,
      add: (...cs) => cs.forEach((c) => { if (c) set.add(c); }),
      remove: (...cs) => cs.forEach((c) => set.delete(c)),
      toggle: (c, force) =>
        force === undefined
          ? set.has(c)
            ? set.delete(c)
            : set.add(c)
          : force
            ? set.add(c)
            : set.delete(c),
      contains: (c) => set.has(c),
    };
  }
  function makeEl(id, tag = "div", hidden = false) {
    const listeners = {};
    const attrs = {};
    if (id) attrs.id = id;
    let _text = "";
    const el = {
      nodeType: 1,
      tagName: tag.toUpperCase(),
      hidden,
      disabled: false,
      checked: false,
      value: "",
      title: "",
      style: {},
      dataset: {},
      classList: makeClassList(),
      children: [],
      parentNode: null,
      ownerDocument: null,
      get id() {
        return attrs.id || "";
      },
      set id(v) {
        attrs.id = String(v);
      },
      get className() {
        return Array.from(el.classList._set).join(" ");
      },
      set className(v) {
        el.classList._set.clear();
        String(v || "").split(/\s+/).filter(Boolean).forEach((c) => el.classList._set.add(c));
      },
      get textContent() {
        if (el.children.length > 0) {
          return el.children.map((c) => c.textContent).join("");
        }
        return _text;
      },
      set textContent(v) {
        _text = v == null ? "" : String(v);
        el.children = [];
      },
      get firstChild() {
        return el.children[0] || null;
      },
      addEventListener(ev, fn) {
        (listeners[ev] = listeners[ev] || []).push(fn);
      },
      removeEventListener(ev, fn) {
        listeners[ev] = (listeners[ev] || []).filter((f) => f !== fn);
      },
      dispatchEvent(ev) {
        ev.target = ev.target || el;
        ev.preventDefault = ev.preventDefault || (() => {});
        ev.stopPropagation = ev.stopPropagation || (() => {});
        for (const fn of listeners[ev.type] || []) fn(ev);
      },
      click() {
        el.dispatchEvent({ type: "click" });
      },
      setAttribute(k, v) {
        attrs[k] = String(v);
        if (k === "class") el.className = v;
        if (k === "id") attrs.id = String(v);
      },
      getAttribute(k) {
        return attrs[k] !== undefined ? attrs[k] : null;
      },
      removeAttribute(k) {
        delete attrs[k];
      },
      querySelectorAll(sel) {
        const out = [];
        const matchSingle = (node, s) => {
          if (node.nodeType !== 1) return false;
          if (s.startsWith("#")) return node.id === s.slice(1);
          if (s.startsWith(".")) return node.classList.contains(s.slice(1));
          return node.tagName === s.toUpperCase();
        };
        const walk = (n) => {
          for (const c of n.children || []) {
            if (matchSingle(c, sel)) out.push(c);
            walk(c);
          }
        };
        walk(el);
        return out;
      },
      querySelector(sel) {
        return el.querySelectorAll(sel)[0] || null;
      },
      closest() {
        return null;
      },
      contains(other) {
        if (other === el) return true;
        return el.children.some((c) => typeof c.contains === "function" && c.contains(other));
      },
      appendChild(c) {
        if (c && c.nodeType === 11) {
          for (const ch of [...c.children]) el.appendChild(ch);
          return c;
        }
        c.parentNode = el;
        el.children.push(c);
        return c;
      },
      removeChild(c) {
        el.children = el.children.filter((x) => x !== c);
        c.parentNode = null;
        return c;
      },
      insertBefore(c) {
        if (c && c.nodeType === 11) {
          for (const ch of [...c.children].reverse()) el.insertBefore(ch);
          return c;
        }
        c.parentNode = el;
        el.children.unshift(c);
        return c;
      },
      getBoundingClientRect() {
        return { left: 0, top: 0, right: 1000, bottom: 700, width: 1000, height: 700 };
      },
      offsetWidth: 240,
      offsetHeight: 200,
      focus() {},
    };
    return el;
  }

  const byId = {};
  const tagRe = /<([a-zA-Z0-9-]+)([^>]*)>/g;
  let m;
  while ((m = tagRe.exec(html)) !== null) {
    const tag = m[1];
    const attrsStr = m[2];
    const idM = /\bid="([^"]+)"/.exec(attrsStr);
    if (idM) {
      const hidden = /\bhidden\b/.test(attrsStr);
      const el = makeEl(idM[1], tag, hidden);
      const subM = /\bdata-submenu="([^"]+)"/.exec(attrsStr);
      if (subM) el.setAttribute("data-submenu", subM[1]);
      byId[idM[1]] = el;
    }
  }
  byId["screen-tab"].appendChild(byId["screen-name"]);
  byId["control-menu"].querySelectorAll = (sel) =>
    sel === ".sn-menu__item" ? [byId["menu-more"]] : [];
  byId["more-menu"].appendChild(byId["btn-menu-remote-update"]);

  const invoked = [];
  const eventHandlers = {};
  const hostVersionResp = {
    version: "0.1.30",
    os: "macos",
    arch: "arm64",
    isOwnerSession: true,
    updateCapable: true,
    serviceInstalled: true,
  };
  let cachedRel = initialCachedRelease;
  let checkRel = checkUpdatesRelease;

  const documentObj = {
    readyState: "complete",
    body: makeEl("body", "body"),
    documentElement: makeEl("html", "html"),
    getElementById: (id) => byId[id] || null,
    querySelector: () => null,
    querySelectorAll: () => [],
    createElement: (tag) => {
      const n = makeEl("", tag);
      n.ownerDocument = documentObj;
      return n;
    },
    createElementNS: (_ns, tag) => {
      const n = makeEl("", tag);
      n.ownerDocument = documentObj;
      return n;
    },
    createTextNode: (txt) => ({
      nodeType: 3,
      textContent: txt == null ? "" : String(txt),
      parentNode: null,
    }),
    createDocumentFragment: () => {
      const frag = {
        nodeType: 11,
        children: [],
        appendChild(c) {
          if (c && c.nodeType === 11) {
            for (const ch of [...c.children]) frag.appendChild(ch);
            return c;
          }
          c.parentNode = frag;
          frag.children.push(c);
          return c;
        },
      };
      return frag;
    },
    addEventListener: () => {},
    removeEventListener: () => {},
  };
  Object.values(byId).forEach((el) => {
    el.ownerDocument = documentObj;
  });

  const windowObj = {
    location: { search: "", hash: "" },
    innerWidth: 1280,
    innerHeight: 800,
    devicePixelRatio: 2,
    document: documentObj,
    navigator: { platform: "MacIntel", clipboard: {} },
    localStorage: { getItem: () => null, setItem: () => {} },
    performance: { now: () => Date.now() },
    getComputedStyle: () => ({ lineHeight: "20px" }),
    setTimeout: () => 1,
    clearTimeout: () => {},
    setInterval: () => 1,
    clearInterval: () => {},
    requestAnimationFrame: () => 1,
    cancelAnimationFrame: () => {},
    addEventListener: () => {},
    removeEventListener: () => {},
    __TAURI__: {
      core: {
        invoke: (cmd, args) => {
          invoked.push({ cmd, args });
          if (cmd === "get_session_host_version") return Promise.resolve(hostVersionResp);
          if (cmd === "get_cached_release") return Promise.resolve(cachedRel);
          if (cmd === "check_for_updates") return Promise.resolve({ release: checkRel });
          if (cmd === "trigger_remote_update") return Promise.resolve(hostVersionResp);
          if (cmd === "get_app_prefs") return Promise.resolve({});
          if (cmd === "get_active_session_info") return Promise.resolve({ active: true });
          return Promise.resolve(null);
        },
      },
      event: {
        listen: (name, cb) => {
          eventHandlers[name] = cb;
          return Promise.resolve(() => {});
        },
      },
    },
  };
  windowObj.window = windowObj;
  windowObj.self = windowObj;
  const ctx = vm.createContext(
    Object.assign({}, windowObj, {
      console,
      Promise,
      URL,
      URLSearchParams,
      Date,
      Math,
      Number,
      String,
      Boolean,
      Array,
      Object,
      Error,
      RegExp,
      parseInt,
      parseFloat,
      isFinite,
    })
  );
  vm.runInContext(bridgeCode, ctx);
  vm.runInContext(markdownCode, ctx);
  for (const s of sessionScripts) {
    vm.runInContext(s.code, ctx, { filename: s.rel });
  }

  return {
    byId,
    invoked,
    eventHandlers,
    setCachedRel: (v) => {
      cachedRel = v;
    },
    setCheckRel: (v) => {
      checkRel = v;
    },
  };
}

(async () => {
  // 1) 控制中心 -> 更多 -> 升级被控端 正常链路 + Markdown DOM 渲染
  const s1 = runScenario({
    initialCachedRelease: { version: "0.1.32", notes: "修复菜单点击无响应" },
    checkUpdatesRelease: { version: "0.1.32", notes: "修复菜单点击无响应" },
  });
  await new Promise((r) => setTimeout(r, 30));
  assert.strictEqual(s1.byId["btn-menu-remote-update"].hidden, false);
  assert.strictEqual(s1.byId["menu-remote-update-label"].textContent, "升级被控端至 v0.1.32");

  s1.byId["btn-control-center"].click();
  assert.strictEqual(s1.byId["control-menu"].hidden, false);
  s1.byId["menu-more"].click();
  assert.strictEqual(s1.byId["more-menu"].hidden, false);
  s1.byId["btn-menu-remote-update"].click();

  assert.strictEqual(s1.byId["control-menu"].hidden, true);
  assert.strictEqual(s1.byId["more-menu"].hidden, true);
  assert.strictEqual(s1.byId["remote-update-modal-backdrop"].hidden, false);
  assert.strictEqual(s1.byId["remote-update-ver-pill"].textContent, "v0.1.30 → v0.1.32");
  assert.strictEqual(s1.byId["remote-update-notes"].children[0].tagName, "P");
  assert.strictEqual(s1.byId["remote-update-notes"].textContent, "修复菜单点击无响应");

  s1.byId["btn-remote-update-confirm"].click();
  await new Promise((r) => setTimeout(r, 10));
  const trig1 = s1.invoked.filter((x) => x.cmd === "trigger_remote_update");
  assert.strictEqual(trig1.length, 1);
  assert.strictEqual(trig1[0].args.targetVersion, "0.1.32");

  // 2) 竞态兜底：latestRelease 暂为空但 targetVersion 存在时仍可打开并回退 checkForUpdates 补齐
  const s2 = runScenario({ initialCachedRelease: null, checkUpdatesRelease: null });
  await new Promise((r) => setTimeout(r, 30));
  s2.eventHandlers["session://update"]({
    payload: {
      kind: "remote_update_status",
      data: { stage: "failed", targetVersion: "0.1.33", error: "transient", progressPct: 0 },
    },
  });
  assert.strictEqual(s2.byId["btn-menu-remote-update"].hidden, false);
  s2.setCheckRel({ version: "0.1.33", notes: "from checkForUpdates" });
  s2.invoked.length = 0;

  s2.byId["btn-control-center"].click();
  s2.byId["menu-more"].click();
  s2.byId["btn-menu-remote-update"].click();
  assert.strictEqual(s2.byId["remote-update-modal-backdrop"].hidden, false);
  assert.strictEqual(s2.byId["remote-update-ver-pill"].textContent, "v0.1.30 → v0.1.33");
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(s2.byId["remote-update-notes"].textContent, "from checkForUpdates");

  s2.byId["btn-remote-update-confirm"].click();
  await new Promise((r) => setTimeout(r, 10));
  const trig2 = s2.invoked.filter((x) => x.cmd === "trigger_remote_update");
  assert.strictEqual(trig2.length, 1);
  assert.strictEqual(trig2[0].args.targetVersion, "0.1.33");

  // 3) 即使 latestRelease 始终未补齐，只要有 targetVersion 也能触发 triggerRemoteUpdate
  const s3 = runScenario({ initialCachedRelease: null, checkUpdatesRelease: null });
  await new Promise((r) => setTimeout(r, 30));
  s3.eventHandlers["session://update"]({
    payload: {
      kind: "remote_update_status",
      data: { stage: "failed", targetVersion: "0.1.35", error: "transient", progressPct: 0 },
    },
  });
  s3.invoked.length = 0;
  s3.byId["btn-remote-update"].click();
  assert.strictEqual(s3.byId["remote-update-modal-backdrop"].hidden, false);
  assert.strictEqual(s3.byId["remote-update-notes"].hidden, true);
  s3.byId["btn-remote-update-confirm"].click();
  await new Promise((r) => setTimeout(r, 10));
  const trig3 = s3.invoked.filter((x) => x.cmd === "trigger_remote_update");
  assert.strictEqual(trig3.length, 1);
  assert.strictEqual(trig3[0].args.targetVersion, "0.1.35");

  // 4) 会话升级弹窗渲染 GitHub Release Markdown + XSS 惰性化
  const s4 = runScenario({
    initialCachedRelease: {
      version: "0.1.36",
      notes: [
        "## 更新亮点",
        "- 支持 **安全渲染** 与 `allow_remote_control`",
        "- [发布页](https://github.com/TokenBoom/rabbitcontrol-macos/releases)",
        "- [恶意](javascript:alert(1)) <script>alert(1)</script><img src=x onerror=alert(1)>",
      ].join("\n"),
    },
    checkUpdatesRelease: null,
  });
  await new Promise((r) => setTimeout(r, 30));
  s4.byId["btn-remote-update"].click();
  const snNotes = s4.byId["remote-update-notes"];
  assert.strictEqual(snNotes.hidden, false);
  assert.strictEqual(snNotes.querySelectorAll("h2").length, 1);
  assert.strictEqual(snNotes.querySelectorAll("ul").length, 1);
  assert.strictEqual(snNotes.querySelectorAll("strong").length, 1);
  assert.strictEqual(snNotes.querySelectorAll("code").length, 1);
  assert.strictEqual(snNotes.querySelectorAll("a").length, 1);
  assert.strictEqual(
    snNotes.querySelector("a").getAttribute("href"),
    "https://github.com/TokenBoom/rabbitcontrol-macos/releases"
  );
  assert.strictEqual(snNotes.querySelectorAll("script").length, 0);
  assert.strictEqual(snNotes.querySelectorAll("img").length, 0);
  assert.ok(snNotes.textContent.includes("<script>alert(1)</script>"));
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
        "Node DOM 行为测试失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn markdown_renderer_and_all_three_update_modals_render_safely() {
    let ui = ui_dir();
    let script = r########"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;
const RCMarkdown = require(path.join(uiDir, "assets/js/markdown.js"));

function makeMockDom(initialHtml = "") {
  class MockEl {
    constructor(tag = "div") {
      this.nodeType = 1;
      this.tagName = tag.toUpperCase();
      this.attributes = {};
      this.children = [];
      this.parentNode = null;
      this.ownerDocument = null;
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
        add: (...cs) => cs.forEach((c) => { if (c) this.classList._set.add(c); }),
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
    set className(v) {
      this.classList._set = new Set(String(v || "").split(/\s+/).filter(Boolean));
    }
    get firstChild() { return this.children[0] || null; }
    get textContent() {
      if (this.children.length > 0) return this.children.map((c) => c.textContent).join("");
      return this._text;
    }
    set textContent(v) {
      this._text = v == null ? "" : String(v);
      this.children = [];
    }
    setAttribute(k, v) {
      this.attributes[k] = String(v);
      if (k === "class") this.className = v;
      if (k === "id") this.attributes.id = String(v);
    }
    setAttributeNS(_ns, k, v) { this.setAttribute(k, v); }
    getAttribute(k) {
      return Object.prototype.hasOwnProperty.call(this.attributes, k) ? this.attributes[k] : null;
    }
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
      ev.stopPropagation = () => { stopped = true; };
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
        if (el.nodeType !== 1) return false;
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
        for (const c of n.children || []) {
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
  const documentObj = {
    readyState: "complete",
    hidden: false,
    body,
    documentElement: docEl,
    getElementById: (id) => byId.get(id) || null,
    querySelector: (sel) => {
      if (sel.startsWith("#") && !sel.includes(" ")) return byId.get(sel.slice(1)) || null;
      return body.querySelector(sel);
    },
    querySelectorAll: (sel) => body.querySelectorAll(sel),
    createElement: (tag) => {
      const el = new MockEl(tag);
      el.ownerDocument = documentObj;
      return el;
    },
    createElementNS: (_ns, tag) => {
      const el = new MockEl(tag);
      el.ownerDocument = documentObj;
      return el;
    },
    createTextNode: (txt) => ({
      nodeType: 3,
      textContent: txt == null ? "" : String(txt),
      parentNode: null,
    }),
    createDocumentFragment: () => ({
      nodeType: 11,
      children: [],
      appendChild(c) {
        if (c && c.nodeType === 11) {
          for (const ch of [...c.children]) this.appendChild(ch);
          return c;
        }
        c.parentNode = this;
        this.children.push(c);
        return c;
      },
    }),
    addEventListener: () => {},
    removeEventListener: () => {},
  };
  body.ownerDocument = documentObj;
  docEl.ownerDocument = documentObj;

  if (initialHtml) {
    const tagRe = /<([a-zA-Z0-9-]+)([^>]*)>/g;
    let m;
    while ((m = tagRe.exec(initialHtml)) !== null) {
      const el = documentObj.createElement(m[1]);
      const attrsStr = m[2];
      const idM = /\bid="([^"]+)"/.exec(attrsStr);
      if (idM && !byId.has(idM[1])) {
        el.id = idM[1];
        if (/\bhidden\b/.test(attrsStr)) el.hidden = true;
        const clsM = /\bclass="([^"]+)"/.exec(attrsStr);
        if (clsM) el.className = clsM[1];
        byId.set(idM[1], el);
        body.appendChild(el);
      }
    }
  }
  return { MockEl, byId, body, documentObj };
}

// 1) markdown.js 纯单测
{
  const { documentObj } = makeMockDom();
  const root = documentObj.createElement("div");

  const sample = [
    "# 一级标题",
    "## 二级标题",
    "### 三级标题",
    "#### 四级标题",
    "##### 五级标题",
    "###### 六级标题 ##",
    "",
    "第一行单换行",
    "第二行保留 **加粗** 与 支持__词边界__加粗，但保留 allow_remote_control 与 foo__bar__baz 和 `**字面量**`。",
    "",
    "- 顶层项 A",
    "  - 嵌套项 A1",
    "  * 嵌套项 A2",
    "+ 顶层项 B",
    "",
    "1. 有序一",
    "   1. 嵌套有序",
    "2. 有序二",
    "",
    "```rust",
    "fn main() { let x = \"**not bold**\"; }",
    "```",
    "",
    "[安全链接](https://github.com/TokenBoom/rabbitcontrol-macos)",
    "[带路径AT](https://github.com/@tokenboom)",
    "[欺骗Host](https://trusted.com@evil.com/path)",
    "[带密码URL](https://user:pass@evil.com/)",
    "[JS注入](javascript:alert(1))",
    "[JS大写](JAVASCRIPT:alert(1))",
    "[Data注入](data:text/html,<script>alert(1)</script>)",
    "[明文HTTP](http://example.com)",
    "[协议相对](//evil.example.com/a)",
    "[畸形](not a url)",
    "<script>alert('xss')</script><img src=x onerror=\"alert(1)\">",
    "",
    "硬换行反斜杠\\",
    "转义反斜杠\\\\",
    "尾部两空格  ",
    "末行保留反斜杠\\",
    "",
    "```sh",
    "echo unclosed fence at EOF",
  ].join("\n");

  RCMarkdown.renderTo(root, sample);

  for (let lvl = 1; lvl <= 6; lvl += 1) {
    assert.strictEqual(root.querySelectorAll("h" + lvl).length, 1, `缺少 h${lvl}`);
  }
  assert.strictEqual(root.querySelector("h6").textContent, "六级标题");

  // 段落单换行保留 <br>
  const paragraphs = root.querySelectorAll("p");
  const firstP = paragraphs[0];
  assert.ok(firstP.querySelectorAll("br").length >= 1, "单换行应生成 <br>");

  // 尾部 \ vs \\ 与两空格硬换行测试
  const hardBreakP = paragraphs[paragraphs.length - 1];
  assert.strictEqual(hardBreakP.querySelectorAll("br").length, 3);
  assert.strictEqual(
    hardBreakP.textContent,
    "硬换行反斜杠转义反斜杠\\尾部两空格末行保留反斜杠\\"
  );

  // 粗体与词边界下划线
  const strongTexts = root.querySelectorAll("strong").map((el) => el.textContent);
  assert.deepStrictEqual(strongTexts, ["加粗", "词边界"]);
  assert.ok(firstP.textContent.includes("allow_remote_control"));
  assert.ok(firstP.textContent.includes("foo__bar__baz"));

  // 内联代码保留原始 Markdown 符号
  const inlineCodes = root
    .querySelectorAll("code")
    .filter((c) => c.classList.contains("rc-md__inline-code"))
    .map((c) => c.textContent);
  assert.deepStrictEqual(inlineCodes, ["**字面量**"]);

  // 列表与 1 级嵌套
  const uls = root.querySelectorAll("ul");
  assert.strictEqual(uls.length, 2, "应包含 1 个外层 ul 与 1 个嵌套 ul");
  const ols = root.querySelectorAll("ol");
  assert.strictEqual(ols.length, 2, "应包含 1 个外层 ol 与 1 个嵌套 ol");

  // 代码块（含未闭合围栏）
  const pres = root.querySelectorAll("pre");
  assert.strictEqual(pres.length, 2);
  assert.strictEqual(pres[0].querySelector("code").getAttribute("data-lang"), "rust");
  assert.ok(pres[0].textContent.includes("**not bold**"));
  assert.strictEqual(pres[1].querySelector("code").getAttribute("data-lang"), "sh");
  assert.ok(pres[1].textContent.includes("echo unclosed fence at EOF"));

  // 仅无 userinfo 的 https: 放行，其余链接与原始 HTML 均回退为纯文本
  const links = root.querySelectorAll("a");
  assert.strictEqual(links.length, 2);
  assert.strictEqual(
    links[0].getAttribute("href"),
    "https://github.com/TokenBoom/rabbitcontrol-macos"
  );
  assert.strictEqual(links[1].getAttribute("href"), "https://github.com/@tokenboom");
  assert.strictEqual(links[0].getAttribute("target"), "_blank");
  assert.strictEqual(links[0].getAttribute("rel"), "noopener noreferrer");
  assert.strictEqual(root.querySelectorAll("script").length, 0);
  assert.strictEqual(root.querySelectorAll("img").length, 0);
  assert.ok(root.textContent.includes("https://trusted.com@evil.com/path"));
  assert.ok(root.textContent.includes("https://user:pass@evil.com/"));
  assert.ok(root.textContent.includes("javascript:alert(1)"));
  assert.ok(root.textContent.includes("<script>alert('xss')</script>"));
}

const xssReleaseNotes = [
  "## v0.2.7 更新日志",
  "- 新增 **Markdown 更新日志** 渲染与 `rc-md` 样式",
  "  - 支持 [官网](https://rabbitcontrol.org/docs) 安全外链",
  "- 拦截 [XSS](javascript:alert(1)) 与 [HTTP](http://insecure.example.com)",
  "",
  "第1行",
  "第2行",
  "",
  "<img src=x onerror=alert(1)><script>evil()</script>",
].join("\n");

function assertModalRenderedSafely(notesEl, expectedBaseClass) {
  assert.ok(notesEl, "未找到更新说明节点");
  assert.strictEqual(notesEl.tagName, "DIV");
  assert.strictEqual(notesEl.hidden, false);
  assert.ok(notesEl.classList.contains(expectedBaseClass));
  assert.ok(notesEl.classList.contains("rc-md"));
  assert.strictEqual(notesEl.querySelectorAll("h2").length, 1);
  assert.strictEqual(notesEl.querySelectorAll("strong").length, 1);
  assert.strictEqual(notesEl.querySelectorAll("code").length, 1);
  assert.strictEqual(notesEl.querySelectorAll("ul").length, 2);
  assert.ok(notesEl.querySelectorAll("br").length >= 1);
  const anchors = notesEl.querySelectorAll("a");
  assert.strictEqual(anchors.length, 1);
  assert.strictEqual(anchors[0].getAttribute("href"), "https://rabbitcontrol.org/docs");
  assert.strictEqual(notesEl.querySelectorAll("script").length, 0);
  assert.strictEqual(notesEl.querySelectorAll("img").length, 0);
  assert.ok(notesEl.textContent.includes("<img src=x onerror=alert(1)>"));
}

// 2) overlay.js 本地更新弹窗（「发现新版本」）
(async () => {
  const indexHtml = fs.readFileSync(path.join(uiDir, "index.html"), "utf8");
  const bridgeCode = fs.readFileSync(path.join(uiDir, "assets/js/bridge.js"), "utf8");
  const markdownCode = fs.readFileSync(path.join(uiDir, "assets/js/markdown.js"), "utf8");
  const overlayScriptPaths = [...indexHtml.matchAll(/<script\s+src="(assets\/js\/overlay(?:-[^"]+)?\.js)"/g)].map((m) => m[1]);
  assert(
    overlayScriptPaths.length > 0 && overlayScriptPaths[overlayScriptPaths.length - 1] === "assets/js/overlay.js",
    "index.html 必须按序加载 overlay*.js 且以 assets/js/overlay.js 结尾"
  );
  const overlayScripts = overlayScriptPaths.map((rel) => ({
    rel,
    code: fs.readFileSync(path.join(uiDir, rel), "utf8"),
  }));
  const mockCode = fs.readFileSync(path.join(uiDir, "assets/js/mock.js"), "utf8");
  const appScriptPaths = [...indexHtml.matchAll(/<script\s+src="(assets\/js\/app(?:-[^"]+)?\.js)"/g)].map((m) => m[1]);
  assert(
    appScriptPaths.length > 0 && appScriptPaths[appScriptPaths.length - 1] === "assets/js/app.js",
    "index.html 必须按序加载 app*.js 且以 assets/js/app.js 结尾"
  );
  const appScripts = appScriptPaths.map((rel) => ({
    rel,
    code: fs.readFileSync(path.join(uiDir, rel), "utf8"),
  }));

  const domOverlay = makeMockDom(indexHtml);
  const winOverlay = {
    location: { search: "", hash: "" },
    innerWidth: 1200,
    innerHeight: 800,
    document: domOverlay.documentObj,
    navigator: { platform: "MacIntel", clipboard: {} },
    localStorage: { getItem: () => null, setItem: () => {} },
    setTimeout: () => 1,
    clearTimeout: () => {},
    addEventListener: () => {},
    removeEventListener: () => {},
    __TAURI__: {
      core: {
        invoke: (cmd) => {
          if (cmd === "check_for_updates") {
            return Promise.resolve({
              currentVersion: "0.2.6",
              latestVersion: "0.2.7",
              hasUpdate: true,
              arch: "arm64",
              release: { version: "0.2.7", notes: xssReleaseNotes },
              selectedAsset: { sha256: "abc", size: 1024 },
            });
          }
          return Promise.resolve(null);
        },
      },
      event: { listen: () => Promise.resolve(() => {}) },
    },
  };
  winOverlay.window = winOverlay;
  const ctxOverlay = vm.createContext(
    Object.assign({}, winOverlay, {
      console,
      Promise,
      URL,
      URLSearchParams,
      Date,
      Number,
      String,
      Boolean,
      Array,
      Object,
      Math,
      RegExp,
      Error,
      parseInt,
      parseFloat,
      isFinite,
    })
  );
  vm.runInContext(bridgeCode, ctxOverlay);
  vm.runInContext(markdownCode, ctxOverlay);
  for (const s of overlayScripts) {
    vm.runInContext(s.code, ctxOverlay, { filename: s.rel });
  }

  ctxOverlay.window.RCOverlay.openUpdateDialog();
  await new Promise((r) => setTimeout(r, 20));
  const localNotes = domOverlay.body.querySelector(".rc-update__notes");
  assertModalRenderedSafely(localNotes, "rc-update__notes");

  // 3) app.js 主窗口后台远程升级弹窗（「远程升级「…」」）
  const domApp = makeMockDom(indexHtml);
  const ensureChild = (pId, cId) => {
    const p = domApp.byId.get(pId);
    const c = domApp.byId.get(cId);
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

  const winApp = {
    location: { search: "", hash: "" },
    innerWidth: 1200,
    innerHeight: 800,
    document: domApp.documentObj,
    navigator: { platform: "MacIntel", clipboard: {} },
    localStorage: { getItem: () => null, setItem: () => {} },
    setTimeout: () => 1,
    clearTimeout: () => {},
    setInterval: () => 1,
    clearInterval: () => {},
    requestAnimationFrame: (fn) => { if (typeof fn === "function") fn(); return 1; },
    cancelAnimationFrame: () => {},
    getComputedStyle: () => ({ lineHeight: "20px" }),
    addEventListener: () => {},
    removeEventListener: () => {},
    __TAURI__: {
      core: {
        invoke: (cmd) => {
          if (cmd === "get_gate_status") {
            return Promise.resolve({ gate: "authenticated", serverConfigured: true, loggedIn: true });
          }
          if (cmd === "list_my_devices") {
            return Promise.resolve([
              {
                deviceId: "mac-local",
                name: "Local Mac",
                os: "macos",
                isLocal: true,
                online: true,
                allowRemoteControl: true,
                appVersion: "0.2.6",
              },
              {
                deviceId: "mac-remote",
                name: "Office Mac",
                os: "macos",
                isLocal: false,
                online: true,
                allowRemoteControl: true,
                appVersion: "0.2.6",
              },
            ]);
          }
          if (cmd === "get_cached_release") {
            return Promise.resolve({ version: "0.2.7", notes: xssReleaseNotes });
          }
          if (cmd === "check_for_updates") {
            return Promise.resolve({
              currentVersion: "0.2.6",
              latestVersion: "0.2.7",
              hasUpdate: true,
              release: { version: "0.2.7", notes: xssReleaseNotes },
            });
          }
          if (cmd === "get_host_status") return Promise.resolve({ running: false, deviceCode: "111 222 333" });
          if (cmd === "get_server_config") return Promise.resolve({ configured: true });
          if (cmd === "get_app_prefs") return Promise.resolve({});
          if (cmd === "get_general_prefs") return Promise.resolve({});
          if (cmd === "get_security_prefs") return Promise.resolve({});
          if (cmd === "get_app_info") return Promise.resolve({ version: "0.2.6", arch: "arm64" });
          if (cmd === "check_permissions") return Promise.resolve({ platformSupported: true, hostReady: true, allGranted: true });
          if (cmd === "list_lan_devices") return Promise.resolve([]);
          if (cmd === "get_device_snapshots") return Promise.resolve({});
          if (cmd === "get_active_session_info") return Promise.resolve({ active: false });
          if (cmd === "get_client_lock_status") return Promise.resolve({ locked: false, hasPassword: false });
          return Promise.resolve(null);
        },
      },
      event: { listen: () => Promise.resolve(() => {}) },
    },
  };
  winApp.window = winApp;
  const ctxApp = vm.createContext(
    Object.assign({}, winApp, {
      CustomEvent: function (name, opts) { this.type = name; this.detail = opts && opts.detail; },
      console,
      Promise,
      URL,
      URLSearchParams,
      Date,
      Number,
      String,
      Boolean,
      Array,
      Object,
      Math,
      RegExp,
      Error,
      parseInt,
      parseFloat,
      isFinite,
    })
  );
  vm.runInContext(mockCode, ctxApp);
  vm.runInContext(bridgeCode, ctxApp);
  vm.runInContext(markdownCode, ctxApp);
  for (const s of overlayScripts) {
    vm.runInContext(s.code, ctxApp, { filename: s.rel });
  }
  for (const s of appScripts) {
    vm.runInContext(s.code, ctxApp, { filename: s.rel });
  }

  await new Promise((r) => setTimeout(r, 40));
  const sidebarRow = domApp.byId.get("sidebarDevices").querySelector(".sidebar__row");
  assert.ok(sidebarRow, "侧栏应包含可远控的 macOS 设备行");
  sidebarRow.click();
  await new Promise((r) => setTimeout(r, 20));
  const updBtn = domApp.byId.get("titlebarContext").querySelector(".titlebar__update-btn");
  assert.ok(updBtn, "P1 顶栏应出现远程升级按钮");
  updBtn.click();
  await new Promise((r) => setTimeout(r, 30));
  const appNotes = domApp.body.querySelector(".rc-modal__notes");
  assertModalRenderedSafely(appNotes, "rc-modal__notes");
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
        .expect("执行 node Markdown 校验脚本失败（需安装 Node.js）");
    assert!(
        out.status.success(),
        "Markdown 与三弹窗 Node 回归测试失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
