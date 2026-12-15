use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn still_refinement_30m_policy_reconnect_and_out_of_order_rollback_in_node_dom_harness() {
    let ui = ui_dir();
    let script = r#"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;
const html = fs.readFileSync(path.join(uiDir, "session.html"), "utf8");
const scriptMatches = [...html.matchAll(/<script\s+src="([^"]+)"><\/script>/g)];
const sessionScripts = scriptMatches
  .map((m) => m[1])
  .filter((rel) => !rel.endsWith("/bridge.js") && rel !== "assets/js/bridge.js")
  .map((rel) => ({ rel, code: fs.readFileSync(path.join(uiDir, rel), "utf8") }));

class MockEl {
  constructor(tag, id, cls) {
    this.tagName = String(tag || "DIV").toUpperCase();
    this.id = id || "";
    this.className = cls || "";
    this.attrs = {};
    this.children = [];
    this.listeners = {};
    this.style = {};
    this.hidden = false;
    this.textContent = "";
    this.title = "";
    this.classList = {
      toggle: () => {},
      add: () => {},
      remove: () => {},
      contains: () => false,
    };
  }
  appendChild(c) { this.children.push(c); c.parentNode = this; return c; }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  removeAttribute(k) { delete this.attrs[k]; }
  addEventListener(ev, cb) { (this.listeners[ev] = this.listeners[ev] || []).push(cb); }
  dispatchEvent(ev) {
    ev.stopPropagation = ev.stopPropagation || (() => {});
    ev.preventDefault = ev.preventDefault || (() => {});
    (this.listeners[ev.type] || []).forEach((fn) => fn(ev));
  }
  querySelectorAll(sel) {
    const out = [];
    const walk = (n) => {
      for (const c of n.children || []) {
        if (sel === '.sn-submenu__item[data-group="bitrate"]' && c.attrs["data-group"] === "bitrate") out.push(c);
        else if (sel === '.sn-submenu__item[data-group]' && c.attrs["data-group"]) out.push(c);
        walk(c);
      }
    };
    walk(this);
    return out;
  }
  querySelector(sel) {
    if (sel === ".sn-check") return this.children.find((c) => c.className.includes("sn-check")) || null;
    if (sel === ".sn-menu__label") return this.children.find((c) => c.className.includes("sn-menu__label")) || null;
    return null;
  }
  getBoundingClientRect() { return { left: 0, top: 0, width: 1280, height: 800 }; }
}

function createHarness(opts) {
  const byId = new Map();
  function reg(id, tag, cls, attrs) {
    const el = new MockEl(tag, id, cls);
    if (attrs) Object.entries(attrs).forEach(([k, v]) => el.setAttribute(k, v));
    if (id) byId.set(id, el);
    return el;
  }
  reg("session-window");
  reg("session-stage");
  reg("session-toast");
  const qualityEl = reg("quality-menu", "section", "sn-popover sn-submenu");
  const makeBitrateBtn = (val) => {
    const b = reg("opt-br-" + val, "button", "sn-submenu__item", {
      "data-group": "bitrate",
      "data-value": val,
      "aria-checked": val === "auto" ? "true" : "false",
    });
    b.appendChild(reg(null, "span", "sn-check"));
    qualityEl.appendChild(b);
    return b;
  };
  const brAuto = makeBitrateBtn("auto");
  const br14m = makeBitrateBtn("14m");
  const br30m = makeBitrateBtn("30m");
  const br60m = makeBitrateBtn("60m");

  const optStill = reg("opt-still-refinement", "button", "sn-submenu__item", { "aria-checked": "true" });
  optStill.appendChild(reg(null, "span", "sn-check"));
  optStill.appendChild(reg("still-refinement-status", "span", "sn-menu__shortcut"));
  qualityEl.appendChild(optStill);

  let sessionUpdateCb = null;
  let stillPrefCb = null;
  const sentCmds = [];
  const sandbox = {
    window: {
      location: { search: "?sid=1" },
      devicePixelRatio: 2,
      innerWidth: 1280,
      innerHeight: 800,
      addEventListener: () => {},
      removeEventListener: () => {},
      getComputedStyle: () => ({ lineHeight: "20px" }),
      setTimeout, clearTimeout,
      setInterval: () => 1, clearInterval: () => {},
      RCBridge: {
        isTauri: true,
        onSessionUpdate: (cb) => { sessionUpdateCb = cb; return Promise.resolve(); },
        onStillRefinementPref: (cb) => { stillPrefCb = cb; return Promise.resolve(); },
        sessionSnapshot: () => Promise.resolve(null),
        getAppPrefs: opts.getAppPrefs,
        saveStreamPrefs: opts.saveStreamPrefs || ((patch) => Promise.resolve(patch)),
        sessionCommand: opts.sessionCommand || ((cmd) => { sentCmds.push(cmd); return Promise.resolve(); }),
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
  return {
    brAuto, br14m, br30m, br60m, optStill, sentCmds,
    emitUpdate: (u) => sessionUpdateCb(u),
    emitStillPref: (v) => stillPrefCb(v),
  };
}

const display4k120 = {
  width: 3840, height: 2160, display_width: 3840, display_height: 2160,
  display_hidpi: false, fps: 120, native_width: 3840, native_height: 2160,
  max_fps: 120, codec: "hevc", supported_codecs: ["hevc", "h264"],
  client_supports_hevc: true, presets: [],
};

(async () => {
  // Scenario A: threshold transitions, reconnect on 4K@120Hz auto, explicit override & broadcast override
  let reject30m = null;
  const h = createHarness({
    getAppPrefs: () => Promise.resolve({
      stillRefinementEnabled: true,
      stillRefinementUserOverride: false,
      bitratePreset: "auto",
      fps: 60,
    }),
    saveStreamPrefs: (patch) => {
      if (patch.bitratePreset === "30m" && reject30m) {
        return new Promise((_res, rej) => { reject30m.push(rej); });
      }
      return Promise.resolve(patch);
    },
  });

  await new Promise((r) => setTimeout(r, 25));
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "true");
  assert.strictEqual(h.sentCmds.filter((c) => c.type === "set_still_refinement_enabled").length, 0);

  // 1) Auto bitrate at 4K@120Hz (36M >= 30M) disables still refinement once
  h.emitUpdate({ kind: "negotiated", data: { width: 3840, height: 2160, fps: 120, watch_only: false } });
  h.emitUpdate({ kind: "display_config", data: display4k120 });
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "false");
  assert.strictEqual(h.sentCmds.filter((c) => c.type === "set_still_refinement_enabled").length, 1);

  // 2) Reconnect (new connecting -> negotiated + display_config 4K@120Hz) MUST reset auto default and re-send false
  h.emitUpdate({ kind: "connecting", data: { phase: "reconnecting" } });
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "true", "reconnect must reset auto still default to true before 4K120 display_config");
  h.emitUpdate({ kind: "negotiated", data: { width: 3840, height: 2160, fps: 120, watch_only: false } });
  h.emitUpdate({ kind: "display_config", data: display4k120 });
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "false", "reconnected 4K120 auto must re-disable still refinement");
  const afterReconnectStill = h.sentCmds.filter((c) => c.type === "set_still_refinement_enabled");
  assert.strictEqual(afterReconnectStill.length, 2, "must re-send set_still_refinement_enabled(false) on reconnected 4K120 session");
  assert.strictEqual(afterReconnectStill[1].enabled, false);

  // 3) Out-of-order stale bitrate .catch rollback MUST NOT corrupt newer 60m state
  h.br14m.dispatchEvent({ type: "click" });
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "true");

  reject30m = [];
  h.br30m.dispatchEvent({ type: "click" }); // Req A: 14m -> 30m (pending reject)
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "false");
  h.br60m.dispatchEvent({ type: "click" }); // Req B: 30m -> 60m (succeeds immediately)
  await new Promise((r) => setTimeout(r, 15));
  reject30m.forEach((rej) => rej("stale timeout")); // Req A rejects late
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "false", "stale 30m rejection must not roll back 60m still state to true");
  reject30m = null;

  // 4) Explicit user click overrides 36M auto
  h.optStill.dispatchEvent({ type: "click" });
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "true");
  const beforeAuto = h.sentCmds.filter((c) => c.type === "set_still_refinement_enabled").length;
  h.brAuto.dispatchEvent({ type: "click" });
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "true");
  assert.strictEqual(h.sentCmds.filter((c) => c.type === "set_still_refinement_enabled").length, beforeAuto);

  // 5) Explicit broadcast onStillRefinementPref(false) overrides 14m switch
  h.emitStillPref(false);
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "false");
  h.br14m.dispatchEvent({ type: "click" });
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h.optStill.getAttribute("aria-checked"), "false");

  // Scenario B: slow getAppPrefs MUST NOT overwrite earlier explicit onStillRefinementPref
  let resolveSlowPrefs = null;
  const h2 = createHarness({
    getAppPrefs: () => new Promise((res) => { resolveSlowPrefs = res; }),
  });
  h2.emitStillPref(false);
  assert.strictEqual(h2.optStill.getAttribute("aria-checked"), "false");
  resolveSlowPrefs({
    stillRefinementEnabled: true,
    stillRefinementUserOverride: false,
    bitratePreset: "auto",
    fps: 60,
  });
  await new Promise((r) => setTimeout(r, 25));
  assert.strictEqual(h2.optStill.getAttribute("aria-checked"), "false", "slow getAppPrefs must not overwrite earlier explicit toggle");

  // Scenario C: early connecting/reset BEFORE slow getAppPrefs resolves MUST still hydrate persisted prefs
  let resolveSlowPrefsC = null;
  const h3 = createHarness({
    getAppPrefs: () => new Promise((res) => { resolveSlowPrefsC = res; }),
  });
  h3.emitUpdate({ kind: "connecting", data: { phase: "reconnecting" } });
  resolveSlowPrefsC({
    stillRefinementEnabled: false,
    stillRefinementUserOverride: true,
    bitratePreset: "30m",
    fps: 60,
  });
  await new Promise((r) => setTimeout(r, 25));
  assert.strictEqual(h3.optStill.getAttribute("aria-checked"), "false", "early connecting before getAppPrefs must still hydrate persisted stillRefinementEnabled=false");

  // Scenario D: in-place Core reconnect (reconnecting -> negotiated) on auto MUST authoritatively resync both 10M (true) and 36M (false)
  const display1080p60 = {
    width: 1920, height: 1080, display_width: 1920, display_height: 1080,
    display_hidpi: false, fps: 60, native_width: 1920, native_height: 1080,
    max_fps: 60, codec: "hevc", supported_codecs: ["hevc", "h264"],
    client_supports_hevc: true, presets: [],
  };
  const h4 = createHarness({
    getAppPrefs: () => Promise.resolve({
      stillRefinementEnabled: true,
      stillRefinementUserOverride: false,
      bitratePreset: "auto",
      fps: 60,
    }),
  });
  await new Promise((r) => setTimeout(r, 25));
  h4.emitUpdate({ kind: "negotiated", data: { width: 3840, height: 2160, fps: 120, watch_only: false } });
  h4.emitUpdate({ kind: "display_config", data: display4k120 });
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h4.optStill.getAttribute("aria-checked"), "false");
  assert.strictEqual(h4.sentCmds.filter((c) => c.type === "set_still_refinement_enabled").length, 1);

  // In-place reconnect where host dropped down to 1080p@60Hz (10M < 30M) -> MUST send set_still_refinement_enabled(true)
  h4.emitUpdate({ kind: "reconnecting", data: { attempt: 1, max_attempts: 5, reason: "net" } });
  h4.emitUpdate({ kind: "negotiated", data: { width: 1920, height: 1080, fps: 60, watch_only: false } });
  h4.emitUpdate({ kind: "display_config", data: display1080p60 });
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h4.optStill.getAttribute("aria-checked"), "true", "in-place reconnect to 1080p@60 must enable still refinement");
  const cmds4a = h4.sentCmds.filter((c) => c.type === "set_still_refinement_enabled");
  assert.strictEqual(cmds4a.length, 2, "must explicitly send set_still_refinement_enabled(true) on in-place reconnect from 36M to 10M");
  assert.strictEqual(cmds4a[1].enabled, true);

  // Switch back to 4K@120Hz (36M -> false), then in-place reconnect at 4K@120Hz -> MUST maintain false and resync
  h4.emitUpdate({ kind: "display_config", data: display4k120 });
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h4.optStill.getAttribute("aria-checked"), "false");
  const before4b = h4.sentCmds.filter((c) => c.type === "set_still_refinement_enabled").length;
  h4.emitUpdate({ kind: "reconnecting", data: { attempt: 1, max_attempts: 5, reason: "net" } });
  h4.emitUpdate({ kind: "negotiated", data: { width: 3840, height: 2160, fps: 120, watch_only: false } });
  h4.emitUpdate({ kind: "display_config", data: display4k120 });
  await new Promise((r) => setTimeout(r, 20));
  assert.strictEqual(h4.optStill.getAttribute("aria-checked"), "false");
  const cmds4b = h4.sentCmds.filter((c) => c.type === "set_still_refinement_enabled");
  assert.strictEqual(cmds4b.length, before4b + 1, "in-place reconnect at 4K@120Hz must resync false");
  assert.strictEqual(cmds4b[cmds4b.length - 1].enabled, false);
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
        "Node 30M bitrate still-refinement policy 测试失败:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
