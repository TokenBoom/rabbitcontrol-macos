//! 主窗口内嵌「本机被控中」全局横幅与控制端详情抽屉（`local-controlled.js` / `local-controlled.css`）静态契约与 Node DOM 回归测试。

use std::path::PathBuf;
use std::process::Command;

fn rc_ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn ui_dir() -> PathBuf {
    rc_ui_dir().join("ui")
}

#[test]
fn local_controlled_banner_contracts_and_popup_removal_hold() {
    let crate_dir = rc_ui_dir();
    let ui = ui_dir();

    for removed in [
        ui.join("controlled.html"),
        ui.join("assets/js/controlled.js"),
        ui.join("assets/css/pages/controlled.css"),
    ] {
        assert!(
            !removed.exists(),
            "已合入主界面的独立悬浮窗文件应已删除: {}",
            removed.display()
        );
    }

    let index_html = std::fs::read_to_string(ui.join("index.html")).expect("读取 index.html");
    for needle in [
        "assets/css/components/local-controlled.css",
        "assets/js/local-controlled.js",
        "id=\"localControlledBanner\"",
        "id=\"localControlledTimer\"",
        "id=\"localControlledSummary\"",
        "id=\"localControlledExpand\"",
        "id=\"localControlledDisconnectAll\"",
        "id=\"localControlledDrawer\"",
        "id=\"localControlledGroups\"",
    ] {
        assert!(index_html.contains(needle), "index.html 缺少 {needle}");
    }

    let lc_script_pos = index_html
        .find("assets/js/local-controlled.js")
        .expect("index.html 须加载 local-controlled.js");
    let mut app_scripts = Vec::new();
    let needle = "src=\"assets/js/app";
    let mut rest = index_html.as_str();
    while let Some(pos) = rest.find(needle) {
        let after_quote = &rest[pos + 5..];
        let end = after_quote.find('"').expect("未闭合的 <script src>");
        let rel = &after_quote[..end];
        if rel == "assets/js/app.js" || (rel.starts_with("assets/js/app-") && rel.ends_with(".js"))
        {
            app_scripts.push(rel.to_string());
        }
        rest = &after_quote[end + 1..];
    }
    assert_eq!(
        app_scripts.last().map(String::as_str),
        Some("assets/js/app.js"),
        "index.html 中 assets/js/app.js 必须作为最后一个主窗口脚本加载"
    );
    for rel in &app_scripts {
        let pos = index_html
            .find(rel.as_str())
            .unwrap_or_else(|| panic!("index.html 须加载 {rel}"));
        assert!(
            lc_script_pos < pos,
            "local-controlled.js 必须在 {rel} 之前加载"
        );
    }
    let app_script_pos = index_html
        .find("assets/js/app.js")
        .expect("index.html 须加载 app.js");
    assert!(
        lc_script_pos < app_script_pos,
        "local-controlled.js 必须在 app.js 之前加载"
    );

    let css = std::fs::read_to_string(ui.join("assets/css/components/local-controlled.css"))
        .expect("读取 local-controlled.css");
    assert!(css.contains(".local-ctrl") && css.contains("var(--"));
    assert!(
        !css.contains('#') && !css.contains("rgb(") && !css.contains("rgba("),
        "local-controlled.css 必须全部复用 tokens.css 变量，禁止裸色值"
    );

    let js = std::fs::read_to_string(ui.join("assets/js/local-controlled.js"))
        .expect("读取 local-controlled.js");
    assert!(!js.contains(".innerHTML") && !js.contains(".insertAdjacentHTML"));

    let bridge_js =
        std::fs::read_to_string(ui.join("assets/js/bridge.js")).expect("读取 bridge.js");
    assert!(!bridge_js.contains("setControlledPanelCollapsed"));

    let perm_toml = std::fs::read_to_string(crate_dir.join("permissions/default.toml"))
        .expect("读取 default.toml");
    assert!(!perm_toml.contains("set_controlled_panel_collapsed"));

    let cap_json = std::fs::read_to_string(crate_dir.join("capabilities/default.json"))
        .expect("读取 default.json");
    assert!(!cap_json.contains("\"controlled\""));
}

