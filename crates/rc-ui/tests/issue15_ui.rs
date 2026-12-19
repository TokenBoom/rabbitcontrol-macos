//! Issue #15 前端回归测试（B1 远程更新取消失败不吞错 + B2 `succeeded` 分支消除自锁）。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn issue15_remote_update_cancel_and_succeeded_pass_in_node() {
    let ui = ui_dir();
    let script = r#"
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const assert = require('assert');

const uiDir = process.argv[1];

function makeEl(tag) {
  const listeners = {};
  return {
    nodeType: 1,
    tagName: String(tag).toUpperCase(),
    className: '',
    type: '',
    value: '',
    attrs: new Map(),
    style: {},
    children: [],
    parentNode: null,
    hidden: false,
    disabled: false,
    textContent: '',
    title: '',
    classList: {
      _s: new Set(),
      add(c) { this._s.add(c); },
      remove(c) { this._s.delete(c); },
      toggle(c, f) { const w = f === undefined ? !this._s.has(c) : Boolean(f); if (w) this._s.add(c); else this._s.delete(c); return w; },
      contains(c) { return this._s.has(c); }
    },
    setAttribute(k, v) { this.attrs.set(k, String(v)); },
    getAttribute(k) { return this.attrs.has(k) ? this.attrs.get(k) : null; },
    appendChild(c) { if (c) { c.parentNode = this; this.children.push(c); } return c; },
    removeChild(c) { const i = this.children.indexOf(c); if (i >= 0) { this.children.splice(i, 1); c.parentNode = null; } return c; },
    remove() { if (this.parentNode) this.parentNode.removeChild(this); },
    focus() {},
    addEventListener(type, fn) { listeners[type] = (listeners[type] || []).concat(fn); },
    removeEventListener(type, fn) { listeners[type] = (listeners[type] || []).filter(f => f !== fn); },
    dispatch(type, evt) {
      const e = Object.assign({ target: this, preventDefault() {}, stopPropagation() {} }, evt || {});
      (listeners[type] || []).slice().forEach(fn => fn(e));
      return e;
    },
    querySelector(sel) {
      for (const c of this.children) {
        if (sel.startsWith('.') && String(c.className).split(/\s+/).includes(sel.slice(1))) return c;
        if (c.tagName.toLowerCase() === sel.toLowerCase()) return c;
        const found = c.querySelector(sel);
        if (found) return found;
      }
      return null;
    },
    querySelectorAll(sel) {
      const res = [];
      for (const c of this.children) {
        if (sel.startsWith('.') && String(c.className).split(/\s+/).includes(sel.slice(1))) res.push(c);
        else if (c.tagName.toLowerCase() === sel.toLowerCase()) res.push(c);
        res.push(...c.querySelectorAll(sel));
      }
      return res;
    }
  };
}

function flushMicrotasks() {
  return new Promise(r => setImmediate(r));
}

