//! 远控会话「控制中心 → 更多 → 升级被控端」全链路静态契约与 DOM 行为回归测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn remote_update_html_css_js_contracts_hold() {
    let ui = ui_dir();
    let html = std::fs::read_to_string(ui.join("session.html")).expect("读取 session.html");
    let css =
        std::fs::read_to_string(ui.join("assets/css/pages/session.css")).expect("读取 session.css");
    let js = std::fs::read_to_string(ui.join("assets/js/session.js")).expect("读取 session.js");
    let bridge = std::fs::read_to_string(ui.join("assets/js/bridge.js")).expect("读取 bridge.js");

    for id in [
        "id=\"more-menu\"",
        "id=\"btn-menu-remote-update\"",
        "id=\"btn-remote-update\"",
        "id=\"remote-update-modal-backdrop\"",
        "id=\"btn-remote-update-confirm\"",
        "id=\"btn-remote-update-cancel\"",
        "id=\"btn-remote-update-close\"",
    ] {
        assert!(html.contains(id), "session.html 缺少 {id}");
    }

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
    let script = r#"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "session.html"), "utf8");
const bridgeCode = fs.readFileSync(path.join(uiDir, "assets/js/bridge.js"), "utf8");
const sessionCode = fs.readFileSync(path.join(uiDir, "assets/js/session.js"), "utf8");

function runScenario({ initialCachedRelease, checkUpdatesRelease }) {
  function makeClassList() {
    const set = new Set();
    return {
      add: (...cs) => cs.forEach((c) => set.add(c)),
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
    const el = {
      id,
      tagName: tag.toUpperCase(),
      hidden,
      disabled: false,
      checked: false,
      value: "",
      textContent: "",
      title: "",
      style: {},
      dataset: {},
      classList: makeClassList(),
      children: [],
      parentNode: null,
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
      },
      getAttribute(k) {
        return attrs[k] !== undefined ? attrs[k] : null;
      },
      removeAttribute(k) {
        delete attrs[k];
      },
      querySelector() {
        return null;
      },
      querySelectorAll() {
        return [];
      },
      closest() {
        return null;
      },
      contains(other) {
        if (other === el) return true;
        return el.children.some((c) => c.contains(other));
      },
      appendChild(c) {
        c.parentNode = el;
        el.children.push(c);
        return c;
      },
      removeChild(c) {
        el.children = el.children.filter((x) => x !== c);
        return c;
      },
      insertBefore(c) {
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
    createElement: (tag) => makeEl("", tag),
    createElementNS: (_ns, tag) => makeEl("", tag),
    addEventListener: () => {},
    removeEventListener: () => {},
  };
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
  vm.runInContext(sessionCode, ctx);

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
  // 1) 控制中心 -> 更多 -> 升级被控端 正常链路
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
  s3.byId["btn-remote-update-confirm"].click();
  await new Promise((r) => setTimeout(r, 10));
  const trig3 = s3.invoked.filter((x) => x.cmd === "trigger_remote_update");
  assert.strictEqual(trig3.length, 1);
  assert.strictEqual(trig3[0].args.targetVersion, "0.1.35");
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
