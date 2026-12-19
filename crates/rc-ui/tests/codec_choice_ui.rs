//! `codec_choice_v1` 会话菜单、两阶段确认、重检防重入、断线清理与键盘导航 UI 回归测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn session_codec_choice_script_contains_zero_innerhtml_and_wired_in_html() {
    let html = std::fs::read_to_string(ui_root().join("session.html")).expect("read session.html");
    let js = std::fs::read_to_string(ui_root().join("assets/js/session-codec-choice.js"))
        .expect("read session-codec-choice.js");

    assert!(
        html.contains("assets/js/session-codec-choice.js"),
        "session.html must include assets/js/session-codec-choice.js"
    );
    assert!(
        html.contains("id=\"btn-codec-reprobe\""),
        "session.html must contain #btn-codec-reprobe"
    );
    assert!(
        html.contains("id=\"codec-option-list\""),
        "session.html must contain #codec-option-list"
    );
    assert!(
        !html.contains("id=\"opt-codec-auto\""),
        "session.html must NOT contain removed #opt-codec-auto option"
    );
    assert!(
        !js.contains(".innerHTML") && !js.contains(".insertAdjacentHTML"),
        "session-codec-choice.js must not use .innerHTML or .insertAdjacentHTML"
    );
}

#[test]
fn codec_choice_v1_two_stage_confirmation_reprobe_and_snapshot_order() {
    let ui_dir = ui_root();
    let js_files = [
        "session-state.js",
        "session-hud.js",
        "session-menus.js",
        "session-net-popover.js",
        "session-quality.js",
        "session-codec-choice.js",
        "session-resolution.js",
        "session-security.js",
        "session-remote-update.js",
        "session-cursor.js",
        "session-input.js",
        "session-lifecycle.js",
        "session.js",
    ];
    let scripts_json = serde_json::to_string(
        &js_files
            .iter()
            .map(|f| {
                ui_dir
                    .join("assets/js")
                    .join(f)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>(),
    )
    .unwrap();

    let node_script = format!(
        r#"
const fs = require("fs");
const assert = require("assert");

function createClassList() {{
  const set = new Set();
  return {{
    add: (...cs) => cs.forEach((c) => set.add(c)),
    remove: (...cs) => cs.forEach((c) => set.delete(c)),
    toggle: (c, force) => {{
      if (force === undefined) {{
        if (set.has(c)) {{ set.delete(c); return false; }}
        set.add(c); return true;
      }}
      if (force) set.add(c); else set.delete(c);
      return Boolean(force);
    }},
    contains: (c) => set.has(c),
  }};
}}

let activeEl = null;
function makeEl(id, tag = "div", attrs = {{}}) {{
  const listeners = new Map();
  const children = [];
  const el = {{
    id,
    tagName: tag.toUpperCase(),
    classList: createClassList(),
    style: {{ setProperty() {{}}, removeProperty() {{}} }},
    attrs: Object.assign({{}}, attrs),
    children,
    parentNode: null,
    hidden: false,
    disabled: false,
    textContent: "",
    title: "",
    focus() {{ activeEl = el; }},
    appendChild(c) {{
      if (c.parentNode && c.parentNode.children) {{
        const oldIdx = c.parentNode.children.indexOf(c);
        if (oldIdx >= 0) {{
          c.parentNode.children.splice(oldIdx, 1);
          // 模拟 WKWebView 对已聚焦节点 detach+reattach 造成的失焦，验证 UI 重排能主动恢复焦点
          if (activeEl === c) activeEl = null;
        }}
      }}
      c.parentNode = el;
      children.push(c);
      return c;
    }},
    replaceChildren(...cs) {{ children.length = 0; cs.forEach((c) => {{ c.parentNode = el; children.push(c); }}); }},
    removeChild(c) {{ const i = children.indexOf(c); if (i >= 0) children.splice(i, 1); return c; }},
    contains(other) {{
      if (other === el) return true;
      return children.some((c) => c.contains && c.contains(other));
    }},
    setAttribute(k, v) {{ el.attrs[k] = String(v); }},
    getAttribute(k) {{ return Object.prototype.hasOwnProperty.call(el.attrs, k) ? el.attrs[k] : null; }},
    removeAttribute(k) {{ delete el.attrs[k]; }},
    addEventListener(type, fn) {{
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    }},
    dispatchEvent(ev) {{
      const list = listeners.get(ev.type) || [];
      list.forEach((fn) => fn(ev));
    }},
    click() {{
      el.dispatchEvent({{ type: "click", target: el, preventDefault() {{}}, stopPropagation() {{}} }});
    }},
    querySelector(sel) {{ return el.querySelectorAll(sel)[0] || null; }},
    querySelectorAll(sel) {{
      const out = [];
      const matchOne = (node, part) => {{
        part = part.trim();
        if (part === ".sn-check") return node.classList.contains("sn-check");
        if (part === ".sn-res-badge") return node.classList.contains("sn-res-badge");
        if (part === ".sn-res-label") return node.classList.contains("sn-res-label");
        if (part === ".sn-submenu__item[data-group=\"codec\"]") {{
          return node.classList.contains("sn-submenu__item") && node.getAttribute("data-group") === "codec";
        }}
        if (part === ".sn-submenu__item[data-group]") {{
          return node.classList.contains("sn-submenu__item") && node.getAttribute("data-group") !== null;
        }}
        if (part === ".sn-submenu__item") return node.classList.contains("sn-submenu__item");
        if (part === ".sn-submenu__block") return node.classList.contains("sn-submenu__block");
        if (part === "[role=\"menuitemradio\"]") return node.getAttribute("role") === "menuitemradio";
        if (part === "[role=\"menuitem\"]") return node.getAttribute("role") === "menuitem";
        return false;
      }};
      const parts = sel.split(",");
      const walk = (n) => {{
        for (const c of n.children) {{
          if (parts.some((p) => matchOne(c, p))) out.push(c);
          walk(c);
        }}
      }};
      walk(el);
      return out;
    }},
    getBoundingClientRect() {{ return {{ left: 0, top: 0, width: 1280, height: 800, right: 1280, bottom: 800 }}; }},
  }};
  return el;
}}

const byId = new Map();
function reg(el) {{ if (el.id) byId.set(el.id, el); return el; }}

const qualityEl = reg(makeEl("quality-menu", "div"));
const codecListEl = reg(makeEl("codec-option-list", "div"));
qualityEl.appendChild(codecListEl);
function makeCodecItem(id, val, badgeId) {{
  const item = reg(makeEl(id, "button", {{ role: "menuitemradio", "data-group": "codec", "data-value": val }}));
  item.classList.add("sn-submenu__item");
  const ck = makeEl("", "span"); ck.classList.add("sn-check");
  const badge = reg(makeEl(badgeId, "span")); badge.classList.add("sn-res-badge");
  item.appendChild(ck);
  item.appendChild(badge);
  codecListEl.appendChild(item);
  return {{ item, badge }};
}}
const av1Opt = makeCodecItem("opt-codec-av1", "av1", "badge-codec-av1");
const hevcOpt = makeCodecItem("opt-codec-hevc", "hevc", "badge-codec-hevc");
const h264Opt = makeCodecItem("opt-codec-h264", "h264", "badge-codec-h264");

const reprobeBtn = reg(makeEl("btn-codec-reprobe", "button", {{ role: "menuitem" }}));
const reprobeLbl = makeEl("", "span"); reprobeLbl.classList.add("sn-res-label");
reprobeBtn.appendChild(reprobeLbl);
qualityEl.appendChild(reprobeBtn);

const codecHintEl = reg(makeEl("codec-choice-hint", "div"));
const fpsListEl = reg(makeEl("fps-options-list", "div"));
qualityEl.appendChild(fpsListEl);
const netDetailPopoverEl = reg(makeEl("net-detail-popover", "div"));
const netDetailHwCodec = reg(makeEl("net-detail-hw-codec", "span"));
const netDetailCodec = reg(makeEl("net-detail-codec", "span"));
netDetailPopoverEl.appendChild(netDetailHwCodec);
netDetailPopoverEl.appendChild(netDetailCodec);
const sessionWindowEl = reg(makeEl("session-window", "div"));
const stageEl = reg(makeEl("session-stage", "div"));
const toastEl = reg(makeEl("session-toast", "div"));

global.document = {{
  readyState: "complete",
  get activeElement() {{ return activeEl; }},
  documentElement: makeEl("html", "html"),
  body: makeEl("body", "body"),
  getElementById: (id) => byId.get(id) || null,
  querySelector: () => null,
  querySelectorAll: () => [],
  createElement: (tag) => makeEl("", tag),
  createElementNS: (_ns, tag) => makeEl("", tag),
  addEventListener() {{}},
}};
global.window = {{
  location: {{ search: "" }},
  innerWidth: 1280,
  innerHeight: 800,
  devicePixelRatio: 2,
  setTimeout: () => 1,
  clearTimeout() {{}},
  setInterval: () => 1,
  clearInterval() {{}},
  addEventListener() {{}},
  getComputedStyle: () => ({{ lineHeight: "16px" }}),
  RCBridge: null,
  __TAURI__: {{}},
}};
global.ResizeObserver = class {{ observe() {{}} disconnect() {{}} }};
global.HTMLElement = Object;

let sessionUpdateCb = null;
const sentCommands = [];
let pendingSnapshotResolve = null;

global.window.RCBridge = {{
  isTauri: true,
  onSessionUpdate: (cb) => {{ sessionUpdateCb = cb; return Promise.resolve(() => {{}}); }},
  sessionSnapshot: () => new Promise((resolve) => {{ pendingSnapshotResolve = resolve; }}),
  getAppPrefs: () => Promise.resolve({{}}),
  getAppInfo: () => Promise.resolve({{ version: "0.2.70", os: "macOS", arch: "aarch64" }}),
  sessionCommand: (cmd) => {{ sentCommands.push(cmd); return Promise.resolve(); }},
  saveStreamPrefs: () => Promise.resolve(),
  stageRect: () => Promise.resolve(),
}};

const scripts = {scripts_json};
for (const p of scripts) {{
  eval(fs.readFileSync(p, "utf8"));
}}

(async () => {{
  await new Promise((r) => setImmediate(r));
  assert.ok(sessionUpdateCb, "onSessionUpdate must be registered");
  assert.strictEqual(typeof pendingSnapshotResolve, "function", "sessionSnapshot must be invoked");

  // 1) Simulate session_snapshot replay order: Negotiated -> DisplayConfig -> CodecChoiceState -> resolve(Negotiated)
  sessionUpdateCb({{ kind: "negotiated", data: {{ width: 1920, height: 1080, fps: 60, transport: "UDP LAN", backend: "videotoolbox+metal" }} }});
  sessionUpdateCb({{ kind: "display_config", data: {{ width: 1920, height: 1080, fps: 60, codec: "h264", supported_codecs: ["h264", "hevc"], encoder_hardware: true }} }});
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true,
      probing: false,
      desired_mode: "auto",
      host_actual_codec: "h264",
      client_rendered_codec: "h264",
      host_acceleration: "verified_hardware",
      client_acceleration: "unverified",
      switch_state: "idle",
      last_reason: "none",
      options: [
        {{ codec: "hevc", selectable: true, recommended: true, reason: "none", host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "h264", selectable: true, recommended: false, reason: "none", host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "av1", selectable: false, reason: "no_implementation", host_support: "unsupported", client_support: "supported", host_acceleration: "unverified", client_acceleration: "verified_hardware" }},
      ],
    }},
  }});
  // Resolve sessionSnapshot with duplicate Negotiated — must NOT wipe codecChoiceState!
  pendingSnapshotResolve({{ kind: "negotiated", data: {{ width: 1920, height: 1080, fps: 60, transport: "UDP LAN", backend: "videotoolbox+metal" }} }});
  await new Promise((r) => setImmediate(r));

  // Verify no auto option, H.264 is checked directly, and unsupported AV1 is sunk to bottom & disabled
  assert.deepStrictEqual(
    codecListEl.children.map((el) => el.getAttribute("data-value")),
    ["hevc", "h264", "av1"],
    "selectable items must appear first (HEVC > H.264) and unsupported AV1 must sink to bottom"
  );
  assert.strictEqual(h264Opt.item.getAttribute("aria-checked"), "true", "auto-selected H.264 must be checked directly");
  assert.strictEqual(hevcOpt.item.getAttribute("aria-checked"), "false");
  assert.strictEqual(av1Opt.item.hidden, false, "AV1 must stay visible even when unsupported");
  assert.strictEqual(av1Opt.item.getAttribute("aria-disabled"), "true");
  assert.strictEqual(av1Opt.badge.textContent, "被控端不支持硬编");
  assert.strictEqual(hevcOpt.badge.textContent, "硬件加速");
  assert.strictEqual(netDetailHwCodec.textContent, "硬编/解码未确认");

  // Clicking disabled AV1 must NOT dispatch set_codec_choice
  const cmdsBeforeDisabledClick = sentCommands.length;
  av1Opt.item.click();
  await new Promise((r) => setImmediate(r));
  assert.strictEqual(sentCommands.length, cmdsBeforeDisabledClick, "disabled codec click must be blocked");

  // 2) Manual HEVC click: must NOT prematurely mutate streamState.codec before confirmation
  hevcOpt.item.click();
  await new Promise((r) => setImmediate(r));
  assert.deepStrictEqual(sentCommands[sentCommands.length - 1], {{ type: "set_codec_choice", mode: "manual", codec: "hevc" }});
  assert.strictEqual(netDetailCodec.textContent, "H264", "codec must stay H264 until host+decoder confirm");

  // Unrelated display_config during pending_host must NOT flash legacy "被控端保持" toast
  toastEl.textContent = "";
  sessionUpdateCb({{ kind: "display_config", data: {{ width: 1920, height: 1080, fps: 60, codec: "h264", supported_codecs: ["h264", "hevc"], encoder_hardware: true }} }});
  assert.strictEqual(toastEl.textContent, "", "legacy pendingUserCodecTarget toast must be suppressed under v1");

  // pending_frame must hold client_rendered_codec (h264) even when display_config reports hevc
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true, probing: false, desired_mode: "manual", desired_codec: "hevc",
      host_actual_codec: "hevc", client_rendered_codec: "h264",
      switch_state: "pending_frame", last_reason: "none",
      options: [
        {{ codec: "hevc", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "h264", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "av1", selectable: false, reason: "no_implementation", host_support: "unsupported", client_support: "supported", host_acceleration: "unverified", client_acceleration: "verified_hardware" }},
      ],
    }},
  }});
  sessionUpdateCb({{ kind: "display_config", data: {{ width: 1920, height: 1080, fps: 60, codec: "hevc", supported_codecs: ["h264", "hevc"], encoder_hardware: true }} }});
  assert.strictEqual(netDetailCodec.textContent, "H264", "pending_frame must keep rendered H264 until IDR confirms");
  assert.strictEqual(h264Opt.item.getAttribute("aria-checked"), "true", "pending_frame must keep check on rendered H264");
  assert.strictEqual(hevcOpt.item.getAttribute("aria-checked"), "false");

  // pending_frame with null client_rendered_codec must NOT pre-check host_actual_codec
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true, probing: false, desired_mode: "manual", desired_codec: "hevc",
      host_actual_codec: "hevc", client_rendered_codec: null,
      switch_state: "pending_frame", last_reason: "none",
      options: [
        {{ codec: "hevc", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "h264", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "av1", selectable: false, reason: "no_implementation", host_support: "unsupported", client_support: "supported", host_acceleration: "unverified", client_acceleration: "verified_hardware" }},
      ],
    }},
  }});
  assert.strictEqual(hevcOpt.item.getAttribute("aria-checked"), "false");
  assert.strictEqual(h264Opt.item.getAttribute("aria-checked"), "false");

  // unavailable must clear all checks
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true, probing: false, desired_mode: "auto",
      host_actual_codec: "h264", client_rendered_codec: null,
      switch_state: "unavailable", last_reason: "encoder_init_failed",
      options: [
        {{ codec: "hevc", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "h264", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
      ],
    }},
  }});
  assert.strictEqual(hevcOpt.item.getAttribute("aria-checked"), "false");
  assert.strictEqual(h264Opt.item.getAttribute("aria-checked"), "false");

  // 3) Failure during probing: fallback target must be host_actual_codec (H.264) even while rendered is still HEVC,
  //    check must follow fallback target H.264, and IDR catchup must NOT emit duplicate toast.
  toastEl.textContent = "";
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true, probing: true, desired_mode: "manual", desired_codec: "hevc",
      host_actual_codec: "h264", client_rendered_codec: "hevc",
      switch_state: "fallback", last_reason: "decoder_init_failed",
      options: [
        {{ codec: "hevc", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "h264", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "av1", selectable: false, reason: "no_implementation", host_support: "unsupported", client_support: "supported", host_acceleration: "unverified", client_acceleration: "verified_hardware" }},
      ],
    }},
  }});
  assert.ok(codecHintEl.textContent.includes("H.264"), "fallback hint must report host_actual_codec H.264");
  assert.ok(codecHintEl.textContent.includes("本机解码初始化失败"), "fallback error must outrank probing hint");
  assert.strictEqual(h264Opt.item.getAttribute("aria-checked"), "true", "fallback check must point to fallback target H.264");
  assert.strictEqual(hevcOpt.item.getAttribute("aria-checked"), "false");
  toastEl.textContent = "";
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true, probing: false, desired_mode: "auto",
      host_actual_codec: "h264", client_rendered_codec: "h264",
      switch_state: "fallback", last_reason: "decoder_init_failed", options: [],
    }},
  }});
  assert.strictEqual(toastEl.textContent, "", "fallback IDR catchup must NOT emit duplicate toast");
  assert.ok(codecHintEl.textContent.includes("H.264"));

  // Focus preservation across dynamic DOM reorder (AV1/HEVC/H264 all disabled -> HEVC/H264 enabled + AV1 sunk)
  hevcOpt.item.focus();
  // 4) All-disabled H.264 software fallback: all 3 options disabled & unchecked, hint shows software compat mode
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true, probing: false, desired_mode: "auto",
      host_actual_codec: "h264", client_rendered_codec: "h264",
      host_acceleration: "software", client_acceleration: "software",
      switch_state: "idle", last_reason: "none",
      options: [
        {{ codec: "av1", selectable: false, reason: "no_implementation", host_support: "unsupported", client_support: "unsupported", host_acceleration: "software", client_acceleration: "software" }},
        {{ codec: "hevc", selectable: false, reason: "no_implementation", host_support: "unsupported", client_support: "unsupported", host_acceleration: "software", client_acceleration: "software" }},
        {{ codec: "h264", selectable: false, reason: "no_implementation", host_support: "unsupported", client_support: "unsupported", host_acceleration: "software", client_acceleration: "software" }},
      ],
    }},
  }});
  assert.strictEqual(document.activeElement, hevcOpt.item, "dynamic DOM reorder must restore keyboard focus");
  assert.deepStrictEqual(
    codecListEl.children.map((el) => el.getAttribute("data-value")),
    ["av1", "hevc", "h264"],
    "all-disabled options must keep AV1 > HEVC > H.264 order"
  );
  assert.strictEqual(h264Opt.item.getAttribute("aria-disabled"), "true");
  assert.strictEqual(h264Opt.item.getAttribute("aria-checked"), "false");
  assert.strictEqual(codecHintEl.textContent, "当前使用 H.264（软件兼容模式）");

  // Restore HEVC + H.264 selectable order for keyboard navigation & reprobe check
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true, probing: false, desired_mode: "auto",
      host_actual_codec: "hevc", client_rendered_codec: "hevc",
      host_acceleration: "verified_hardware", client_acceleration: "declared_hardware",
      switch_state: "idle", last_reason: "none",
      options: [
        {{ codec: "hevc", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "h264", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "av1", selectable: false, reason: "no_implementation", host_support: "unsupported", client_support: "supported", host_acceleration: "unverified", client_acceleration: "verified_hardware" }},
      ],
    }},
  }});
  const countBefore = sentCommands.length;
  reprobeBtn.click();
  reprobeBtn.click();
  await new Promise((r) => setImmediate(r));
  assert.strictEqual(sentCommands.length, countBefore + 1, "double click on reprobe must be single-flight");
  assert.deepStrictEqual(sentCommands[countBefore], {{ type: "trigger_codec_reprobe" }});

  // 5) Keyboard ArrowDown/ArrowUp follows dynamically reordered DOM: HEVC -> H.264 -> AV1
  hevcOpt.item.focus();
  qualityEl.dispatchEvent({{ type: "keydown", key: "ArrowDown", preventDefault() {{}} }});
  assert.strictEqual(document.activeElement, h264Opt.item, "ArrowDown from HEVC should move focus to H.264");
  qualityEl.dispatchEvent({{ type: "keydown", key: "ArrowDown", preventDefault() {{}} }});
  assert.strictEqual(document.activeElement, av1Opt.item, "ArrowDown from H.264 should move focus to sunk AV1");
  qualityEl.dispatchEvent({{ type: "keydown", key: "ArrowUp", preventDefault() {{}} }});
  assert.strictEqual(document.activeElement, h264Opt.item, "ArrowUp should move focus back to H.264");

  // 5.5) Confirmed toast dedup across pause/resume (client_rendered_codec null <-> hevc must only toast once)
  toastEl.textContent = "";
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true, probing: false, desired_mode: "manual", desired_codec: "hevc",
      host_actual_codec: "hevc", client_rendered_codec: null,
      host_acceleration: "verified_hardware", client_acceleration: "declared_hardware",
      switch_state: "confirmed", last_reason: "none",
      options: [
        {{ codec: "hevc", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "h264", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
      ],
    }},
  }});
  assert.ok(
    toastEl.textContent.includes("已确认切换至"),
    "initial manual confirmed in paused state must emit toast, got: " + toastEl.textContent
  );
  toastEl.textContent = "";
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true, probing: false, desired_mode: "manual", desired_codec: "hevc",
      host_actual_codec: "hevc", client_rendered_codec: "hevc",
      host_acceleration: "verified_hardware", client_acceleration: "declared_hardware",
      switch_state: "confirmed", last_reason: "none",
      options: [
        {{ codec: "hevc", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
        {{ codec: "h264", selectable: true, host_support: "supported", client_support: "supported", host_acceleration: "verified_hardware", client_acceleration: "declared_hardware" }},
      ],
    }},
  }});
  assert.strictEqual(
    toastEl.textContent,
    "",
    "confirmed toast must not fire twice when client_rendered_codec transitions null -> hevc"
  );

  // 6) Ended clears codecChoiceState and codec hint
  sessionUpdateCb({{ kind: "ended", data: {{ reason: "peer closed" }} }});
  assert.strictEqual(codecHintEl.textContent, "", "ended must clear stale codecChoiceState hint");
  assert.strictEqual(codecHintEl.hidden, true);

  console.log("CODEC_CHOICE_UI_OK");
}})().catch((e) => {{
  console.error(e);
  process.exit(1);
}});
"#,
    );

    let out = Command::new("node")
        .arg("-e")
        .arg(&node_script)
        .output()
        .expect("run node codec_choice_ui test");
    assert!(
        out.status.success(),
        "node script failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("CODEC_CHOICE_UI_OK"));
}