(async function main() {
  // ── B1: session-remote-update.js 取消失败不得吞错、不得乐观置 idle ──
  {
    const dom = {
      btnRemoteUpdate: makeEl('button'),
      btnRemoteUpdateBadge: makeEl('span'),
      btnMenuRemoteUpdate: makeEl('button'),
      menuRemoteUpdateDesc: makeEl('span'),
      remoteUpdateModalBackdrop: makeEl('div'),
      remoteUpdateCloseBtn: makeEl('button'),
      remoteUpdateCancelBtn: makeEl('button'),
      remoteUpdateConfirmBtn: makeEl('button'),
      remoteUpdateVerPill: makeEl('span'),
      remoteUpdateArch: makeEl('span'),
      remoteUpdateDesc: makeEl('p'),
      remoteUpdateNotes: makeEl('div'),
      remoteUpdateProgress: makeEl('div'),
      remoteUpdateBarFill: makeEl('div'),
      remoteUpdateStage: makeEl('span'),
      remoteUpdateBytes: makeEl('span'),
      remoteUpdateError: makeEl('p')
    };
    dom.remoteUpdateModalBackdrop.hidden = false;
    dom.remoteUpdateError.hidden = true;

    let cancelDeferred = null;
    const Bridge = {
      cancelRemoteUpdate() {
        return new Promise((resolve, reject) => { cancelDeferred = { resolve, reject }; });
      },
      triggerRemoteUpdate() { return Promise.resolve(); },
      getSessionHostVersion() { return Promise.resolve({ version: '0.2.65', isOwnerSession: true, updateCapable: true }); },
      getCachedRelease() { return Promise.resolve({ version: '0.2.66', notes: 'notes' }); }
    };

    const sandbox = {
      window: null,
      globalThis: null,
      document: { createElement: (t) => makeEl(t), addEventListener() {}, removeEventListener() {} },
      console,
      Promise,
      setTimeout,
      clearTimeout,
      __rcSession: { toast() {}, isNewerSemver: () => true }
    };
    sandbox.window = sandbox;
    sandbox.globalThis = sandbox;
    const context = vm.createContext(sandbox);
    const code = fs.readFileSync(path.join(uiDir, 'assets/js/session-remote-update.js'), 'utf8');
    vm.runInContext(code, context, { filename: 'assets/js/session-remote-update.js' });

    const ctx = {
      IS_TAURI: true,
      Bridge,
      dom,
      state: { remoteUpdateState: { hostVersion: { version: '0.2.65', isOwnerSession: true, updateCapable: true }, latestRelease: { version: '0.2.66' }, inProgress: true, stage: 'downloading', targetVersion: '0.2.66', lastError: '' } },
      fn: { closePopover() {}, releaseActiveInputs() {} }
    };
    sandbox.__rcSession.initRemoteUpdate(ctx);
    const api = ctx.fn;

    // 1) 点击取消后按钮禁用，尚未置 idle 且未关窗；期间收到 downloading 进度帧仍保持取消按钮禁用（防重复并发取消）
    dom.remoteUpdateCancelBtn.dispatch('click');
    assert.strictEqual(dom.remoteUpdateCancelBtn.disabled, true);
    api.applyRemoteUpdateStatus({ stage: 'downloading', progressPct: 45, message: '下载中…' });
    assert.strictEqual(dom.remoteUpdateCancelBtn.disabled, true, 'downloading tick during in-flight cancel must keep cancel button disabled');
    assert.strictEqual(ctx.state.remoteUpdateState.inProgress, true);
    assert.strictEqual(ctx.state.remoteUpdateState.stage, 'downloading');
    assert.strictEqual(dom.remoteUpdateModalBackdrop.hidden, false);

    // 2) cancelRemoteUpdate reject：恢复按钮、保持 inProgress/downloading、展示内联错误且不关窗
    cancelDeferred.reject(new Error('IPC 超时'));
    await flushMicrotasks();
    assert.strictEqual(dom.remoteUpdateCancelBtn.disabled, false);
    assert.strictEqual(ctx.state.remoteUpdateState.inProgress, true);
    assert.strictEqual(ctx.state.remoteUpdateState.stage, 'downloading');
    assert.strictEqual(dom.remoteUpdateModalBackdrop.hidden, false);
    assert.strictEqual(dom.remoteUpdateError.hidden, false);
    assert.ok(dom.remoteUpdateError.textContent.includes('取消升级失败：IPC 超时'));

    // 3) 再次点击取消期间推进到 installing：迟到的 .then() 绝不重置为 idle 也不误关安装弹窗
    dom.remoteUpdateCancelBtn.dispatch('click');
    api.applyRemoteUpdateStatus({ stage: 'installing', progressPct: 100, message: '正在安装…' });
    cancelDeferred.resolve();
    await flushMicrotasks();
    assert.strictEqual(ctx.state.remoteUpdateState.inProgress, true);
    assert.strictEqual(ctx.state.remoteUpdateState.stage, 'installing');
    assert.strictEqual(dom.remoteUpdateModalBackdrop.hidden, false);

    // 4) 切回 downloading 后点击取消期间会话断连触发 resetRemoteUpdateState(false)：迟到的 .catch() 绝不污染 lastError
    api.applyRemoteUpdateStatus({ stage: 'downloading', progressPct: 20, message: '下载中…' });
    dom.remoteUpdateCancelBtn.dispatch('click');
    api.resetRemoteUpdateState(false);
    cancelDeferred.reject(new Error('stale cancel err'));
    await flushMicrotasks();
    assert.strictEqual(ctx.state.remoteUpdateState.lastError, '', 'stale cancel reject after session reset must not poison lastError');
    assert.strictEqual(ctx.state.remoteUpdateState.stage, 'idle');

    // 5) 正常下载期点击取消并 resolve：正确置 idle 并关窗
    dom.remoteUpdateModalBackdrop.hidden = false;
    api.applyRemoteUpdateStatus({ stage: 'downloading', progressPct: 10, message: '下载中…' });
    dom.remoteUpdateCancelBtn.dispatch('click');
    cancelDeferred.resolve();
    await flushMicrotasks();
    assert.strictEqual(ctx.state.remoteUpdateState.inProgress, false);
    assert.strictEqual(ctx.state.remoteUpdateState.stage, 'idle');
    assert.strictEqual(dom.remoteUpdateModalBackdrop.hidden, true);
  }

  // ── B2: app-remote-update.js `succeeded` 分支不再自锁 ──
  {
    let sessionUpdateListener = null;
    const body = makeEl('body');
    const docListeners = {};
    const document = {
      body,
      createElement: (t) => makeEl(t),
      createElementNS: (_ns, t) => makeEl(t),
      querySelector: () => null,
      querySelectorAll: () => [],
      addEventListener(type, fn) { docListeners[type] = (docListeners[type] || []).concat(fn); },
      removeEventListener(type, fn) { docListeners[type] = (docListeners[type] || []).filter(f => f !== fn); }
    };
    const sandbox = {
      window: null,
      globalThis: null,
      document,
      console,
      Promise,
      setTimeout,
      clearTimeout,
      __rcApp: {}
    };
    sandbox.window = sandbox;
    sandbox.globalThis = sandbox;
    const context = vm.createContext(sandbox);
    for (const rel of ['assets/js/app-state.js', 'assets/js/app-remote-update.js']) {
      const code = fs.readFileSync(path.join(uiDir, rel), 'utf8');
      vm.runInContext(code, context, { filename: rel });
    }
    const ns = sandbox.__rcApp;
    ns.toast = () => {};
    ns.paintSidebarRows = () => {};
    ns.renderP1 = () => {};
    ns.renderP3 = () => {};
    ns.renderTitlebar = () => {};
    ns.findMyDeviceById = () => device;
    ns.refreshMyDevices = () => {};
    ns.getActiveSessions = () => [{ sessionId: 42, active: true, deviceKey: '604928235', target: '604928235' }];
    ns.findActiveSessionForDevice = () => ({ sessionId: 42, active: true, deviceKey: '604928235', target: '604928235' });

    const device = { id: '604928235', deviceId: '604928235', name: 'Test Mac', appVersion: '0.2.65', online: true };
    const ctx = {
      IS_TAURI: true,
      Overlay: {
        isNewerVersion: (cand, cur) => String(cand) !== String(cur),
        closeAll() {}
      },
      Bridge: {
        getCachedRelease: () => Promise.resolve({ version: '0.2.66', notes: 'test' }),
        onSessionUpdate: (cb) => { sessionUpdateListener = cb; return Promise.resolve(() => {}); },
        triggerRemoteUpdate: () => Promise.resolve(),
        cancelRemoteUpdate: () => Promise.resolve(),
        getSessionHostVersion: () => Promise.resolve({ version: '0.2.65', isOwnerSession: true, updateCapable: true })
      },
      dom: {},
      state: { route: 'p1' },
      runtime: { activeModal: null, activeMainRemoteUpdate: null, latestRelease: { version: '0.2.66', notes: 'test' } }
    };

    ns.openMainRemoteUpdateModal(ctx, device);
    const okBtn = ctx.runtime.activeModal.backdrop.querySelector('.rc-btn--primary');
    okBtn.dispatch('click');
    await flushMicrotasks();
    assert.ok(typeof sessionUpdateListener === 'function', 'onSessionUpdate must be registered');
    const updCtx = ctx.runtime.activeMainRemoteUpdate;
    assert.ok(updCtx !== null);

    // 发送 remote_update_status(stage='succeeded')：complete() 必须成功执行，将 device.appVersion 升级为 0.2.66 且 stage === 'succeeded'
    sessionUpdateListener({
      sessionId: 42,
      kind: 'remote_update_status',
      data: { stage: 'succeeded', targetVersion: '0.2.66', progressPct: 100 }
    });
    assert.strictEqual(device.appVersion, '0.2.66', 'B2: succeeded branch must execute complete() and update appVersion');
    assert.strictEqual(updCtx.stage, 'succeeded');
    // 迟到的 downloading 事件不得把已 succeeded 的阶段回退
    sessionUpdateListener({
      sessionId: 42,
      kind: 'remote_update_status',
      data: { stage: 'downloading', progressPct: 50 }
    });
    assert.strictEqual(updCtx.stage, 'succeeded');
  }

  // ── C4: app-gate.js 两步显式 TOFU CA 指纹确认 ──
  {
    const dom = {
      gateOverlay: makeEl('div'),
      gateTitle: makeEl('h2'),
      gateSubtitle: makeEl('p'),
      gateStepLoading: makeEl('div'),
      gateStepServer: makeEl('div'),
      gateStepAuth: makeEl('div'),
      gateStepPasswordChange: makeEl('div'),
      gateServerHost: makeEl('input'),
      gateApiPort: makeEl('input'),
      gateSignalPort: makeEl('input'),
      gateRelayPort: makeEl('input'),
      gateUseHttps: makeEl('input'),
      gateProbeBtn: makeEl('button'),
      gateConfirmServerBtn: makeEl('button'),
      gateBackToLoginBtn: makeEl('button'),
      gateChangeServerBtn: makeEl('button'),
      gateProbeResult: makeEl('div'),
      gateProbeBadge: makeEl('span'),
      gateProbeMeta: makeEl('span'),
      gateCaFingerprint: makeEl('code'),
      gateProbeReg: makeEl('p'),
      gateServerError: makeEl('p'),
      gateServerSummary: makeEl('p'),
      gateTabLogin: makeEl('button'),
      gateTabRegister: makeEl('button'),
      gateLoginForm: makeEl('form'),
      gateRegForm: makeEl('form'),
      gateLoginError: makeEl('p'),
      gateRegError: makeEl('p'),
      permBanner: makeEl('div')
    };
    dom.gateServerHost.value = 'srv-a.example.com';
    dom.gateApiPort.value = '21118';
    dom.gateSignalPort.value = '21116';
    dom.gateRelayPort.value = '21117';
    dom.gateProbeResult.hidden = true;
    dom.gateServerError.hidden = true;

    const calls = [];
    let pendingResolver = null;
    const Bridge = {
      probeAndSaveServer(payload) {
        calls.push(payload);
        if (payload.serverHost === 'slow.example.com') {
          return new Promise((resolve) => { pendingResolver = resolve; });
        }
        if (payload.serverHost === 'no-ca.example.com') {
          return Promise.resolve({
            saved: false,
            status: 'ok',
            version: '0.2.66',
            latencyMs: 9,
            caFingerprintSha256: null,
            tlsLeafFingerprintSha256: 'leafonly1234',
            allowRegistration: false
          });
        }
        if (payload.save) {
          return Promise.resolve({
            saved: true,
            status: 'ok',
            caFingerprintSha256: 'aabbccdd',
            gateStatus: {
              gate: 'unauthenticated',
              serverConfigured: true,
              serverHost: payload.serverHost,
              apiPort: payload.apiPort,
              signalPort: payload.signalPort,
              relayPort: payload.relayPort,
              allowRegistration: false
            }
          });
        }
        return Promise.resolve({
          saved: false,
          status: 'ok',
          version: '0.2.66',
          latencyMs: 12,
          caFingerprintSha256: 'aabbccdd',
          allowRegistration: false
        });
      },
      fetchAuthConfig() { return Promise.resolve({ allowRegistration: false }); }
    };

    const sandbox = {
      window: null,
      globalThis: null,
      document: {
        createElement: (t) => makeEl(t),
        getElementById: () => null,
        addEventListener() {},
        removeEventListener() {}
      },
      setTimeout,
      clearTimeout,
      Promise,
      console
    };
    sandbox.window = sandbox;
    sandbox.globalThis = sandbox;
    const ns = (sandbox.__rcApp = {
      el(t, c, txt) { const e = makeEl(t); e.className = c || ''; if (txt != null) e.textContent = txt; return e; },
      closeModal() {},
      closeDeviceContextMenu() {},
      paintSidebarRows() {},
      toast() {}
    });
    vm.runInNewContext(fs.readFileSync(path.join(uiDir, 'assets/js/app-gate.js'), 'utf8'), sandbox);

    const ctx = {
      IS_TAURI: true,
      dom,
      Bridge,
      Overlay: { closeAll() {} },
      state: {
        gateStatus: {
          gate: 'unconfigured',
          serverConfigured: false,
          serverHost: 'srv-a.example.com',
          apiPort: 21118,
          signalPort: 21116,
          relayPort: 21117
        },
        myDevices: []
      },
      runtime: {
        gateLastProbe: null,
        gateLastProbeFormKey: null,
        gateProbeGen: 0,
        gateServerReqId: 0,
        gateServerViewOverride: true,
        gateAuthedInitialized: false
      }
    };

    ns.wireGateOverlay(ctx);

    // 1) 首次未探测直接点「确认并进入登录」：只能发一次 save:false，绝不自动串联 save:true，绝不退出 server 页
    dom.gateConfirmServerBtn.dispatch('click');
    await flushMicrotasks();
    assert.strictEqual(calls.length, 1, 'C4: first confirm without probe must only probe once');
    assert.strictEqual(calls[0].save, false);
    assert.strictEqual(dom.gateProbeResult.hidden, false);
    assert.strictEqual(dom.gateCaFingerprint.textContent, 'aabbccdd');
    assert.ok(dom.gateServerError.textContent.includes('核对上方指纹'), 'C4: must prompt user to verify CA fingerprint');
    assert.strictEqual(ctx.runtime.gateServerViewOverride, true, 'C4: must stay on server step');
    assert.strictEqual(dom.gateConfirmServerBtn.disabled, false);

    // 2) 编辑端口后原探测自动失效，再次点击仍只触发 save:false
    dom.gateApiPort.value = '21119';
    dom.gateApiPort.dispatch('input');
    assert.strictEqual(ctx.runtime.gateLastProbe, null);
    dom.gateConfirmServerBtn.dispatch('click');
    await flushMicrotasks();
    assert.strictEqual(calls.length, 2);
    assert.strictEqual(calls[1].save, false);
    assert.strictEqual(calls[1].apiPort, 21119);

    // 3) 核对无误后第二次点击「确认并进入登录」：携带 expectedCaFingerprintSha256 发起 save:true 并进入登录步
    dom.gateConfirmServerBtn.dispatch('click');
    await flushMicrotasks();
    assert.strictEqual(calls.length, 3);
    assert.strictEqual(calls[2].save, true);
    assert.strictEqual(calls[2].expectedCaFingerprintSha256, 'aabbccdd');
    assert.strictEqual(ctx.runtime.gateServerViewOverride, false);
    assert.strictEqual(dom.gateStepAuth.hidden, false);
    assert.strictEqual(ctx.runtime.gateLastProbe, null, 'C4: successful save must clear stale probe');

    // 4) 点击「修改服务器」必须清理旧探测并切回服务器步骤
    ctx.runtime.gateLastProbe = { caFingerprintSha256: 'stale' };
    ctx.runtime.gateLastProbeFormKey = 'srv-a.example.com|21119|21116|21117';
    dom.gateChangeServerBtn.dispatch('click');
    assert.strictEqual(ctx.runtime.gateLastProbe, null);
    assert.strictEqual(ctx.runtime.gateLastProbeFormKey, null);
    assert.strictEqual(ctx.runtime.gateServerViewOverride, true);

    // 5) 在途探测期间修改主机名：按钮必须立即恢复可用（绝不卡死等慢探测超时），且迟到的旧响应被丢弃
    dom.gateServerHost.value = 'slow.example.com';
    dom.gateServerHost.dispatch('input');
    dom.gateProbeBtn.dispatch('click');
    assert.strictEqual(dom.gateProbeBtn.disabled, true);
    assert.strictEqual(dom.gateConfirmServerBtn.disabled, true);
    dom.gateServerHost.value = 'new-host.example.com';
    dom.gateServerHost.dispatch('input');
    assert.strictEqual(dom.gateProbeBtn.disabled, false, 'C4: editing input during slow probe must immediately re-enable probe button');
    assert.strictEqual(dom.gateConfirmServerBtn.disabled, false, 'C4: editing input during slow probe must immediately re-enable confirm button');
    pendingResolver({ saved: false, status: 'ok', latencyMs: 5, caFingerprintSha256: 'deadbeef', allowRegistration: false });
    await flushMicrotasks();
    assert.strictEqual(ctx.runtime.gateLastProbe, null, 'C4: stale in-flight probe must not overwrite edited form');

    // 6) 服务器仅返回 tlsLeafFingerprintSha256 而无 caFingerprintSha256：绝不缓存为可确认，绝不发 save:true
    dom.gateServerHost.value = 'no-ca.example.com';
    dom.gateServerHost.dispatch('input');
    const callsBeforeNoCa = calls.length;
    dom.gateConfirmServerBtn.dispatch('click');
    await flushMicrotasks();
    assert.strictEqual(calls.length, callsBeforeNoCa + 1);
    assert.strictEqual(calls[calls.length - 1].save, false);
    assert.strictEqual(ctx.runtime.gateLastProbe, null, 'C4: null caFingerprintSha256 must NOT be cached as confirmable');
    assert.ok(dom.gateServerError.textContent.includes('Root CA'), 'C4: must show explicit missing Root CA error');
    // 再点一次仍绝不能发送 save:true
    dom.gateConfirmServerBtn.dispatch('click');
    await flushMicrotasks();
    assert.strictEqual(calls[calls.length - 1].save, false, 'C4: second click must NOT send save:true with null fingerprint');

    // 7) 后台 gate://status 刷新不得覆盖用户正在编辑的端口，且离开 server 步骤必须清空旧探测
    dom.gateServerHost.value = 'srv-a.example.com';
    dom.gateApiPort.value = '22222';
    dom.gateApiPort.dispatch('input');
    dom.gateProbeBtn.dispatch('click');
    await flushMicrotasks();
    assert.ok(ctx.runtime.gateLastProbe !== null);
    assert.strictEqual(dom.gateStepServer.hidden, false);
    ns.applyGateStatus(ctx, {
      gate: 'unconfigured',
      serverConfigured: false,
      serverHost: 'old.example.com',
      apiPort: 21118,
      signalPort: 21116,
      relayPort: 21117
    });
    assert.strictEqual(dom.gateApiPort.value, '22222', 'C4: background gate://status must not clobber user-edited port');
    assert.ok(ctx.runtime.gateLastProbe !== null, 'C4: probe matching user-edited port remains valid');

    // 离开 server 步骤进入 auth 时必须清空旧探测并隐藏 gateProbeResult
    ctx.runtime.gateServerViewOverride = false;
    ns.applyGateStatus(ctx, {
      gate: 'unauthenticated',
      serverConfigured: true,
      serverHost: 'srv-a.example.com',
      apiPort: 22222,
      signalPort: 21116,
      relayPort: 21117,
      allowRegistration: false
    });
    assert.strictEqual(ctx.runtime.gateLastProbe, null, 'C4: leaving server step must clear gateLastProbe');
    assert.strictEqual(dom.gateProbeResult.hidden, true, 'C4: leaving server step must hide gateProbeResult');
  }

  console.log('ALL_ISSUE15_UPDATER_UI_ASSERTIONS_PASSED');
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"#;

    let output = Command::new("node")
        .arg("-e")
        .arg(script)
        .arg(ui.to_str().expect("utf-8 ui path"))
        .output()
        .expect("spawn node to test Issue #15 updater UI");

    assert!(
        output.status.success(),
        "Issue #15 updater Node UI test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("ALL_ISSUE15_UPDATER_UI_ASSERTIONS_PASSED"),
        "unexpected stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn perm_banner_only_visible_on_p2_assist_route() {
    let ui = ui_dir();
    let script = r#"
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const assert = require('assert');

const uiDir = process.argv[1];

function makeClassList() {
  const set = new Set();
  return {
    add(c) { set.add(c); },
    remove(c) { set.delete(c); },
    contains(c) { return set.has(c); },
    toggle(c, force) {
      if (force === undefined) {
        if (set.has(c)) { set.delete(c); return false; }
        set.add(c); return true;
      }
      if (force) { set.add(c); return true; }
      set.delete(c); return false;
    }
  };
}

function makeEl(tag) {
  return {
    tagName: tag.toUpperCase(),
    hidden: false,
    textContent: '',
    title: '',
    dataset: {},
    style: {},
    classList: makeClassList(),
    children: [],
    listeners: {},
    appendChild(child) { this.children.push(child); return child; },
    setAttribute() {},
    removeAttribute() {},
    addEventListener(ev, fn) { (this.listeners[ev] = this.listeners[ev] || []).push(fn); },
    dispatch(ev) { (this.listeners[ev] || []).forEach(fn => fn({ preventDefault() {} })); },
    querySelector() { return null; }
  };
}

const sandbox = {
  console,
  setTimeout,
  clearTimeout,
  Promise,
  Array,
  Object,
  String,
  Boolean,
  Number,
  window: { location: { search: '', hash: '' } },
  document: {
    createElement: makeEl,
    createTextNode(t) { return { textContent: String(t) }; },
    querySelectorAll() { return []; },
    body: makeEl('body')
  },
  __rcApp: {
    el(tag, cls, text) {
      const el = makeEl(tag);
      if (text !== undefined) el.textContent = String(text);
      return el;
    },
    $: () => null,
    useIcon: () => makeEl('svg'),
    findDevice: () => null,
    renderP1() {},
    renderP3() {},
    toast() {}
  }
};
sandbox.globalThis = sandbox;
vm.createContext(sandbox);

vm.runInContext(fs.readFileSync(path.join(uiDir, 'assets/js/app-permissions.js'), 'utf8'), sandbox);
vm.runInContext(fs.readFileSync(path.join(uiDir, 'assets/js/app-nav.js'), 'utf8'), sandbox);

const ns = sandbox.__rcApp;
const flush = () => new Promise(r => setImmediate(r)).then(() => new Promise(r => setImmediate(r)));

(async () => {
  let pendingResolve = null;
  let checkCount = 0;
  const missingPerms = {
    platformSupported: true,
    hostReady: false,
    screenRecording: false,
    accessibility: true,
    inputMonitoring: false,
    missingRequired: ['屏幕录制']
  };

  const dom = {
    permBanner: makeEl('div'),
    permBannerText: makeEl('span'),
    btnDismissPerms: makeEl('button'),
    btnRecheckPerms: makeEl('button'),
    titlebarContext: makeEl('div'),
    content: { scrollTop: 0 },
    pages: { p1: makeEl('section'), p2: makeEl('section'), p3: makeEl('section') }
  };
  dom.permBanner.hidden = true;

  const ctx = {
    IS_TAURI: true,
    dom,
    state: {
      route: 'p1',
      sidebarKey: 'device:d1',
      deviceId: 'd1',
      gateStatus: { gate: 'authenticated' },
      permBannerDismissed: false
    },
    runtime: {
      lastPermSnapshot: null
    },
    Bridge: {
      checkPermissions() {
        checkCount += 1;
        if (pendingResolve === 'HOLD') {
          return new Promise(res => { pendingResolve = res; });
        }
        return Promise.resolve(missingPerms);
      }
    }
  };
  ns.wirePermBanner(ctx);

  // 1) Authenticated on p1: checkAndRenderPermBanner caches snapshot but keeps banner hidden.
  ns.checkAndRenderPermBanner(ctx);
  await flush();
  assert.strictEqual(checkCount, 1);
  assert.strictEqual(ctx.runtime.lastPermSnapshot, missingPerms);
  assert.strictEqual(dom.permBanner.hidden, true, 'must stay hidden on p1');

  // 2) Navigate to p2 (开始协助): banner appears immediately with cached snapshot (no extra IPC).
  ns.go(ctx, 'p2', 'assist');
  assert.strictEqual(dom.permBanner.hidden, false, 'must be visible on p2');
  assert.ok(dom.permBannerText.textContent.includes('屏幕录制'), 'banner text should name missing permission');
  assert.strictEqual(checkCount, 1, 'should reuse cached snapshot without redundant IPC');

  // 3) Navigate to p3 and back to p1: banner hides immediately.
  ns.go(ctx, 'p3', 'all');
  assert.strictEqual(dom.permBanner.hidden, true, 'must hide on p3');
  ns.go(ctx, 'p1', 'device:d1');
  assert.strictEqual(dom.permBanner.hidden, true, 'must hide on p1');

  // 4) Async race: recheck started on p2, user navigates to p1 before promise resolves -> stays hidden!
  ns.go(ctx, 'p2', 'assist');
  assert.strictEqual(dom.permBanner.hidden, false);
  pendingResolve = 'HOLD';
  dom.btnRecheckPerms.dispatch('click');
  ns.go(ctx, 'p1', 'device:d1');
  assert.strictEqual(dom.permBanner.hidden, true);
  pendingResolve(missingPerms);
  pendingResolve = null;
  await flush();
  assert.strictEqual(dom.permBanner.hidden, true, 'late checkPermissions resolution must NOT show banner on p1');

  // 5) Dismiss on p2 persists across route switches until explicit recheck.
  ns.go(ctx, 'p2', 'assist');
  assert.strictEqual(dom.permBanner.hidden, false);
  dom.btnDismissPerms.dispatch('click');
  assert.strictEqual(dom.permBanner.hidden, true);
  ns.go(ctx, 'p1', 'device:d1');
  ns.go(ctx, 'p2', 'assist');
  assert.strictEqual(dom.permBanner.hidden, true, 'dismissed banner must stay hidden when returning to p2');

  console.log('PERM_BANNER_P2_ONLY_PASSED');
})().catch(err => {
  console.error(err);
  process.exit(1);
});
"#;

    let output = Command::new("node")
        .arg("-e")
        .arg(script)
        .arg(ui.to_str().expect("utf-8 ui path"))
        .output()
        .expect("spawn node to test perm banner route gating");

    assert!(
        output.status.success(),
        "perm banner route gating Node UI test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("PERM_BANNER_P2_ONLY_PASSED"),
        "unexpected stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}
