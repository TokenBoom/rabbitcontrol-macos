//! `#10` 输入链路回归测试：keyup 追踪防卡键、失焦/浮层/观看模式/⌘组合键释放、swallow 复位，
//! 以及后续补充的终端 onBinary 与大段粘贴分片队列测试。

use std::path::PathBuf;
use std::process::Command;

fn ui_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn session_input_keyup_tracking_prevents_stuck_keys_across_blur_popover_modal_watch_and_meta() {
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
const docListeners = Object.create(null);
const winListeners = Object.create(null);

function makeEl(id, tag) {{
  const attrs = Object.create(null);
  const classes = new Set();
  const elListeners = Object.create(null);
  const el = {{
    id: id || "",
    tagName: (tag || "DIV").toUpperCase(),
    parentNode: null,
    hidden: true,
    disabled: false,
    checked: false,
    value: "",
    textContent: "",
    className: "",
    style: {{ cursor: "" }},
    dataset: Object.create(null),
    children: [],
    classList: {{
      add: (c) => classes.add(c),
      remove: (c) => classes.delete(c),
      contains: (c) => classes.has(c),
      toggle: (c, f) => (f === undefined ? (classes.has(c) ? classes.delete(c) : classes.add(c)) : (f ? classes.add(c) : classes.delete(c))),
    }},
    setAttribute: (k, v) => {{ attrs[k] = String(v); }},
    getAttribute: (k) => (Object.prototype.hasOwnProperty.call(attrs, k) ? attrs[k] : null),
    removeAttribute: (k) => {{ delete attrs[k]; }},
    addEventListener: (ev, fn) => {{ (elListeners[ev] = elListeners[ev] || []).push(fn); }},
    dispatchEvent: (ev) => {{
      const list = elListeners[ev.type] || [];
      for (const fn of list) fn(ev);
    }},
    querySelector: () => null,
    querySelectorAll: () => [],
    appendChild: (c) => {{ el.children.push(c); return c; }},
    contains: (t) => t === el,
    closest: () => null,
    getBoundingClientRect: () => ({{ left: 0, top: 0, width: 1280, height: 720, right: 1280, bottom: 720 }}),
    focus: () => {{}},
    setPointerCapture: () => {{}},
    releasePointerCapture: () => {{}},
  }};
  return el;
}}

const elements = Object.create(null);
const getEl = (id) => {{
  if (!elements[id]) {{
    elements[id] = makeEl(id);
  }}
  return elements[id];
}};
getEl("session-window").hidden = false;
getEl("session-stage").hidden = false;
getEl("shortcuts-modal-backdrop").hidden = true;
getEl("shortcuts-list").hidden = false;
getEl("sn-menu").hidden = true;
getEl("btn-ctrl").hidden = false;
getEl("privacy-modal-backdrop").hidden = true;
getEl("privacy-preview-overlay").hidden = true;
getEl("remote-update-modal-backdrop").hidden = true;
getEl("screen-name").parentNode = getEl("screen-tab");

const sentInputs = [];
let watchOnlyCalls = [];
const tapSuspendCalls = [];

const documentObj = {{
  readyState: "complete",
  hidden: false,
  body: makeEl("body", "BODY"),
  documentElement: makeEl("html", "HTML"),
  getElementById: (id) => getEl(id),
  createElement: (tag) => makeEl("", tag),
  createElementNS: (_ns, tag) => makeEl("", tag),
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: (ev, fn) => {{ (docListeners[ev] = docListeners[ev] || []).push(fn); }},
  dispatchEvent: (ev) => {{
    for (const fn of docListeners[ev.type] || []) fn(ev);
  }},
}};

const windowObj = {{
  document: documentObj,
  location: {{ search: "", hash: "" }},
  navigator: {{ platform: "MacIntel" }},
  innerWidth: 1280,
  innerHeight: 800,
  devicePixelRatio: 2,
  setTimeout: (fn) => 1,
  clearTimeout: () => {{}},
  setInterval: () => 1,
  clearInterval: () => {{}},
  getComputedStyle: () => ({{ lineHeight: "16px", getPropertyValue: () => "" }}),
  addEventListener: (ev, fn) => {{ (winListeners[ev] = winListeners[ev] || []).push(fn); }},
  RCBridge: {{
    isTauri: true,
    sendInputEvent: (ev) => {{
      sentInputs.push(ev);
      return Promise.resolve();
    }},
    stageRect: () => Promise.resolve(),
    setSessionWatchOnly: (enabled) => {{
      watchOnlyCalls.push({{ enabled, inputCountAtCall: sentInputs.length }});
      return Promise.resolve();
    }},
    onSessionUpdate: () => Promise.resolve(() => {{}}),
    onActiveSessionState: () => Promise.resolve(() => {{}}),
    sessionSnapshot: () => Promise.resolve(null),
    getAppPrefs: () => Promise.resolve({{}}),
    getSessionHostVersion: () => Promise.resolve(null),
    getActiveSessionInfo: () => Promise.resolve(null),
    sessionCommand: () => Promise.resolve(),
    isSessionFullscreen: () => Promise.resolve(false),
    onCapsLockBaseline: (cb) => {{
      windowObj.__capsBaselineCb = cb;
      return Promise.resolve(() => {{}});
    }},
    setSessionShortcutTapSuspended: (suspended) => {{
      tapSuspendCalls.push(Boolean(suspended));
      return Promise.resolve();
    }},
  }},
  RCErrorDisplay: {{
    isModalOpen: () => false,
    closeModal: () => {{}},
    extractUiError: () => null,
    showToast: () => false,
  }},
}};

const sandbox = {{
  window: windowObj,
  document: documentObj,
  navigator: windowObj.navigator,
  console,
  globalThis: null,
  Map,
  Set,
  Promise,
  Array,
  Object,
  Number,
  String,
  Boolean,
  Math,
  Date,
  isFinite,
  parseFloat,
  parseInt,
  Uint8ClampedArray,
  URLSearchParams,
}};
sandbox.globalThis = sandbox;
vm.createContext(sandbox);

for (const p of scriptPaths) {{
  vm.runInContext(fs.readFileSync(p, "utf8"), sandbox, {{ filename: p }});
}}

const ns = sandbox.__rcSession;
const ctx = ns.createSessionContext();
ns.initHud(ctx);
ns.initMenus(ctx);
ns.initNetPopover(ctx);
ns.initQuality(ctx);
ns.initResolution(ctx);
ns.initSecurity(ctx);
ns.initRemoteUpdate(ctx);
ns.initCursor(ctx);
ns.initInput(ctx);

ctx.state.realSessionActive = true;
ctx.state.sessionLifecycleState = "active";
ctx.state.watchMode = false;

// 清除初始化阶段产生的无关事件（如有）
sentInputs.length = 0;

function fireDoc(type, ev) {{
  const e = Object.assign({{
    type,
    target: getEl("session-stage"),
    preventDefault: () => {{}},
    ctrlKey: false,
    shiftKey: false,
    altKey: false,
    metaKey: false,
  }}, ev);
  for (const fn of docListeners[type] || []) fn(e);
}}

function fireWin(type) {{
  for (const fn of winListeners[type] || []) fn({{ type }});
}}

// 1) 按住 ShiftLeft + KeyA -> blur (模拟 ⌘Tab 切走) -> 必须先放 KeyA 再放 ShiftLeft；切回后松开不重复发
fireDoc("keydown", {{ code: "ShiftLeft", key: "Shift", shiftKey: true }});
fireDoc("keydown", {{ code: "KeyA", key: "A", shiftKey: true }});
assert.strictEqual(sentInputs.length, 2);
fireWin("blur");
assert.strictEqual(sentInputs.length, 4);
assert.deepStrictEqual(Object.assign({{}}, sentInputs[2]), {{
  kind: "key", code: "KeyA", pressed: false, ctrl: false, shift: true, alt: false, meta: false
}});
assert.deepStrictEqual(Object.assign({{}}, sentInputs[3]), {{
  kind: "key", code: "ShiftLeft", pressed: false, ctrl: false, shift: false, alt: false, meta: false
}});
// 切回后松开已释放的键，不再重复发送
fireDoc("keyup", {{ code: "ShiftLeft", key: "Shift", shiftKey: false }});
assert.strictEqual(sentInputs.length, 4);

// 2) swallowEscapeKeyup 在失焦时必须复位：先 Esc 关菜单 -> blur -> 切回后透传 Esc down + up 不得被吞
sentInputs.length = 0;
ctx.fn.openPopover(getEl("sn-menu"), getEl("btn-ctrl"), "right");
assert.ok(ctx.state.openPopover);
fireDoc("keydown", {{ code: "Escape", key: "Escape" }});
assert.strictEqual(ctx.state.openPopover, null);
assert.strictEqual(sentInputs.length, 0, "关闭菜单的 Esc 不应发给被控端");
fireWin("blur");
fireDoc("keydown", {{ code: "Escape", key: "Escape" }});
fireDoc("keyup", {{ code: "Escape", key: "Escape" }});
assert.strictEqual(sentInputs.length, 2, "blur 复位 swallow 后下一次 Esc down+up 必须成对送达");
assert.strictEqual(sentInputs[0].pressed, true);
assert.strictEqual(sentInputs[1].pressed, false);

// 3) 按下普通键后直接进入 watchMode（模拟竞态）：后续 keyup 仍必须转发 pressed:false
sentInputs.length = 0;
fireDoc("keydown", {{ code: "KeyB", key: "b" }});
ctx.state.watchMode = true;
fireDoc("keyup", {{ code: "KeyB", key: "b" }});
assert.strictEqual(sentInputs.length, 2);
assert.strictEqual(sentInputs[1].code, "KeyB");
assert.strictEqual(sentInputs[1].pressed, false);
ctx.state.watchMode = false;

// 4) 按下键后打开 popover：打开瞬间立即补发 pressed:false
sentInputs.length = 0;
fireDoc("keydown", {{ code: "ControlLeft", key: "Control", ctrlKey: true }});
ctx.fn.openPopover(getEl("sn-menu"), getEl("btn-ctrl"), "right");
assert.strictEqual(sentInputs.length, 2);
assert.strictEqual(sentInputs[1].code, "ControlLeft");
assert.strictEqual(sentInputs[1].pressed, false);
ctx.fn.closePopover();

// 5) macOS ⌘+C 吞 keyup 兜底：KeyW 在 Meta 之前按下，KeyC 在 Meta 之后按下；
//    MetaLeft 抬起时必须补发 KeyC up，但绝不误释放仍在按住的 KeyW
sentInputs.length = 0;
fireDoc("keydown", {{ code: "KeyW", key: "w", metaKey: false }});
fireDoc("keydown", {{ code: "MetaLeft", key: "Meta", metaKey: true }});
fireDoc("keydown", {{ code: "KeyC", key: "c", metaKey: true }});
// macOS WKWebView 不派发 KeyC keyup，直接派发 MetaLeft keyup
fireDoc("keyup", {{ code: "MetaLeft", key: "Meta", metaKey: false }});
assert.strictEqual(sentInputs.length, 5);
assert.strictEqual(sentInputs[3].code, "MetaLeft");
assert.strictEqual(sentInputs[3].pressed, false);
assert.strictEqual(sentInputs[4].code, "KeyC");
assert.strictEqual(sentInputs[4].pressed, false);
// KeyW 仍在追踪中，后续正常松开时发送 KeyW up
fireDoc("keyup", {{ code: "KeyW", key: "w", metaKey: false }});
assert.strictEqual(sentInputs.length, 6);
assert.strictEqual(sentInputs[5].code, "KeyW");
assert.strictEqual(sentInputs[5].pressed, false);

// 6) CapsLock 锁存键（#54 OS 基线播种 + 中文输入法短按 keyup(false) 去重 + 边沿脉冲归一化 + repeat 过滤）
sentInputs.length = 0;
const withCaps = (on) => ({{ getModifierState: (k) => k === "CapsLock" && Boolean(on) }});
assert.strictEqual(typeof windowObj.__capsBaselineCb, "function", "必须订阅 onCapsLockBaseline");
// 6a. 获焦/建连由后端播种 OS 基线 false 后，中文输入法短按触发独立 keyup(false) 或 keydown(false)：绝不误发翻转脉冲
windowObj.__capsBaselineCb(false);
fireDoc("keyup", Object.assign({{ code: "CapsLock", key: "CapsLock" }}, withCaps(false)));
fireDoc("keydown", Object.assign({{ code: "CapsLock", key: "CapsLock", repeat: false }}, withCaps(false)));
assert.strictEqual(sentInputs.length, 0, "已播种基线 false 时中文输入法短按 keyup/keydown(false) 不得误发翻转脉冲");
// 6b. 真正开启 CapsLock（keydown 且 CapsLock=true）：产出 [true, false] 完整边沿脉冲；repeat 与同态 keyup 均去重
fireDoc("keydown", Object.assign({{ code: "CapsLock", key: "CapsLock", repeat: false }}, withCaps(true)));
assert.strictEqual(sentInputs.length, 2, "CapsLock 翻转开启必须输出 [down, up] 脉冲");
assert.strictEqual(sentInputs[0].code, "CapsLock");
assert.strictEqual(sentInputs[0].pressed, true);
assert.strictEqual(sentInputs[1].code, "CapsLock");
assert.strictEqual(sentInputs[1].pressed, false);
fireDoc("keydown", Object.assign({{ code: "CapsLock", key: "CapsLock", repeat: true }}, withCaps(false)));
assert.strictEqual(sentInputs.length, 2, "repeat:true 的 CapsLock 不得重复触发");
fireDoc("keyup", Object.assign({{ code: "CapsLock", key: "CapsLock" }}, withCaps(true)));
assert.strictEqual(sentInputs.length, 2, "同态 keyup(true) 必须去重");
// 6c. blur 绝不自动补发 CapsLock up，并重置基线；重新获焦由后端播种 true 后按关闭触发独立 keyup(false)
fireWin("blur");
assert.strictEqual(sentInputs.length, 2, "blur 不得自动释放 CapsLock");
windowObj.__capsBaselineCb(true);
fireDoc("keyup", Object.assign({{ code: "CapsLock", key: "CapsLock" }}, withCaps(false)));
assert.strictEqual(sentInputs.length, 4, "已播种基线 true 时关闭大写 keyup(false) 必须输出 [down, up] 脉冲");
assert.strictEqual(sentInputs[2].code, "CapsLock");
assert.strictEqual(sentInputs[2].pressed, true);
assert.strictEqual(sentInputs[3].code, "CapsLock");
assert.strictEqual(sentInputs[3].pressed, false);
// 6d. 关闭后再次中文输入法短按 keyup(false)：基线已刷新为 false，必须静默去重
fireDoc("keyup", Object.assign({{ code: "CapsLock", key: "CapsLock" }}, withCaps(false)));
assert.strictEqual(sentInputs.length, 4, "关闭后再次短按 keyup(false) 必须去重");
// 6e. 无 getModifierState 回退：仅 keydown 发脉冲，keyup 不重复
sentInputs.length = 0;
fireWin("blur");
fireDoc("keydown", {{ code: "CapsLock", key: "CapsLock" }});
assert.strictEqual(sentInputs.length, 2);
assert.strictEqual(sentInputs[0].pressed, true);
assert.strictEqual(sentInputs[1].pressed, false);
fireDoc("keyup", {{ code: "CapsLock", key: "CapsLock" }});
assert.strictEqual(sentInputs.length, 2);

// 7) 错过 Meta keydown 边沿（按住 ⌘ 切入窗口后触发 ⌘C 再松 ⌘）：keyup(MetaLeft) 仍必须释放 KeyC
sentInputs.length = 0;
fireDoc("keydown", {{ code: "KeyC", key: "c", metaKey: true }});
assert.strictEqual(sentInputs.length, 1);
assert.strictEqual(sentInputs[0].code, "KeyC");
assert.strictEqual(sentInputs[0].pressed, true);
fireDoc("keyup", {{ code: "MetaLeft", key: "Meta", metaKey: false }});
assert.strictEqual(sentInputs.length, 2, "错过 Meta down 时松开 MetaLeft 仍必须补发 KeyC up");
assert.strictEqual(sentInputs[1].code, "KeyC");
assert.strictEqual(sentInputs[1].pressed, false);
assert.strictEqual(sentInputs[1].meta, false);

// 8) 弹窗/菜单打开与关闭对 setSessionShortcutTapSuspended 去重同步（零 IPC 风暴）
tapSuspendCalls.length = 0;
ctx.fn.openPopover(getEl("sn-menu"), getEl("btn-ctrl"), "right");
ctx.fn.syncShortcutTapSuspended();
assert.deepStrictEqual(tapSuspendCalls, [true], "打开菜单仅发送一次 suspend=true");
ctx.fn.closePopover();
ctx.fn.syncShortcutTapSuspended();
assert.deepStrictEqual(tapSuspendCalls, [true, false], "关闭菜单仅发送一次 suspend=false");

// 9) sendKeyCombo 严格串行顺序发送（mods down -> key down -> key up -> mods up）
sentInputs.length = 0;
assert.strictEqual(ctx.fn.sendKeyCombo(["AltLeft", "MetaLeft"], "Escape"), true);
Promise.resolve().then(() => new Promise((r) => setImmediate(r))).then(() => {{
  assert.strictEqual(sentInputs.length, 6, "⌥⌘Esc 必须串行发出 6 条按键事件");
  assert.deepStrictEqual(
    sentInputs.map((ev) => [ev.code, ev.pressed]),
    [
      ["AltLeft", true],
      ["MetaLeft", true],
      ["Escape", true],
      ["Escape", false],
      ["MetaLeft", false],
      ["AltLeft", false],
    ]
  );
  console.log("OK");
}}).catch((err) => {{
  console.error(err);
  process.exit(1);
}});
"##
    );

    let out = Command::new("node")
        .arg("-e")
        .arg(&driver)
        .output()
        .expect("run node test driver");
    assert!(
        out.status.success(),
        "node test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn terminal_xterm_on_binary_preserves_high_bytes_and_large_paste_chunks_serially_with_retry_and_toast(
) {
    let ui_dir = ui_root();
    let mock_js = ui_dir
        .join("assets/js/terminal-mock.js")
        .to_string_lossy()
        .into_owned();
    let xterm_js = ui_dir
        .join("assets/js/terminal-xterm.js")
        .to_string_lossy()
        .into_owned();
    let mock_json = serde_json::to_string(&mock_js).expect("serialize mock path");
    let xterm_json = serde_json::to_string(&xterm_js).expect("serialize xterm path");

    let driver = format!(
        r##"
const fs = require("fs");
const vm = require("vm");
const assert = require("assert");

const mockPath = {mock_json};
const xtermPath = {xterm_json};

let onDataCb = null;
let onBinaryCb = null;

class FakeTerminal {{
  constructor() {{ this.cols = 80; this.rows = 24; }}
  loadAddon() {{}}
  onData(cb) {{ onDataCb = cb; }}
  onBinary(cb) {{ onBinaryCb = cb; }}
  onTitleChange() {{}}
  attachCustomKeyEventHandler() {{}}
  open() {{}}
  resize(c, r) {{ this.cols = c; this.rows = r; }}
  reset() {{}}
  writeln() {{}}
}}

const toastEl = {{
  textContent: "",
  classes: new Set(),
  classList: {{
    add(c) {{ toastEl.classes.add(c); }},
    remove(c) {{ toastEl.classes.delete(c); }},
  }},
}};

const screenEl = {{ textContent: "" }};

const textChunks = [];
const binaryBytes = [];
let busyOnce = true;
let failFatal = false;
let inFlight = 0;
let maxConcurrent = 0;

const api = {{
  input(termId, data) {{
    inFlight += 1;
    if (inFlight > maxConcurrent) maxConcurrent = inFlight;
    const byteLen = Buffer.byteLength(data, "utf8");
    assert.ok(byteLen <= 16 * 1024, "each text chunk must be <= 16 KiB UTF-8, got " + byteLen);
    return new Promise((resolve, reject) => {{
      setTimeout(() => {{
        inFlight -= 1;
        if (failFatal) {{
          reject("目标终端会话不存在或已关闭");
          return;
        }}
        if (busyOnce && textChunks.length === 2) {{
          busyOnce = false;
          reject("终端输入队列繁忙，请稍后重试");
          return;
        }}
        textChunks.push({{ termId, data }});
        resolve();
      }}, 0);
    }});
  }},
  inputBinary(termId, dataB64) {{
    inFlight += 1;
    if (inFlight > maxConcurrent) maxConcurrent = inFlight;
    const buf = Buffer.from(dataB64, "base64");
    assert.ok(buf.length <= 16 * 1024, "each binary chunk must be <= 16 KiB");
    return new Promise((resolve) => {{
      setTimeout(() => {{
        inFlight -= 1;
        for (let i = 0; i < buf.length; i += 1) binaryBytes.push(buf[i]);
        resolve();
      }}, 0);
    }});
  }},
  resize: () => Promise.resolve(),
}};

const windowObj = {{
  Terminal: FakeTerminal,
  btoa: (bin) => Buffer.from(bin, "latin1").toString("base64"),
  atob: (b64) => Buffer.from(b64, "base64").toString("latin1"),
  setTimeout,
  clearTimeout,
  addEventListener: () => {{}},
  getComputedStyle: () => ({{ getPropertyValue: () => "" }}),
}};

const sandbox = {{
  window: windowObj,
  document: {{ documentElement: {{}} }},
  navigator: {{}},
  console,
  globalThis: null,
  Promise,
  Array,
  Object,
  Number,
  String,
  Boolean,
  Math,
  Date,
  isFinite,
}};
sandbox.globalThis = sandbox;
vm.createContext(sandbox);
vm.runInContext(fs.readFileSync(mockPath, "utf8"), sandbox, {{ filename: mockPath }});
vm.runInContext(fs.readFileSync(xtermPath, "utf8"), sandbox, {{ filename: xtermPath }});

const ns = sandbox.__rcTerminal;
const tab = {{ termId: 7, connected: true, title: "zsh" }};
const ctx = {{
  dom: {{ screenEl, toastEl }},
  state: {{
    viewMode: "terminal",
    lastCols: 80,
    lastRows: 24,
    toastTimer: 0,
    resizeTimer: 0,
    fontState: {{ size: 13 }},
    sessionState: {{ active: true, connected: true, watchOnly: false }},
    terminalLockState: {{ required: false, unlocked: false }},
    tabByTermId: {{ "7": tab }},
  }},
  Bridge: null,
  Api: api,
  fonts: {{
    resolveActiveFontFamilyCss: () => "monospace",
    clampFontSize: (s) => s,
    applyActiveFontFromState: () => {{}},
  }},
  sessions: {{
    getActiveTab: () => tab,
    syncLiveChrome: () => {{}},
  }},
}};

ns.initXterm(ctx);
ctx.xterm.ensureXterm();
assert.ok(onDataCb && onBinaryCb);

async function run() {{
  // 1) onBinary 0x00..=0xFF 必须原样按字节往返（无 UTF-8 膨胀破坏）
  let allLatin1 = "";
  for (let b = 0; b <= 255; b += 1) allLatin1 += String.fromCharCode(b);
  onBinaryCb(allLatin1);

  // 2) > 1 MiB 含中文与 4 字节 Emoji 代理对的粘贴：分片 <=16KiB、严格串行、遇 QueueFull 自动重试不丢片
  const unit = "LINE_中文_🚀_0123456789_abcdef\n";
  const repeat = Math.ceil((1050 * 1024) / Buffer.byteLength(unit, "utf8"));
  const bigPaste = unit.repeat(repeat);
  const bigBytes = Buffer.byteLength(bigPaste, "utf8");
  assert.ok(bigBytes > 1024 * 1024);
  onDataCb(bigPaste);

  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {{
    const joined = textChunks.map((c) => c.data).join("");
    if (binaryBytes.length === 256 && joined.length === bigPaste.length) break;
    await new Promise((r) => setTimeout(r, 10));
  }}

  assert.strictEqual(binaryBytes.length, 256, "all 256 binary bytes must roundtrip");
  for (let b = 0; b <= 255; b += 1) {{
    assert.strictEqual(binaryBytes[b], b, "byte mismatch at 0x" + b.toString(16));
  }}
  const reconstructed = textChunks.map((c) => c.data).join("");
  assert.strictEqual(reconstructed, bigPaste, "1 MiB UTF-8 + emoji paste must reconstruct identically");
  assert.strictEqual(maxConcurrent, 1, "IPC chunks must execute strictly serially (FIFO)");
  assert.strictEqual(busyOnce, false, "QueueFull retry path must have executed");

  // 3) 不可恢复失败必须弹出明确 Toast，严禁静默吞错
  failFatal = true;
  onDataCb("echo fail\n");
  await new Promise((r) => setTimeout(r, 30));
  assert.ok(
    toastEl.textContent.includes("终端输入发送失败") &&
      toastEl.textContent.includes("目标终端会话不存在或已关闭"),
    "expected error toast, got: " + toastEl.textContent
  );

  console.log("OK");
}}

run().catch((err) => {{
  console.error(err);
  process.exit(1);
}});
"##
    );

    let out = Command::new("node")
        .arg("-e")
        .arg(&driver)
        .output()
        .expect("run node terminal test driver");
    assert!(
        out.status.success(),
        "node terminal test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
