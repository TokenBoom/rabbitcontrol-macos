//! 任务 5（网络信号图标 + 4 段式网络/媒体详情浮层）与任务 6（HUD 最后一行拆分）UI 集成测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn session_html_and_css_contain_net_popover_and_9th_hud_row() {
    let html = std::fs::read_to_string(ui_root().join("session.html")).expect("read session.html");
    let css = std::fs::read_to_string(ui_root().join("assets/css/pages/session.css"))
        .expect("read session.css");
    let js = std::fs::read_to_string(ui_root().join("assets/js/session-net-popover.js"))
        .expect("read session-net-popover.js");

    for required_id in [
        "id=\"btn-net-signal\"",
        "aria-controls=\"net-detail-popover\"",
        "id=\"net-detail-popover\"",
        "id=\"net-detail-signal\"",
        "id=\"net-detail-rtt\"",
        "id=\"net-detail-frame-ms\"",
        "id=\"net-detail-fps\"",
        "id=\"net-detail-bitrate\"",
        "id=\"net-detail-loss\"",
        "id=\"net-detail-channel\"",
        "id=\"net-detail-remote-ip-row\"",
        "id=\"net-detail-remote-ip\"",
        "id=\"net-detail-local-ip-row\"",
        "id=\"net-detail-local-ip\"",
        "id=\"net-detail-self-nat\"",
        "id=\"net-detail-peer-nat\"",
        "id=\"net-detail-direct-diag\"",
        "id=\"net-detail-client-ver\"",
        "id=\"net-detail-client-os\"",
        "id=\"net-detail-hw-codec\"",
        "id=\"net-detail-codec\"",
        "id=\"net-detail-capture\"",
        "assets/js/session-net-popover.js",
    ] {
        assert!(
            html.contains(required_id),
            "session.html must contain {required_id}"
        );
    }

    // #btn-net-signal 必须在 #session-timer 左侧
    let sig_pos = html.find("id=\"btn-net-signal\"").unwrap();
    let timer_pos = html.find("id=\"session-timer\"").unwrap();
    assert!(
        sig_pos < timer_pos,
        "#btn-net-signal must appear before #session-timer"
    );

    // 样式必须定义 4 档信号类且零裸写颜色
    for cls in [
        ".is-good",
        ".is-warn",
        ".is-poor",
        ".is-offline",
        ".sn-net-popover",
        ".sn-net-pop__row[hidden]",
        "var(--hud-overlay-bg)",
        ".sn-hud-wrap *",
    ] {
        assert!(css.contains(cls), "session.css must define {cls}");
    }

    // 性能 HUD 必须全程点击穿透（不可由 session-input.js 拦截 hudWrap 目标）
    let input_js = std::fs::read_to_string(ui_root().join("assets/js/session-input.js"))
        .expect("read session-input.js");
    assert!(
        !input_js.contains("dom.hudWrap.contains(target)"),
        "session-input.js must not block pointer/wheel input targeting hudWrap"
    );

    // 严禁 innerHTML / insertAdjacentHTML
    assert!(
        !js.contains("innerHTML") && !js.contains("insertAdjacentHTML"),
        "session-net-popover.js must not use innerHTML or insertAdjacentHTML"
    );
    for extra_js in [
        "assets/js/session-lifecycle.js",
        "assets/js/session-state.js",
    ] {
        let src = std::fs::read_to_string(ui_root().join(extra_js)).expect("read extra session js");
        assert!(
            !src.contains("innerHTML") && !src.contains("insertAdjacentHTML"),
            "{extra_js} must not use innerHTML or insertAdjacentHTML"
        );
    }
}