#[test]
fn local_controlled_banner_behavior_passes_in_node_dom_harness() {
    let ui = ui_dir();
    let script = r###"
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const uiDir = process.env.RC_UI_DIR;
const jsCode = fs.readFileSync(path.join(uiDir, "assets/js/local-controlled.js"), "utf8");

class MockEl {
  constructor(tag = "div") {
    this.tagName = tag.toUpperCase();
    this.children = [];
    this.parentNode = null;
    this.attributes = {};
    this.hidden = false;
    this.disabled = false;
    this.className = "";
    this.type = "";
    this.title = "";
    this.listeners = {};
    this._text = "";
  }
  get firstChild() {
    return this.children.length > 0 ? this.children[0] : null;
  }
  get textContent() {
    if (this.children.length === 0) return this._text;
    return this._text + this.children.map((c) => c.textContent).join("");
  }
  set textContent(v) {
    this.children = [];
    this._text = v == null ? "" : String(v);
  }
  appendChild(child) {
    if (!child) return child;
    child.parentNode = this;
    this.children.push(child);
    return child;
  }
  removeChild(child) {
    const idx = this.children.indexOf(child);
    if (idx >= 0) this.children.splice(idx, 1);
    child.parentNode = null;
    return child;
  }
  setAttribute(k, v) {
    this.attributes[k] = String(v);
  }
  getAttribute(k) {
    return Object.prototype.hasOwnProperty.call(this.attributes, k) ? this.attributes[k] : null;
  }
  setAttributeNS(_ns, k, v) {
    this.setAttribute(k, v);
  }
  addEventListener(type, fn) {
    if (!this.listeners[type]) this.listeners[type] = [];
    this.listeners[type].push(fn);
  }
  click() {
    for (const fn of this.listeners.click || []) fn({ target: this });
  }
  findAll(pred) {
    const out = [];
    const walk = (n) => {
      if (pred(n)) out.push(n);
      for (const c of n.children || []) walk(c);
    };
    walk(this);
    return out;
  }
}

const byId = {
  localControlledBanner: new MockEl("section"),
  localControlledTimer: new MockEl("span"),
  localControlledSummary: new MockEl("span"),
  localControlledExpand: new MockEl("button"),
  localControlledDisconnectAll: new MockEl("button"),
  localControlledDrawer: new MockEl("div"),
  localControlledGroups: new MockEl("div"),
};
byId.localControlledBanner.hidden = true;
byId.localControlledDrawer.hidden = true;
byId.localControlledExpand.setAttribute("aria-expanded", "false");

let nowMs = 1760000100000;
let intervalCb = null;
let controllersChangedCb = null;
const disconnectCalls = [];
const toastCalls = [];
let nextFetchQueue = [];
let fetchCount = 0;
let customGetActiveControllers = null;
let disconnectResultMode = "resolve_true";
let timeoutSeq = 1;
const pendingTimeouts = new Map();

class FakeDate extends Date {
  static now() {
    return nowMs;
  }
}

const sandbox = {
  console,
  Math,
  Date: FakeDate,
  setInterval: (fn) => {
    intervalCb = fn;
    return 1;
  },
  clearInterval: () => {},
  setTimeout: (fn, ms) => {
    const id = timeoutSeq++;
    pendingTimeouts.set(id, { fn, ms });
    return id;
  },
  clearTimeout: (id) => {
    pendingTimeouts.delete(id);
  },
  RCOverlay: {
    toast: (msg) => {
      toastCalls.push(String(msg));
    },
  },
  document: {
    getElementById: (id) => byId[id] || null,
    createElement: (tag) => new MockEl(tag),
    createElementNS: (_ns, tag) => new MockEl(tag),
  },
  RCBridge: {
    isTauri: true,
    getActiveControllers: () => {
      fetchCount += 1;
      if (typeof customGetActiveControllers === "function") {
        return customGetActiveControllers();
      }
      return Promise.resolve(nextFetchQueue.length ? nextFetchQueue.shift() : []);
    },
    disconnectActiveControllers: (sid) => {
      disconnectCalls.push(sid);
      if (disconnectResultMode === "reject") {
        return Promise.reject(new Error("被控端服务未启动"));
      }
      if (disconnectResultMode === "resolve_false") {
        return Promise.resolve(false);
      }
      return Promise.resolve(true);
    },
    onControllersChanged: (cb) => {
      controllersChangedCb = cb;
      return Promise.resolve(() => {});
    },
  },
};
sandbox.window = sandbox;
sandbox.globalThis = sandbox;
sandbox.self = sandbox;

vm.runInNewContext(jsCode, sandbox);
const api = sandbox.RCLocalControlled;
assert.ok(api, "RCLocalControlled 应挂载至 window");

(async () => {
  api.init();
  assert.strictEqual(byId.localControlledBanner.hidden, true, "未登录/空连接时横幅应隐藏");
  assert.strictEqual(typeof intervalCb, "function", "应注册 1s 计时器回调");
  assert.strictEqual(typeof controllersChangedCb, "function", "应订阅 host://controllers-changed");

  nextFetchQueue.push([
    {
      session_id: "s-owner",
      controller_device_id: "604928235",
      controller_device_name: "Studio Mac",
      controller_os: "macos",
      is_owner: true,
      mode: "remote_control",
      connected_at_ms: nowMs - 65000,
    },
    {
      session_id: "s-assist",
      controller_device_id: "888999000",
      controller_device_name: "Helper PC",
      controller_os: "windows",
      is_owner: false,
      mode: "watch_only",
      connected_at_ms: nowMs - 12000,
    },
  ]);

  await api.refresh();
  assert.strictEqual(byId.localControlledBanner.hidden, false, "登录后存在活跃控制端应显示横幅");
  assert.strictEqual(byId.localControlledDrawer.hidden, true, "默认抽屉应处于收起态");
  assert.strictEqual(byId.localControlledExpand.getAttribute("aria-expanded"), "false");
  assert.strictEqual(byId.localControlledTimer.textContent, "00:01:05");
  assert.ok(byId.localControlledSummary.textContent.includes("2 台设备"));

  const groupTitles = byId.localControlledGroups
    .findAll((el) => el.tagName === "H3")
    .map((el) => el.textContent);
  assert.deepStrictEqual(groupTitles, ["本账号设备", "远程协助设备"]);

  const cards = byId.localControlledGroups.findAll((el) => el.className === "local-ctrl__item");
  assert.strictEqual(cards.length, 2);
  assert.ok(cards[0].textContent.includes("Studio Mac") && cards[0].textContent.includes("远程控制"));
  assert.ok(cards[1].textContent.includes("Helper PC") && cards[1].textContent.includes("观看模式"));

  const useEls = byId.localControlledGroups.findAll((el) => el.tagName === "USE");
  assert.strictEqual(useEls[0].getAttribute("href"), "#i-os-macos");
  assert.strictEqual(useEls[1].getAttribute("href"), "#i-os-windows");

  // 1s 计时器推进应仅更新时间文本，不重建 DOM
  nowMs += 3000;
  intervalCb();
  assert.strictEqual(byId.localControlledTimer.textContent, "00:01:08");

  // 点击展开/收起切换抽屉
  byId.localControlledExpand.click();
  assert.strictEqual(byId.localControlledDrawer.hidden, false);
  assert.strictEqual(byId.localControlledExpand.getAttribute("aria-expanded"), "true");
  byId.localControlledExpand.click();
  assert.strictEqual(byId.localControlledDrawer.hidden, true);
  assert.strictEqual(byId.localControlledExpand.getAttribute("aria-expanded"), "false");

  // 单条断开按钮：点击后进入「断开中…」禁用态，不立刻 refresh()，待后端事件收敛并清理兜底定时器
  const discBtns = byId.localControlledGroups.findAll((el) => el.tagName === "BUTTON");
  assert.strictEqual(discBtns.length, 2);
  const fetchBeforeSingle = fetchCount;
  discBtns[0].click();
  await new Promise((r) => setTimeout(r, 0));
  assert.strictEqual(disconnectCalls[0], "s-owner");
  assert.strictEqual(fetchCount, fetchBeforeSingle);
  assert.strictEqual(byId.localControlledDisconnectAll.disabled, true);
  assert.strictEqual(byId.localControlledDisconnectAll.textContent, "断开中…");
  assert.strictEqual(pendingTimeouts.size, 1);

  // 后端推送 controllers-changed 后自动收敛并清理兜底定时器
  controllersChangedCb([
    {
      session_id: "s-tools",
      controller_device_id: "123123123",
      controller_device_name: "",
      controller_os: "android",
      is_owner: false,
      mode: "tools",
      connected_at_ms: nowMs - 5000,
    },
  ]);
  assert.strictEqual(pendingTimeouts.size, 0);
  assert.strictEqual(byId.localControlledBanner.hidden, false);
  assert.strictEqual(byId.localControlledDisconnectAll.disabled, false);
  assert.strictEqual(byId.localControlledDisconnectAll.textContent, "断开所有远控");

  // 点击「断开所有远控」：不立刻 refresh()，兜底定时器超时后才 refresh() 并收敛
  const fetchBeforeAll = fetchCount;
  nextFetchQueue.push([]);
  byId.localControlledDisconnectAll.click();
  await new Promise((r) => setTimeout(r, 0));
  assert.strictEqual(disconnectCalls[1], null);
  assert.strictEqual(fetchCount, fetchBeforeAll);
  assert.strictEqual(byId.localControlledDisconnectAll.disabled, true);
  assert.strictEqual(byId.localControlledBanner.hidden, false);
  assert.strictEqual(pendingTimeouts.size, 1);
  const fallbackEntry = Array.from(pendingTimeouts.values())[0];
  pendingTimeouts.clear();
  fallbackEntry.fn();
  await new Promise((r) => setTimeout(r, 0));
  assert.strictEqual(fetchCount, fetchBeforeAll + 1);
  assert.strictEqual(byId.localControlledBanner.hidden, true);

  // 断开 IPC 失败时应弹 toast 提示并恢复按钮可点（不再静默吞错）
  controllersChangedCb([
    {
      session_id: "s-err",
      controller_device_id: "999888777",
      controller_device_name: "Err Mac",
      controller_os: "macos",
      is_owner: true,
      mode: "remote_control",
      connected_at_ms: nowMs,
    },
  ]);
  disconnectResultMode = "reject";
  byId.localControlledDisconnectAll.click();
  await new Promise((r) => setTimeout(r, 0));
  assert.strictEqual(byId.localControlledDisconnectAll.disabled, false);
  assert.strictEqual(byId.localControlledDisconnectAll.textContent, "断开所有远控");
  assert.strictEqual(pendingTimeouts.size, 0);
  assert.ok(toastCalls.some((m) => m.includes("被控端服务未启动")));
  disconnectResultMode = "resolve_true";

  // 普通后台 refresh() 失败时应维持静默，不弹 toast
  const toastsBeforeSilentRefresh = toastCalls.length;
  customGetActiveControllers = () => Promise.reject(new Error("后台暂时不可达"));
  await api.refresh();
  assert.strictEqual(toastCalls.length, toastsBeforeSilentRefresh, "普通刷新失败应维持静默");
  customGetActiveControllers = null;

  // 断开兜底刷新失败时：必弹 toast（带错误信息或默认超时文案）且不卡死 busyDisconnect
  controllersChangedCb([
    {
      session_id: "s-fallback-err",
      controller_device_id: "333444555",
      controller_device_name: "Fallback Err Mac",
      controller_os: "macos",
      is_owner: true,
      mode: "remote_control",
      connected_at_ms: nowMs,
    },
  ]);
  const toastsBeforeFallbackErr = toastCalls.length;
  byId.localControlledDisconnectAll.click();
  await new Promise((r) => setTimeout(r, 0));
  assert.strictEqual(byId.localControlledDisconnectAll.disabled, true);
  assert.strictEqual(pendingTimeouts.size, 1);
  customGetActiveControllers = () => Promise.reject(null);
  const fallbackErrEntry = Array.from(pendingTimeouts.values())[0];
  pendingTimeouts.clear();
  fallbackErrEntry.fn();
  await new Promise((r) => setTimeout(r, 0));
  customGetActiveControllers = null;
  assert.strictEqual(byId.localControlledDisconnectAll.disabled, false, "兜底刷新失败后不得卡死 busyDisconnect");
  assert.strictEqual(byId.localControlledDisconnectAll.textContent, "断开所有远控");
  assert.strictEqual(toastCalls.length, toastsBeforeFallbackErr + 1, "兜底刷新失败必须弹 toast");
  assert.strictEqual(
    toastCalls[toastCalls.length - 1],
    "断开状态同步超时，后台服务可能无响应",
    "无错误详情时应回退默认超时提示"
  );

  // 乱序防护：断开兜底发起 getActiveControllers 后，若新事件 applyControllers 先到达，旧兜底失败不得误弹窗
  controllersChangedCb([
    {
      session_id: "s-race-1",
      controller_device_id: "444555666",
      controller_device_name: "Race Mac",
      controller_os: "macos",
      is_owner: true,
      mode: "remote_control",
      connected_at_ms: nowMs,
    },
  ]);
  const toastsBeforeRace = toastCalls.length;
  byId.localControlledDisconnectAll.click();
  await new Promise((r) => setTimeout(r, 0));
  assert.strictEqual(pendingTimeouts.size, 1);
  let rejectStaleFallback = null;
  customGetActiveControllers = () =>
    new Promise((_resolve, reject) => {
      rejectStaleFallback = reject;
    });
  const raceFallbackEntry = Array.from(pendingTimeouts.values())[0];
  pendingTimeouts.clear();
  raceFallbackEntry.fn();
  assert.strictEqual(typeof rejectStaleFallback, "function");
  customGetActiveControllers = null;

  // 新状态先到（disconnectSeq 递增）
  controllersChangedCb([
    {
      session_id: "s-race-new",
      controller_device_id: "777888999",
      controller_device_name: "New Controller",
      controller_os: "windows",
      is_owner: false,
      mode: "watch_only",
      connected_at_ms: nowMs,
    },
  ]);
  // 旧兜底请求晚到并失败
  rejectStaleFallback(new Error("旧兜底超时"));
  await new Promise((r) => setTimeout(r, 0));
  assert.strictEqual(toastCalls.length, toastsBeforeRace, "乱序 applyControllers 后旧兜底失败不得误弹窗");
  assert.strictEqual(byId.localControlledBanner.hidden, false);
  assert.strictEqual(byId.localControlledDisconnectAll.disabled, false);
  assert.ok(byId.localControlledGroups.textContent.includes("New Controller"));

  // 普通 refresh() 在途期间触发 triggerDisconnect，旧 refresh() 晚到 resolve / reject 均不得解锁 busyDisconnect 或覆写状态
  const toastsBeforePlainRace = toastCalls.length;
  let resolveStalePlain = null;
  customGetActiveControllers = () =>
    new Promise((resolve) => {
      resolveStalePlain = resolve;
    });
  const plainRefreshResolveP = api.refresh();
  assert.strictEqual(typeof resolveStalePlain, "function");
  let rejectStalePlain = null;
  customGetActiveControllers = () =>
    new Promise((_resolve, reject) => {
      rejectStalePlain = reject;
    });
  const plainRefreshRejectP = api.refresh();
  assert.strictEqual(typeof rejectStalePlain, "function");
  customGetActiveControllers = null;

  byId.localControlledDisconnectAll.click();
  await new Promise((r) => setTimeout(r, 0));
  assert.strictEqual(byId.localControlledDisconnectAll.disabled, true);
  assert.strictEqual(byId.localControlledDisconnectAll.textContent, "断开中…");

  resolveStalePlain([
    {
      session_id: "s-stale-overwrite",
      controller_device_id: "111000111",
      controller_device_name: "Stale Overwrite Device",
      controller_os: "macos",
      is_owner: true,
      mode: "remote_control",
      connected_at_ms: nowMs,
    },
  ]);
  rejectStalePlain(new Error("stale plain refresh failed"));
  await plainRefreshResolveP;
  await plainRefreshRejectP;
  assert.strictEqual(
    byId.localControlledDisconnectAll.disabled,
    true,
    "普通 refresh() 晚到 resolve/reject 不得提前解锁 busyDisconnect"
  );
  assert.strictEqual(byId.localControlledDisconnectAll.textContent, "断开中…");
  assert.ok(
    !byId.localControlledGroups.textContent.includes("Stale Overwrite Device"),
    "普通 refresh() 晚到 resolve 不得覆写当前控制端列表"
  );
  assert.strictEqual(toastCalls.length, toastsBeforePlainRace);
  pendingTimeouts.clear();

  // 登录后再推送连接 -> 登出/锁屏 clear() 立即隐藏并折叠抽屉
  controllersChangedCb([
    {
      session_id: "s-stay",
      controller_device_id: "555666777",
      controller_device_name: "Owner iPad",
      controller_os: "ios",
      is_owner: true,
      mode: "remote_control",
      connected_at_ms: nowMs,
    },
  ]);
  byId.localControlledExpand.click();
  assert.strictEqual(byId.localControlledDrawer.hidden, false);
  api.clear();
  assert.strictEqual(byId.localControlledBanner.hidden, true);
  assert.strictEqual(byId.localControlledDrawer.hidden, true);
  assert.strictEqual(byId.localControlledGroups.children.length, 0);
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"###;

    let output = Command::new("node")
        .arg("-e")
        .arg(script)
        .env("RC_UI_DIR", &ui)
        .output()
        .expect("执行 node 失败");
    assert!(
        output.status.success(),
        "Node DOM 测试失败:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