#[test]
fn net_signal_popover_and_hud_split_dom_behavior() {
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
    .expect("serialize script paths");

    let driver = format!(
        r##"
const fs = require("fs");
const vm = require("vm");
const assert = require("assert");

const scriptPaths = {scripts_json};

class MockClassList {{
  constructor(initial = "") {{
    this.set = new Set(String(initial).split(/\s+/).filter(Boolean));
  }}
  add(...names) {{ names.forEach((n) => this.set.add(n)); }}
  remove(...names) {{ names.forEach((n) => this.set.delete(n)); }}
  toggle(name, force) {{
    if (force === undefined) {{
      if (this.set.has(name)) {{ this.set.delete(name); return false; }}
      this.set.add(name); return true;
    }}
    if (force) this.set.add(name); else this.set.delete(name);
    return Boolean(force);
  }}
  contains(name) {{ return this.set.has(name); }}
}}

class MockEl {{
  constructor(tag = "div") {{
    this.tagName = String(tag).toUpperCase();
    this.id = "";
    this.classList = new MockClassList();
    this.attrs = new Map();
    this.children = [];
    this.parentNode = null;
    this._hidden = false;
    this.hiddenWrites = 0;
    this.disabled = false;
    this.checked = false;
    this.value = "";
    this.title = "";
    this.style = {{ setProperty() {{}} }};
    this.listeners = new Map();
    this._textContent = "";
    this.textWrites = 0;
  }}
  get hidden() {{ return this._hidden; }}
  set hidden(v) {{
    this._hidden = Boolean(v);
    this.hiddenWrites += 1;
  }}
  get textContent() {{ return this._textContent; }}
  set textContent(v) {{
    this._textContent = String(v == null ? "" : v);
    this.textWrites += 1;
  }}
  get className() {{ return Array.from(this.classList.set).join(" "); }}
  set className(v) {{ this.classList = new MockClassList(v); }}
  get firstChild() {{ return this.children[0] || null; }}
  appendChild(c) {{ c.parentNode = this; this.children.push(c); return c; }}
  removeChild(c) {{
    const i = this.children.indexOf(c);
    if (i >= 0) this.children.splice(i, 1);
    c.parentNode = null;
    return c;
  }}
  setAttribute(k, v) {{ this.attrs.set(k, String(v)); }}
  getAttribute(k) {{ return this.attrs.has(k) ? this.attrs.get(k) : null; }}
  removeAttribute(k) {{ this.attrs.delete(k); }}
  addEventListener(type, fn) {{
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }}
  dispatchEvent(ev) {{
    ev.preventDefault = ev.preventDefault || (() => {{}});
    ev.stopPropagation = ev.stopPropagation || (() => {{}});
    ev.target = ev.target || this;
    for (const fn of (this.listeners.get(ev.type) || [])) fn(ev);
  }}
  contains(node) {{
    if (node === this) return true;
    return this.children.some((c) => c.contains(node));
  }}
  getBoundingClientRect() {{
    return {{ left: 0, top: 0, right: 1280, bottom: 800, width: 120, height: 32 }};
  }}
  get offsetWidth() {{ return 272; }}
  get offsetHeight() {{ return 320; }}
  querySelectorAll(sel) {{
    const out = [];
    const visit = (n) => {{
      for (const c of n.children) {{
        if (sel === "span" && c.tagName === "SPAN") out.push(c);
        if (sel === "[data-conn-mode]" && c.getAttribute("data-conn-mode") !== null) out.push(c);
        visit(c);
      }}
    }};
    visit(this);
    return out;
  }}
  querySelector(sel) {{ return this.querySelectorAll(sel)[0] || null; }}
  closest() {{ return null; }}
}}

const byId = new Map();
function reg(id, tag = "div", cls = "") {{
  const el = new MockEl(tag);
  if (id) {{ el.id = id; byId.set(id, el); }}
  if (cls) el.className = cls;
  return el;
}}

const winEl = reg("session-window");
const stageEl = reg("session-stage");
const toastEl = reg("session-toast");
const hudEl = reg("session-hud");
for (let i = 0; i < 9; i++) {{
  const s = new MockEl("span");
  if (i === 8) s.hidden = true;
  hudEl.appendChild(s);
}}
const shieldBtn = reg("btn-shield", "button", "sn-bar__btn");
const securityPopover = reg("security-popover", "section", "sn-popover sn-security");
securityPopover.hidden = true;

const netSignalBtn = reg("btn-net-signal", "button", "sn-bar__btn sn-net-btn is-offline");
const netDetailPopover = reg("net-detail-popover", "section", "sn-popover sn-net-popover");
netDetailPopover.hidden = true;
const netDetailSignal = reg("net-detail-signal", "span", "sn-net-pop__signal is-offline");
const netDetailRtt = reg("net-detail-rtt", "span"); netDetailRtt._textContent = "--";
const netDetailFrameMs = reg("net-detail-frame-ms", "span"); netDetailFrameMs._textContent = "--";
const netDetailFps = reg("net-detail-fps", "span"); netDetailFps._textContent = "--";
const netDetailBitrate = reg("net-detail-bitrate", "span"); netDetailBitrate._textContent = "--";
const netDetailLoss = reg("net-detail-loss", "span"); netDetailLoss._textContent = "--";
const netDetailChannel = reg("net-detail-channel", "span"); netDetailChannel._textContent = "--";
const netDetailRemoteIpRow = reg("net-detail-remote-ip-row", "div", "sn-net-pop__row");
const netDetailRemoteIp = reg("net-detail-remote-ip", "span"); netDetailRemoteIp._textContent = "--";
const netDetailLocalIpRow = reg("net-detail-local-ip-row", "div", "sn-net-pop__row");
const netDetailLocalIp = reg("net-detail-local-ip", "span"); netDetailLocalIp._textContent = "--";
const netDetailSelfNat = reg("net-detail-self-nat", "span"); netDetailSelfNat._textContent = "--";
const netDetailPeerNat = reg("net-detail-peer-nat", "span"); netDetailPeerNat._textContent = "--";
const netDetailDirectDiag = reg("net-detail-direct-diag", "span"); netDetailDirectDiag._textContent = "--";
const netDetailClientVer = reg("net-detail-client-ver", "span"); netDetailClientVer._textContent = "--";
const netDetailClientOs = reg("net-detail-client-os", "span"); netDetailClientOs._textContent = "--";
const netDetailHwCodec = reg("net-detail-hw-codec", "span"); netDetailHwCodec._textContent = "--";
const netDetailCodec = reg("net-detail-codec", "span"); netDetailCodec._textContent = "--";
const netDetailCapture = reg("net-detail-capture", "span"); netDetailCapture._textContent = "--";
const connModeSeg = reg("conn-mode-seg", "div", "sn-seg");
const connModeRelayBtn = reg(null, "button", "sn-seg__btn");
connModeRelayBtn.setAttribute("data-conn-mode", "tcp_relay");
connModeSeg.appendChild(connModeRelayBtn);
const btnStageReconnect = reg("btn-stage-reconnect", "button");

let sessionUpdateCb = null;
let getAppInfoCalls = 0;
let rejectSwitchConnMode = null;
let rejectReconnectNow = null;

const docListeners = new Map();
const document = {{
  readyState: "complete",
  title: "",
  body: new MockEl("body"),
  getElementById: (id) => byId.get(id) || null,
  querySelectorAll: (sel) => (sel === "#conn-mode-seg, #stage-conn-mode-seg" ? [connModeSeg] : []),
  querySelector: () => null,
  createElement: (tag) => new MockEl(tag),
  createElementNS: (_ns, tag) => new MockEl(tag),
  addEventListener: (type, fn) => {{
    if (!docListeners.has(type)) docListeners.set(type, []);
    docListeners.get(type).push(fn);
  }},
}};

const windowObj = {{
  location: {{ search: "", hash: "", assign() {{}} }},
  setTimeout: () => 1,
  clearTimeout: () => {{}},
  setInterval: () => 1,
  clearInterval: () => {{}},
  addEventListener: () => {{}},
  removeEventListener: () => {{}},
  getComputedStyle: () => ({{ lineHeight: "16px" }}),
  requestAnimationFrame: (cb) => cb(),
  RCBridge: {{
    isTauri: true,
    onSessionUpdate: (cb) => {{ sessionUpdateCb = cb; return Promise.resolve(); }},
    sessionSnapshot: () => Promise.resolve(null),
    getAppPrefs: () => Promise.resolve({{}}),
    getAppInfo: () => {{
      getAppInfoCalls += 1;
      return Promise.resolve({{ version: "0.2.36", os: "macOS", arch: "aarch64" }});
    }},
    sessionCommand: () => Promise.resolve(),
    saveStreamPrefs: () => Promise.resolve(),
    listSessionDisplays: () => Promise.resolve(),
    stageRect: () => Promise.resolve(),
    reportStageRect: () => Promise.resolve(),
    setSessionConnectionMode: () => new Promise((_, rej) => {{ rejectSwitchConnMode = rej; }}),
    triggerReconnectNow: () => new Promise((_, rej) => {{ rejectReconnectNow = rej; }}),
  }},
}};

const sandbox = {{
  window: windowObj,
  document,
  URLSearchParams,
  console,
  setTimeout: windowObj.setTimeout,
  clearTimeout: windowObj.clearTimeout,
  setInterval: windowObj.setInterval,
  clearInterval: windowObj.clearInterval,
}};
sandbox.globalThis = sandbox;
vm.createContext(sandbox);

for (const p of scriptPaths) {{
  vm.runInContext(fs.readFileSync(p, "utf8"), sandbox, {{ filename: p }});
}}

async function flush() {{
  for (let i = 0; i < 6; i++) await Promise.resolve();
}}

(async () => {{
  await flush();
  assert.strictEqual(getAppInfoCalls, 1, "getAppInfo must be called exactly once on init");
  assert(netSignalBtn.classList.contains("is-offline"), "initial signal must be offline");
  assert.strictEqual(netDetailPopover.hidden, true, "popover must start hidden");

  // 1) 浮层隐藏时收到 Negotiated / DisplayConfig / Hud，仅更新信号图标，不写浮层内部 DOM
  sessionUpdateCb({{
    kind: "negotiated",
    data: {{
      width: 3024,
      height: 1964,
      fps: 60,
      bitrate_bps: 16000000,
      backend: "videotoolbox+metal",
      watch_only: false,
      transport: "UDP LAN",
      mtls_active: true,
      local_ip: "192.168.1.10",
      remote_ip: "192.168.1.20",
    }},
  }});
  sessionUpdateCb({{
    kind: "display_config",
    data: {{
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
      capture_backend: "SCK",
      encoder_hardware: true,
      presets: [],
    }},
  }});
  sessionUpdateCb({{
    kind: "hud",
    data: {{
      elapsed: "00:00:03",
      transport: "UDP LAN",
      fps: 60,
      bitrate_kbps: 12400,
      rtt_ms: 12.4,
      frame_ms: 8.2,
      loss_pct: 0.0,
      resolution: "3024x1964",
      display_width: 1512,
      display_height: 982,
      display_hidpi: true,
    }},
  }});
  sessionUpdateCb({{
    kind: "network_diagnostics",
    data: {{
      self_nat_type: "apdm_seq",
      self_nat_port_delta: 3,
      self_nat_filtering: "address_port_dependent",
      peer_nat_type: "cone_verified",
      peer_nat_port_delta: 0,
      peer_nat_filtering: "port_independent",
      active_transport: "UDP P2P",
      stages: [
        {{ stage: "signal", outcome: "ok", elapsed_ms: 42 }},
        {{ stage: "udp_p2p", outcome: "ok", elapsed_ms: 180 }},
      ],
      direct_fail_reasons: [],
    }},
  }});

  assert(netSignalBtn.classList.contains("is-good"), "rtt=12.4ms & loss=0% must be is-good");
  assert.strictEqual(netDetailRemoteIp.textWrites, 0, "hidden popover must not write DOM");
  assert.strictEqual(netDetailRtt.textWrites, 0, "hidden popover must not write DOM");
  assert.strictEqual(netDetailSelfNat.textWrites, 0, "hidden popover must not write self-nat DOM");
  assert.strictEqual(netDetailPeerNat.textWrites, 0, "hidden popover must not write peer-nat DOM");
  assert.strictEqual(netDetailDirectDiag.textWrites, 0, "hidden popover must not write direct-diag DOM");
  assert.strictEqual(netDetailDirectDiag.title, "", "hidden popover must not write direct-diag title");

  // 验证任务 6：HUD HiDPI 拆 2 行
  assert.strictEqual(hudEl.children[7].textContent, "1512×982 HiDPI");
  assert.strictEqual(hudEl.children[8].hidden, false);
  assert.strictEqual(hudEl.children[8].textContent, "3024×1964 · HEVC");

  // 2) 点击信号图标展开浮层，立刻渲染全部 15 个字段（含 NAT 与直连诊断）
  netSignalBtn.dispatchEvent({{ type: "click" }});
  assert.strictEqual(netDetailPopover.hidden, false, "popover must open on click");
  assert.strictEqual(netSignalBtn.getAttribute("aria-expanded"), "true");
  assert(netDetailSignal.classList.contains("is-good"));
  assert.strictEqual(netDetailRtt.textContent, "12.4 ms");
  assert.strictEqual(netDetailFrameMs.textContent, "8.2 ms");
  assert.strictEqual(netDetailFps.textContent, "60 fps");
  assert.strictEqual(netDetailBitrate.textContent, "12.4 Mbps");
  assert.strictEqual(netDetailLoss.textContent, "0.0%");
  assert.strictEqual(netDetailChannel.textContent, "UDP 局域网直连");
  assert.strictEqual(netDetailRemoteIp.textContent, "192.168.1.20");
  assert.strictEqual(netDetailLocalIp.textContent, "192.168.1.10");
  assert.strictEqual(netDetailSelfNat.textContent, "顺序对称 Δ+3 · 过滤: 端口受限");
  assert.strictEqual(netDetailPeerNat.textContent, "已验证锥形 · 过滤: 非端口受限");
  assert.strictEqual(netDetailDirectDiag.textContent, "UDP P2P 180ms");
  assert.strictEqual(netDetailDirectDiag.title, "信令 42ms → UDP P2P 180ms");
  assert.strictEqual(netDetailClientVer.textContent, "macOS v0.2.36");
  assert.strictEqual(netDetailClientOs.textContent, "macOS (aarch64)");
  // 未收到 codec_choice_state 结构化加速证据前，不拿 videotoolbox+metal 字符串伪报硬解
  assert.strictEqual(netDetailHwCodec.textContent, "硬编/--");
  assert.strictEqual(netDetailCodec.textContent, "H265");
  assert.strictEqual(netDetailCapture.textContent, "SCK");

  // 2.5) 收到 codec_choice_state 后按结构化证据如实展示硬编/硬解、软解与未确认，以及真实后端提示
  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true,
      probing: false,
      desired_mode: "auto",
      host_actual_codec: "hevc",
      client_rendered_codec: "hevc",
      host_acceleration: "verified_hardware",
      host_backend: "videotoolbox",
      client_acceleration: "declared_hardware",
      client_backend: "videotoolbox",
      switch_state: "confirmed",
      last_reason: "none",
      options: [],
    }},
  }});
  assert.strictEqual(netDetailHwCodec.textContent, "硬编/解码未确认");
  assert.strictEqual(netDetailHwCodec.title, "编码后端: videotoolbox / 解码后端: videotoolbox");

  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true,
      probing: false,
      desired_mode: "auto",
      host_actual_codec: "av1",
      client_rendered_codec: "av1",
      host_acceleration: "verified_hardware",
      host_backend: "nvenc",
      client_acceleration: "verified_hardware",
      client_backend: "videotoolbox",
      switch_state: "confirmed",
      last_reason: "none",
      options: [],
    }},
  }});
  assert.strictEqual(netDetailHwCodec.textContent, "硬编/硬解");
  assert.strictEqual(netDetailHwCodec.title, "编码后端: nvenc / 解码后端: videotoolbox");

  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true,
      probing: false,
      desired_mode: "auto",
      host_actual_codec: "h264",
      client_rendered_codec: "h264",
      host_acceleration: "verified_hardware",
      host_backend: "videotoolbox",
      client_acceleration: "software",
      client_backend: "openh264",
      switch_state: "confirmed",
      last_reason: "none",
      options: [],
    }},
  }});
  assert.strictEqual(netDetailHwCodec.textContent, "硬编/软解");

  sessionUpdateCb({{
    kind: "codec_choice_state",
    data: {{
      v1_active: true,
      probing: false,
      desired_mode: "auto",
      host_actual_codec: "hevc",
      client_rendered_codec: "hevc",
      host_acceleration: "verified_hardware",
      host_backend: "videotoolbox",
      client_acceleration: "declared_hardware",
      client_backend: "videotoolbox",
      switch_state: "confirmed",
      last_reason: "none",
      options: [],
    }},
  }});
  assert.strictEqual(netDetailHwCodec.textContent, "硬编/解码未确认");

  // 3) 信号 3 档颜色切换：warn / poor / good
  sessionUpdateCb({{
    kind: "hud",
    data: {{
      elapsed: "00:00:04",
      transport: "UDP P2P",
      fps: 60,
      bitrate_kbps: 8000,
      rtt_ms: 65.0,
      frame_ms: 14.5,
      loss_pct: 0.2,
      resolution: "1920x1080",
      display_width: 1920,
      display_height: 1080,
      display_hidpi: false,
    }},
  }});
  assert(netSignalBtn.classList.contains("is-warn"), "rtt=65ms must be is-warn");
  assert(netDetailSignal.classList.contains("is-warn"));
  assert.strictEqual(netDetailChannel.textContent, "UDP P2P 直连");
  // 非 HiDPI HUD 保持 1 行，第 9 行隐藏
  assert.strictEqual(hudEl.children[7].textContent, "1920×1080 · HEVC");
  assert.strictEqual(hudEl.children[8].hidden, true);
  assert.strictEqual(hudEl.children[8].textContent, "");

  sessionUpdateCb({{
    kind: "hud",
    data: {{
      elapsed: "00:00:05",
      transport: "UDP P2P",
      fps: 30,
      bitrate_kbps: 2000,
      rtt_ms: 120.0,
      frame_ms: 28.0,
      loss_pct: 4.5,
      resolution: "1920x1080",
    }},
  }});
  assert(netSignalBtn.classList.contains("is-poor"), "rtt=120ms / loss=4.5% must be is-poor");
  assert(netDetailSignal.classList.contains("is-poor"));

  // 4) 切径至 TCP Relay + 软编/软解 + H264 + Fake 采集
  sessionUpdateCb({{
    kind: "negotiated",
    data: {{
      width: 1920,
      height: 1080,
      fps: 60,
      bitrate_bps: 8000000,
      backend: "fake(降级)",
      watch_only: false,
      transport: "TCP Relay",
      mtls_active: true,
      local_ip: "10.0.0.5",
      remote_ip: "203.0.113.8",
    }},
  }});
  sessionUpdateCb({{
    kind: "display_config",
    data: {{
      width: 1920,
      height: 1080,
      display_width: 1920,
      display_height: 1080,
      display_hidpi: false,
      fps: 60,
      native_width: 1920,
      native_height: 1080,
      max_fps: 60,
      codec: "h264",
      supported_codecs: ["h264"],
      client_supports_hevc: false,
      capture_backend: "Fake",
      encoder_hardware: false,
      presets: [],
    }},
  }});
  assert.strictEqual(netDetailChannel.textContent, "mTLS 中继");
  assert.strictEqual(netDetailRemoteIpRow.hidden, true, "relay mode must hide remote IP row");
  assert.strictEqual(netDetailLocalIpRow.hidden, true, "relay mode must hide local IP row");
  assert.strictEqual(netDetailRemoteIp.textContent, "--", "relay mode must not display misleading relay IP as remote IP");
  assert.strictEqual(netDetailLocalIp.textContent, "--", "relay mode must not display local TUN/LAN IP as controller IP");
  assert.strictEqual(netDetailHwCodec.textContent, "软编/软解");
  assert.strictEqual(netDetailCodec.textContent, "H264");
  assert.strictEqual(netDetailCapture.textContent, "Fake");

  // 4b) 中继回退时展示直连失败原因精炼摘要，并在 title 透出完整拼接文本
  sessionUpdateCb({{
    kind: "network_diagnostics",
    data: {{
      self_nat_type: "adm_seq",
      self_nat_port_delta: -1,
      self_nat_filtering: "endpoint_independent",
      peer_nat_type: "apdm_random",
      peer_nat_port_delta: null,
      peer_nat_filtering: "unknown",
      active_transport: "TCP Relay",
      stages: [
        {{ stage: "udp_p2p", outcome: "failed", elapsed_ms: 350 }},
        {{ stage: "tcp_p2p", outcome: "failed", elapsed_ms: 420 }},
        {{ stage: "relay", outcome: "ok", elapsed_ms: 95 }},
      ],
      direct_fail_reasons: [
        "UDP P2P 超时 (双端对称 NAT)",
        "TCP P2P 失败: connection refused",
      ],
    }},
  }});
  assert.strictEqual(netDetailSelfNat.textContent, "地址相关顺序对称 Δ-1 · 过滤: 端点独立");
  assert.strictEqual(netDetailPeerNat.textContent, "随机对称");
  assert(
    netDetailDirectDiag.textContent.includes("等2项"),
    "multi fail reasons must render concise summary with count: " + netDetailDirectDiag.textContent
  );
  assert.strictEqual(
    netDetailDirectDiag.title,
    "UDP P2P 超时 (双端对称 NAT)；TCP P2P 失败: connection refused"
  );
  assert.strictEqual(
    netDetailDirectDiag.getAttribute("title"),
    "UDP P2P 超时 (双端对称 NAT)；TCP P2P 失败: connection refused"
  );

  // 验证 formatNatSummary 全量映射边界、原型安全与数值边界
  const fmtNat = sandbox.__rcSession.formatNatSummary;
  assert.strictEqual(fmtNat("public", null, null), "公网直连");
  assert.strictEqual(fmtNat("cone_unverified", 0, null), "未验证锥形");
  assert.strictEqual(fmtNat("adm_random", 5, null), "地址相关随机对称");
  assert.strictEqual(fmtNat("udp_blocked", null, "unknown"), "UDP 受阻");
  assert.strictEqual(fmtNat("unknown", null, null), "未知");
  assert.strictEqual(fmtNat("", null, null), "--");
  assert.strictEqual(fmtNat("constructor", true, "toString"), "未知");
  assert.strictEqual(fmtNat("apdm_seq", true, null), "顺序对称");
  assert.strictEqual(fmtNat("apdm_seq", "", null), "顺序对称");

  const fmtDiag = sandbox.__rcSession.formatDirectDiagSummary;
  const emptyDiag = fmtDiag(null);
  assert.strictEqual(emptyDiag.text, "--");
  assert.strictEqual(emptyDiag.title, "");
  assert.strictEqual(
    fmtDiag({{
      active_transport: "UDP LAN",
      stages: [{{ stage: "lan", outcome: "ok", elapsed_ms: 12 }}],
      direct_fail_reasons: [],
    }}).text,
    "LAN 12ms"
  );
  assert.strictEqual(
    fmtDiag({{
      active_transport: "TCP P2P",
      stages: [{{ stage: "tcp_p2p", outcome: "ok", elapsed_ms: 420 }}],
      direct_fail_reasons: [],
    }}).text,
    "TCP P2P 420ms"
  );
  assert.strictEqual(
    fmtDiag({{
      active_transport: "UDP P2P",
      stages: [{{ stage: "udp_p2p", outcome: "ok", elapsed_ms: "" }}],
      direct_fail_reasons: [],
    }}).text,
    "UDP P2P"
  );
  assert.strictEqual(
    fmtDiag({{
      active_transport: "UDP P2P",
      stages: [{{ stage: "constructor", outcome: "ok", elapsed_ms: false }}],
      direct_fail_reasons: [],
    }}).text,
    "constructor"
  );
  const longReason =
    "UDP P2P 穿透在双方企业级随机对称 NAT 环境下全部候选端口探测超时且被防火墙丢弃";
  const longDiag = fmtDiag({{
    active_transport: "TCP Relay",
    stages: [{{ stage: "udp_p2p", outcome: "failed", elapsed_ms: 350 }}],
    direct_fail_reasons: [longReason],
  }});
  assert(
    longDiag.text.endsWith("…") && longDiag.text.length === 32,
    "single long fail reason must truncate to 32 chars with ellipsis: " + longDiag.text
  );
  assert.strictEqual(longDiag.title, longReason);

  // 4c) reconnecting 事件必须清空 3 个诊断字段回 "--" 并移除 title，同时恢复 IP 行可见
  sessionUpdateCb({{
    kind: "reconnecting",
    data: {{ attempt: 1, max_attempts: 8, reason: "网络中断" }},
  }});
  assert.strictEqual(netDetailRemoteIpRow.hidden, false, "reconnecting must restore remote IP row visibility");
  assert.strictEqual(netDetailLocalIpRow.hidden, false, "reconnecting must restore local IP row visibility");
  assert.strictEqual(netDetailSelfNat.textContent, "--");
  assert.strictEqual(netDetailPeerNat.textContent, "--");
  assert.strictEqual(netDetailDirectDiag.textContent, "--");
  assert.strictEqual(netDetailDirectDiag.title, "");
  assert.strictEqual(netDetailDirectDiag.getAttribute("title"), null);

  // 4d) isRelayTransport 全量中继变体与直连通道区分验证
  const isRelay = sandbox.__rcSession.isRelayTransport;
  for (const relayName of [
    "TCP Relay",
    "tcp relay",
    "mTLS Relay",
    "mtls_relay",
    "mtls-relay",
    "Relay",
    "tcp_relay",
    "tcp-relay",
    "mTLS 中继",
    "TCP 中继",
    "中继",
  ]) {{
    assert.strictEqual(isRelay(relayName), true, "expected relay transport: " + relayName);
    assert.strictEqual(
      sandbox.__rcSession.formatEncryptedChannel(relayName, false),
      "mTLS 中继",
      "relay channel must normalize without unencrypted suffix: " + relayName
    );
  }}
  for (const directName of ["UDP LAN", "UDP P2P", "TCP P2P", ""]) {{
    assert.strictEqual(isRelay(directName), false, "expected non-relay transport: " + directName);
  }}

  // 4e) 乱序与热切回归：Relay 阶段绝不缓存旧 IP，后续直连 Hud 先于新 Negotiated 到达不泄漏中继/TUN IP；
  //     活跃态 Relay -> UDP P2P 直接热切恢复两行显示并更新为新直连 IP；仅 Hud 切回 Relay 同步隐藏两行
  sessionUpdateCb({{
    kind: "negotiated",
    data: {{
      width: 1920,
      height: 1080,
      fps: 60,
      bitrate_bps: 8000000,
      backend: "videotoolbox+metal",
      watch_only: false,
      transport: "TCP Relay",
      mtls_active: true,
      local_ip: "172.19.0.1",
      remote_ip: "203.0.113.99",
    }},
  }});
  assert.strictEqual(netDetailRemoteIpRow.hidden, true);
  assert.strictEqual(netDetailLocalIpRow.hidden, true);
  sessionUpdateCb({{
    kind: "hud",
    data: {{
      elapsed: "00:00:10",
      transport: "UDP P2P",
      fps: 60,
      bitrate_kbps: 10000,
      rtt_ms: 20.0,
      frame_ms: 8.0,
      loss_pct: 0.0,
      resolution: "1920x1080",
    }},
  }});
  assert.strictEqual(netDetailRemoteIpRow.hidden, false, "direct HUD transport must show remote IP row");
  assert.strictEqual(netDetailLocalIpRow.hidden, false, "direct HUD transport must show local IP row");
  assert.strictEqual(netDetailRemoteIp.textContent, "--", "out-of-order direct HUD must NOT leak cached relay IP");
  assert.strictEqual(netDetailLocalIp.textContent, "--", "out-of-order direct HUD must NOT leak cached TUN IP");
  sessionUpdateCb({{
    kind: "negotiated",
    data: {{
      width: 1920,
      height: 1080,
      fps: 60,
      bitrate_bps: 12000000,
      backend: "videotoolbox+metal",
      watch_only: false,
      transport: "UDP P2P",
      mtls_active: true,
      local_ip: "198.51.100.10",
      remote_ip: "203.0.113.55",
    }},
  }});
  assert.strictEqual(netDetailRemoteIpRow.hidden, false);
  assert.strictEqual(netDetailLocalIpRow.hidden, false);
  assert.strictEqual(netDetailRemoteIp.textContent, "203.0.113.55");
  assert.strictEqual(netDetailLocalIp.textContent, "198.51.100.10");
  sessionUpdateCb({{
    kind: "hud",
    data: {{
      elapsed: "00:00:12",
      transport: "TCP Relay",
      fps: 60,
      bitrate_kbps: 8000,
      rtt_ms: 45.0,
      frame_ms: 10.0,
      loss_pct: 0.0,
      resolution: "1920x1080",
    }},
  }});
  assert.strictEqual(netDetailRemoteIpRow.hidden, true, "HUD relay downgrade must hide remote IP row");
  assert.strictEqual(netDetailLocalIpRow.hidden, true, "HUD relay downgrade must hide local IP row");
  assert.strictEqual(netDetailRemoteIp.textContent, "--");
  assert.strictEqual(netDetailLocalIp.textContent, "--");

  // 4f) 浮层隐藏态切入 Relay 零内部 DOM 写入（包含 hidden 写入），再次点击展开时呈隐藏态
  netSignalBtn.dispatchEvent({{ type: "click" }});
  assert.strictEqual(netDetailPopover.hidden, true, "toggle click must close net popover");
  const hiddenWritesBefore = netDetailRemoteIpRow.hiddenWrites + netDetailLocalIpRow.hiddenWrites;
  const textWritesBefore = netDetailRemoteIp.textWrites + netDetailLocalIp.textWrites;
  sessionUpdateCb({{
    kind: "negotiated",
    data: {{
      width: 1920,
      height: 1080,
      fps: 60,
      bitrate_bps: 8000000,
      backend: "fake(降级)",
      watch_only: false,
      transport: "mTLS 中继",
      mtls_active: true,
      local_ip: "172.19.0.1",
      remote_ip: "203.0.113.8",
    }},
  }});
  assert.strictEqual(
    netDetailRemoteIpRow.hiddenWrites + netDetailLocalIpRow.hiddenWrites,
    hiddenWritesBefore,
    "hidden popover must perform zero row.hidden DOM writes on Relay negotiated"
  );
  assert.strictEqual(
    netDetailRemoteIp.textWrites + netDetailLocalIp.textWrites,
    textWritesBefore,
    "hidden popover must perform zero IP textContent DOM writes on Relay negotiated"
  );
  netSignalBtn.dispatchEvent({{ type: "click" }});
  assert.strictEqual(netDetailPopover.hidden, false);
  assert.strictEqual(netDetailRemoteIpRow.hidden, true);
  assert.strictEqual(netDetailLocalIpRow.hidden, true);

  // 恢复已连接态以继续后续互斥与断连回归
  sessionUpdateCb({{
    kind: "negotiated",
    data: {{
      width: 1920,
      height: 1080,
      fps: 60,
      bitrate_bps: 8000000,
      backend: "fake(降级)",
      watch_only: false,
      transport: "TCP Relay",
      mtls_active: true,
      local_ip: "10.0.0.5",
      remote_ip: "203.0.113.8",
    }},
  }});
  sessionUpdateCb({{
    kind: "network_diagnostics",
    data: {{
      self_nat_type: "cone_verified",
      self_nat_port_delta: 0,
      self_nat_filtering: "port_independent",
      peer_nat_type: "apdm_random",
      peer_nat_port_delta: null,
      peer_nat_filtering: null,
      active_transport: "TCP Relay",
      stages: [{{ stage: "relay", outcome: "ok", elapsed_ms: 88 }}],
      direct_fail_reasons: ["UDP P2P 超时"],
    }},
  }});

  // 5) 与安全气泡互斥
  shieldBtn.dispatchEvent({{ type: "click" }});
  assert.strictEqual(netDetailPopover.hidden, true, "opening security popover must close net popover");
  assert.strictEqual(securityPopover.hidden, false);

  // 6) 断连后清空会话缓存，防止残留上一会话 IP/硬件信息，信号呈红 1 格
  sessionUpdateCb({{
    kind: "ended",
    data: {{ reason: "对端断开" }},
  }});
  assert(netSignalBtn.classList.contains("is-poor"), "disconnected after connected must be is-poor");
  netSignalBtn.dispatchEvent({{ type: "click" }});
  assert.strictEqual(netDetailRemoteIpRow.hidden, false, "ended state must restore remote IP row visibility");
  assert.strictEqual(netDetailLocalIpRow.hidden, false, "ended state must restore local IP row visibility");
  assert.strictEqual(netDetailRemoteIp.textContent, "--");
  assert.strictEqual(netDetailLocalIp.textContent, "--");
  assert.strictEqual(netDetailSelfNat.textContent, "--");
  assert.strictEqual(netDetailPeerNat.textContent, "--");
  assert.strictEqual(netDetailDirectDiag.textContent, "--");
  assert.strictEqual(netDetailDirectDiag.title, "");
  assert.strictEqual(netDetailDirectDiag.getAttribute("title"), null);
  assert.strictEqual(netDetailHwCodec.textContent, "--");
  assert.strictEqual(netDetailCapture.textContent, "--");
  assert.strictEqual(getAppInfoCalls, 1, "getAppInfo must never be polled");

  // 7) 回归测试（P1）：活跃绿 3 格下触发 switchConnectionMode，协商中信号立即切灰且清空旧 IP，reject 后呈红 1 格且无残留
  sessionUpdateCb({{
    kind: "negotiated",
    data: {{
      width: 1920,
      height: 1080,
      fps: 60,
      bitrate_bps: 10000000,
      backend: "videotoolbox+metal",
      watch_only: false,
      transport: "UDP LAN",
      mtls_active: true,
      local_ip: "192.168.10.2",
      remote_ip: "192.168.10.3",
    }},
  }});
  assert(netSignalBtn.classList.contains("is-good"), "re-established session must be is-good");
  assert.strictEqual(netDetailRemoteIpRow.hidden, false, "direct LAN session must show remote IP row");
  assert.strictEqual(netDetailLocalIpRow.hidden, false, "direct LAN session must show local IP row");
  assert.strictEqual(netDetailRemoteIp.textContent, "192.168.10.3");
  assert.strictEqual(netDetailLocalIp.textContent, "192.168.10.2");
  connModeRelayBtn.dispatchEvent({{ type: "click" }});
  assert(netSignalBtn.classList.contains("is-offline"), "switchConnectionMode connecting must reset signal to is-offline");
  netSignalBtn.dispatchEvent({{ type: "click" }});
  assert.strictEqual(netDetailRemoteIpRow.hidden, false, "switchConnectionMode connecting must keep remote IP row visible");
  assert.strictEqual(netDetailLocalIpRow.hidden, false, "switchConnectionMode connecting must keep local IP row visible");
  assert.strictEqual(netDetailRemoteIp.textContent, "--", "switchConnectionMode connecting must clear stale remoteIp");
  assert.strictEqual(netDetailLocalIp.textContent, "--", "switchConnectionMode connecting must clear stale localIp");
  rejectSwitchConnMode("precheck failed");
  await flush();
  assert(netSignalBtn.classList.contains("is-poor"), "switchConnectionMode reject must transition signal to is-poor");
  assert.strictEqual(netDetailRemoteIp.textContent, "--");

  // 8) 回归测试（P1）：ended 态点击重新连接（triggerStageReconnectNow），connecting 期间切灰，reject 后切回红 1 格
  btnStageReconnect.dispatchEvent({{ type: "click" }});
  assert(netSignalBtn.classList.contains("is-offline"), "triggerStageReconnectNow connecting must switch signal to is-offline");
  rejectReconnectNow("dial timeout");
  await flush();
  assert(netSignalBtn.classList.contains("is-poor"), "triggerStageReconnectNow reject must restore signal to is-poor");
}})().catch((err) => {{
  console.error(err);
  process.exit(1);
}});
"##,
    );

    let out = Command::new("node")
        .arg("-e")
        .arg(&driver)
        .output()
        .expect("spawn node for net popover & hud UI test");
    assert!(
        out.status.success(),
        "Node net popover & hud UI test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn late_mount_interleaved_diagnostics_before_connecting_preserved() {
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
    .expect("serialize script paths");

    let driver = format!(
        r##"
const fs = require("fs");
const vm = require("vm");
const assert = require("assert");

const scriptPaths = {scripts_json};

class MockClassList {{
  constructor(initial = "") {{
    this.set = new Set(String(initial).split(/\s+/).filter(Boolean));
  }}
  add(...names) {{ names.forEach((n) => this.set.add(n)); }}
  remove(...names) {{ names.forEach((n) => this.set.delete(n)); }}
  toggle(name, force) {{
    if (force === undefined) {{
      if (this.set.has(name)) {{ this.set.delete(name); return false; }}
      this.set.add(name); return true;
    }}
    if (force) this.set.add(name); else this.set.delete(name);
    return Boolean(force);
  }}
  contains(name) {{ return this.set.has(name); }}
}}

class MockEl {{
  constructor(tag = "div") {{
    this.tagName = String(tag).toUpperCase();
    this.id = "";
    this.classList = new MockClassList();
    this.attrs = new Map();
    this.children = [];
    this.parentNode = null;
    this.hidden = false;
    this.title = "";
    this.style = {{ setProperty() {{}} }};
    this.listeners = new Map();
    this._textContent = "";
    this.textWrites = 0;
  }}
  get textContent() {{ return this._textContent; }}
  set textContent(v) {{
    this._textContent = String(v == null ? "" : v);
    this.textWrites += 1;
  }}
  get className() {{ return Array.from(this.classList.set).join(" "); }}
  set className(v) {{ this.classList = new MockClassList(v); }}
  get firstChild() {{ return this.children[0] || null; }}
  appendChild(c) {{ c.parentNode = this; this.children.push(c); return c; }}
  removeChild(c) {{
    const i = this.children.indexOf(c);
    if (i >= 0) this.children.splice(i, 1);
    c.parentNode = null;
    return c;
  }}
  setAttribute(k, v) {{ this.attrs.set(k, String(v)); }}
  getAttribute(k) {{ return this.attrs.has(k) ? this.attrs.get(k) : null; }}
  removeAttribute(k) {{ this.attrs.delete(k); }}
  addEventListener(type, fn) {{
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }}
  dispatchEvent(ev) {{
    ev.preventDefault = ev.preventDefault || (() => {{}});
    ev.stopPropagation = ev.stopPropagation || (() => {{}});
    ev.target = ev.target || this;
    for (const fn of (this.listeners.get(ev.type) || [])) fn(ev);
  }}
  contains(node) {{ return node === this || this.children.some((c) => c.contains(node)); }}
  getBoundingClientRect() {{ return {{ left: 0, top: 0, right: 1280, bottom: 800, width: 120, height: 32 }}; }}
  get offsetWidth() {{ return 272; }}
  get offsetHeight() {{ return 320; }}
  querySelectorAll() {{ return []; }}
  querySelector() {{ return null; }}
  closest() {{ return null; }}
}}

const byId = new Map();
function reg(id, tag = "div", cls = "") {{
  const el = new MockEl(tag);
  if (id) {{ el.id = id; byId.set(id, el); }}
  if (cls) el.className = cls;
  return el;
}}

reg("session-window");
reg("session-stage");
reg("session-toast");
const netSignalBtn = reg("btn-net-signal", "button", "sn-bar__btn sn-net-btn is-offline");
const netDetailPopover = reg("net-detail-popover", "section", "sn-popover sn-net-popover");
netDetailPopover.hidden = true;
reg("net-detail-signal", "span", "sn-net-pop__signal is-offline");
const netDetailSelfNat = reg("net-detail-self-nat", "span"); netDetailSelfNat._textContent = "--";
const netDetailPeerNat = reg("net-detail-peer-nat", "span"); netDetailPeerNat._textContent = "--";
const netDetailDirectDiag = reg("net-detail-direct-diag", "span"); netDetailDirectDiag._textContent = "--";

let sessionUpdateCb = null;
let resolveSnapshot = null;

const document = {{
  readyState: "complete",
  title: "",
  body: new MockEl("body"),
  getElementById: (id) => byId.get(id) || null,
  querySelectorAll: () => [],
  querySelector: () => null,
  createElement: (tag) => new MockEl(tag),
  createElementNS: (_ns, tag) => new MockEl(tag),
  addEventListener: () => {{}},
}};

const windowObj = {{
  location: {{ search: "", hash: "", assign() {{}} }},
  setTimeout: () => 1,
  clearTimeout: () => {{}},
  setInterval: () => 1,
  clearInterval: () => {{}},
  addEventListener: () => {{}},
  removeEventListener: () => {{}},
  getComputedStyle: () => ({{ lineHeight: "16px" }}),
  requestAnimationFrame: (cb) => cb(),
  RCBridge: {{
    isTauri: true,
    onSessionUpdate: (cb) => {{ sessionUpdateCb = cb; return Promise.resolve(); }},
    sessionSnapshot: () => new Promise((res) => {{ resolveSnapshot = res; }}),
    getAppPrefs: () => Promise.resolve({{}}),
    getAppInfo: () => Promise.resolve({{ version: "0.2.46", os: "macOS", arch: "aarch64" }}),
    sessionCommand: () => Promise.resolve(),
    saveStreamPrefs: () => Promise.resolve(),
    listSessionDisplays: () => Promise.resolve(),
    stageRect: () => Promise.resolve(),
    reportStageRect: () => Promise.resolve(),
  }},
}};

const sandbox = {{
  window: windowObj,
  document,
  URLSearchParams,
  console,
  setTimeout: windowObj.setTimeout,
  clearTimeout: windowObj.clearTimeout,
  setInterval: windowObj.setInterval,
  clearInterval: windowObj.clearInterval,
}};
sandbox.globalThis = sandbox;
vm.createContext(sandbox);

for (const p of scriptPaths) {{
  vm.runInContext(fs.readFileSync(p, "utf8"), sandbox, {{ filename: p }});
}}

async function flush() {{
  for (let i = 0; i < 6; i++) await Promise.resolve();
}}

(async () => {{
  await flush();
  assert(typeof sessionUpdateCb === "function", "onSessionUpdate listener must be registered");
  assert(typeof resolveSnapshot === "function", "sessionSnapshot must be in flight");

  // 模拟晚挂载交错：在 idle 态先收到辅助重放 network_diagnostics，随后 sessionSnapshot() 才返回 connecting
  sessionUpdateCb({{
    kind: "network_diagnostics",
    data: {{
      self_nat_type: "apdm_seq",
      self_nat_port_delta: 2,
      self_nat_filtering: "port_independent",
      peer_nat_type: "cone_verified",
      peer_nat_port_delta: 0,
      peer_nat_filtering: "endpoint_independent",
      active_transport: null,
      stages: [{{ stage: "signal", outcome: "ok", elapsed_ms: 35 }}],
      direct_fail_reasons: [],
    }},
  }});
  assert.strictEqual(netDetailSelfNat.textWrites, 0, "hidden popover must not write DOM before open");

  resolveSnapshot({{
    kind: "connecting",
    data: {{ phase: "punching", watch_only: false }},
  }});
  await flush();

  // 打开浮层，3 个诊断字段必须完整保留，不得被 idle -> connecting 误清零
  netSignalBtn.dispatchEvent({{ type: "click" }});
  assert.strictEqual(netDetailPopover.hidden, false);
  assert.strictEqual(netDetailSelfNat.textContent, "顺序对称 Δ+2 · 过滤: 非端口受限");
  assert.strictEqual(netDetailPeerNat.textContent, "已验证锥形 · 过滤: 端点独立");
  assert.strictEqual(netDetailDirectDiag.textContent, "信令 35ms");
  assert.strictEqual(netDetailDirectDiag.title, "信令 35ms");

  // 随后收到 reconnecting 时，3 个诊断字段必须清空回 "--"
  sessionUpdateCb({{
    kind: "reconnecting",
    data: {{ attempt: 1, max_attempts: 8, reason: "链路切换" }},
  }});
  assert.strictEqual(netDetailSelfNat.textContent, "--");
  assert.strictEqual(netDetailPeerNat.textContent, "--");
  assert.strictEqual(netDetailDirectDiag.textContent, "--");
  assert.strictEqual(netDetailDirectDiag.title, "");
  assert.strictEqual(netDetailDirectDiag.getAttribute("title"), null);
}})().catch((err) => {{
  console.error(err);
  process.exit(1);
}});
"##,
    );

    let out = Command::new("node")
        .arg("-e")
        .arg(&driver)
        .output()
        .expect("spawn node for late-mount diagnostics test");
    assert!(
        out.status.success(),
        "Node late-mount diagnostics test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
