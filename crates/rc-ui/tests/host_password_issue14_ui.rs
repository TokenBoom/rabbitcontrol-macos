//! 被控端自定义验证码强度校验与弹窗交互（#14）回归测试：
//! - 前后端同序校验规则（控制字符 → 空白字符 → 可打印 ASCII → 8..=64 长度），空串显式无密码
//! - 报错 DOM 独立挂载于外层容器（不污染 `.rc-modal__input-wrap`），`role="alert"`
//! - 提交期间 `canDismiss` 拦截 `Escape` 与遮罩点击，`Enter` 防重复提交
//! - 外部抢占（如新审批弹窗替换 `activeModal`）后：在途 `.then` 仍更新 `hostStatus` 且不误关新弹窗；`.catch` 走 toast 不吞错
//! - 后端 reject 时保持弹窗打开并展示内联错误；`handleCancel` 仅触发 `options.onCancel` 一次。

use std::path::PathBuf;
use std::process::Command;

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

#[test]
fn issue14_host_password_modal_validation_and_lifecycle_pass_in_node() {
    let ui = ui_dir();
    let script = r#"
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const assert = require('assert');

const uiDir = process.argv[1];

function makeEl(tag) {
  const listeners = {};
  const el = {
    nodeType: 1,
    tagName: String(tag).toUpperCase(),
    className: '',
    type: '',
    value: '',
    placeholder: '',
    maxLength: -1,
    attrs: new Map(),
    style: {},
    children: [],
    parentNode: null,
    hidden: false,
    disabled: false,
    checked: false,
    selectedIndex: 0,
    textContent: '',
    title: '',
    focused: false,
    classList: {
      _s: new Set(),
      add(c) { this._s.add(c); },
      remove(c) { this._s.delete(c); },
      toggle(c, f) { const w = f === undefined ? !this._s.has(c) : Boolean(f); if (w) this._s.add(c); else this._s.delete(c); return w; },
      contains(c) { return this._s.has(c); }
    },
    setAttribute(k, v) { this.attrs.set(k, String(v)); },
    getAttribute(k) { return this.attrs.has(k) ? this.attrs.get(k) : null; },
    setAttributeNS(_ns, k, v) { this.attrs.set(k, String(v)); },
    appendChild(c) { if (c) { c.parentNode = this; this.children.push(c); } return c; },
    removeChild(c) { const i = this.children.indexOf(c); if (i >= 0) { this.children.splice(i, 1); c.parentNode = null; } return c; },
    remove() { if (this.parentNode) this.parentNode.removeChild(this); },
    focus() { this.focused = true; },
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
  return el;
}

function loadAppModules() {
  const docListeners = {};
  const body = makeEl('body');
  const document = {
    body,
    createElement: (tag) => makeEl(tag),
    createElementNS: (_ns, tag) => makeEl(tag),
    querySelector: () => null,
    querySelectorAll: () => [],
    addEventListener(type, fn) { docListeners[type] = (docListeners[type] || []).concat(fn); },
    removeEventListener(type, fn) { docListeners[type] = (docListeners[type] || []).filter(f => f !== fn); },
    dispatch(type, evt) {
      const e = Object.assign({ preventDefault() {}, stopPropagation() {} }, evt || {});
      (docListeners[type] || []).slice().forEach(fn => fn(e));
      return e;
    }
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

  for (const rel of ['assets/js/app-state.js', 'assets/js/app-p2-host.js']) {
    const code = fs.readFileSync(path.join(uiDir, rel), 'utf8');
    vm.runInContext(code, context, { filename: rel });
  }

  const ns = sandbox.__rcApp;
  const toasts = [];
  ns.toast = (_ctx, msg) => { toasts.push(String(msg)); };
  ns.renderP1 = () => {};

  function makeCtx(setHostPasswordImpl) {
    return {
      IS_TAURI: true,
      MOCK: { assist: { code: 'MOCK1234', deviceId: '123456789' } },
      Bridge: {
        setHostPassword: setHostPasswordImpl
      },
      dom: {
        p2Allow: makeEl('input'),
        p2DeviceId: makeEl('span'),
        p2VerifyMode: makeEl('select'),
        p2Code: makeEl('span'),
        p2Eye: makeEl('button'),
        p2Body: makeEl('div'),
        p2SessionBar: makeEl('div'),
        p2SessionList: makeEl('div'),
        p2ConnectedHost: makeEl('span')
      },
      state: {
        hostStatus: { enabled: true, password: 'TEMP1234', customPassword: false },
        allowAssist: true,
        codeVisible: false
      },
      runtime: {
        activeModal: null,
        activeApprovalGen: null
      }
    };
  }

  return { ns, document, body, toasts, makeCtx };
}

function flushMicrotasks() {
  return new Promise(r => setImmediate(r));
}

(async function main() {
  const { ns, document, body, toasts, makeCtx } = loadAppModules();

  // 1) 校验规则完整矩阵（与 Rust 100% 同序）
  assert.strictEqual(ns.validateCustomHostPassword(''), null);
  assert.strictEqual(ns.validateCustomHostPassword('Abcd1234'), null);
  assert.strictEqual(ns.validateCustomHostPassword('A'.repeat(64)), null);
  assert.strictEqual(ns.validateCustomHostPassword('!@#$_-+=98'), null);

  assert.ok(ns.validateCustomHostPassword('1').includes('至少为 8'));
  assert.ok(ns.validateCustomHostPassword('1234567').includes('至少为 8'));
  assert.ok(ns.validateCustomHostPassword('A'.repeat(65)).includes('不能超过 64'));
  assert.ok(ns.validateCustomHostPassword('   ').includes('空白'));
  assert.ok(ns.validateCustomHostPassword('abcd 1234').includes('空白'));
  assert.ok(ns.validateCustomHostPassword('abcd\n1234').includes('控制字符'));
  assert.ok(ns.validateCustomHostPassword('abcd\u00001234').includes('控制字符'));
  assert.ok(ns.validateCustomHostPassword('中文密码1234').includes('英文字母'));

  // 2) 前端拦截短密码 / 纯空格：不调用 Bridge、保持弹窗打开、内联展示错误且不污染 .rc-modal__input-wrap
  const calls = [];
  let deferred = null;
  const ctx = makeCtx((pw, regen) => {
    calls.push({ pw, regen });
    return new Promise((resolve, reject) => { deferred = { resolve, reject }; });
  });

  let cancelCount = 0;
  ns.openCodeSettingsModal(ctx, { onCancel: () => { cancelCount += 1; } });
  const backdrop = ctx.runtime.activeModal.backdrop;
  const input = backdrop.querySelector('input');
  const errEl = backdrop.querySelector('.rc-modal__error');
  const inputWrap = backdrop.querySelector('.rc-modal__input-wrap');
  const buttons = backdrop.querySelectorAll('button');
  const regenBtn = buttons.find(b => b.textContent === '刷新临时验证码');
  const cancelBtn = buttons.find(b => b.textContent === '取消');
  const saveBtn = buttons.find(b => b.textContent === '保存自定义');

  assert.strictEqual(input.maxLength, 64);
  assert.strictEqual(errEl.getAttribute('role'), 'alert');
  assert.strictEqual(errEl.hidden, true);
  assert.notStrictEqual(errEl.parentNode, inputWrap, 'error element must live outside .rc-modal__input-wrap');

  input.value = '1234567';
  saveBtn.dispatch('click');
  assert.strictEqual(calls.length, 0);
  assert.strictEqual(errEl.hidden, false);
  assert.ok(errEl.textContent.includes('至少为 8'));
  assert.ok(ctx.runtime.activeModal !== null);

  input.value = '   ';
  saveBtn.dispatch('click');
  assert.strictEqual(calls.length, 0);
  assert.ok(errEl.textContent.includes('空白'));

  // 输入变更时清除内联错误
  input.value = 'Abcd1234';
  input.dispatch('input');
  assert.strictEqual(errEl.hidden, true);

  // 3) 提交期间：按钮禁用、canDismiss 拦截 Escape 与遮罩点击、Enter 不重复提交
  saveBtn.dispatch('click');
  assert.strictEqual(calls.length, 1);
  assert.strictEqual(calls[0].pw, 'Abcd1234');
  assert.strictEqual(calls[0].regen, false);
  assert.strictEqual(saveBtn.disabled, true);
  assert.strictEqual(cancelBtn.disabled, true);
  assert.strictEqual(regenBtn.disabled, true);
  assert.strictEqual(input.disabled, true);

  // Escape 与遮罩点击在提交中被拦截
  document.dispatch('keydown', { key: 'Escape' });
  backdrop.dispatch('click', { target: backdrop });
  cancelBtn.dispatch('click');
  assert.ok(ctx.runtime.activeModal !== null, 'modal must stay open while submitting');

  // 再次按 Enter 不触发重复提交
  input.dispatch('keydown', { key: 'Enter' });
  assert.strictEqual(calls.length, 1);

  // 4) 后端 reject：恢复按钮、保持弹窗打开、内联报错，不触发 onCancel
  deferred.reject(new Error('自定义验证码长度至少为 8 个字符'));
  await flushMicrotasks();
  assert.ok(ctx.runtime.activeModal !== null, 'modal must remain open on backend reject');
  assert.strictEqual(saveBtn.disabled, false);
  assert.strictEqual(cancelBtn.disabled, false);
  assert.strictEqual(errEl.hidden, false);
  assert.ok(errEl.textContent.includes('保存验证码失败：自定义验证码长度至少为 8 个字符'));
  assert.strictEqual(cancelCount, 0);

  // 5) 点击取消仅触发 onCancel 一次
  cancelBtn.dispatch('click');
  assert.strictEqual(ctx.runtime.activeModal, null);
  assert.strictEqual(cancelCount, 1);

  // 6) 外部抢占场景 A（在途 .then + 过期快照 pendingApproval=null）：抢占的审批弹窗绝对不被误关，hostStatus 仍被更新
  toasts.length = 0;
  calls.length = 0;
  let cancelCount2 = 0;
  ns.openCodeSettingsModal(ctx, { onCancel: () => { cancelCount2 += 1; } });
  const input2 = ctx.runtime.activeModal.backdrop.querySelector('input');
  const saveBtn2 = ctx.runtime.activeModal.backdrop.querySelectorAll('button').find(b => b.textContent === '保存自定义');
  input2.value = '';
  saveBtn2.dispatch('click');
  assert.strictEqual(calls.length, 1);
  assert.strictEqual(calls[0].pw, null);

  // 模拟在途落盘期间审批弹窗抢占 activeModal，而旧快照 pendingApproval 仍为 null
  const approvalPrompt = { generation: 99, remote_addr: '1.2.3.4:5555', password_verified: false };
  ns.openApprovalModal(ctx, approvalPrompt);
  const approvalModal = ctx.runtime.activeModal;
  assert.ok(approvalModal !== null);
  assert.strictEqual(cancelCount2, 1);

  deferred.resolve({ enabled: true, password: '', customPassword: true, pendingApproval: null });
  await flushMicrotasks();
  assert.strictEqual(ctx.runtime.activeModal, approvalModal, 'stale snapshot resolve must not close preempting approval modal');
  assert.strictEqual(ctx.runtime.activeApprovalGen, approvalPrompt.generation);
  assert.strictEqual(ctx.state.hostStatus.customPassword, true);
  assert.strictEqual(ctx.state.hostStatus.password, '');
  assert.ok(toasts.some(t => t.includes('已关闭密码')));

  // 6b) 外部抢占场景 A2：普通非审批弹窗抢占时，在途 .then 亦不得误关新弹窗
  ns.closeModal(ctx, true);
  toasts.length = 0;
  ns.openCodeSettingsModal(ctx);
  const input2b = ctx.runtime.activeModal.backdrop.querySelector('input');
  const saveBtn2b = ctx.runtime.activeModal.backdrop.querySelectorAll('button').find(b => b.textContent === '保存自定义');
  input2b.value = 'ValidPass1';
  saveBtn2b.dispatch('click');
  ns.showModal(ctx, { title: '其他弹窗', desc: '不应被误关' });
  const otherModal = ctx.runtime.activeModal;
  deferred.resolve({ enabled: true, password: 'ValidPass1', customPassword: true });
  await flushMicrotasks();
  assert.strictEqual(ctx.runtime.activeModal, otherModal, 'in-flight resolve must not close preempting non-approval modal');
  assert.strictEqual(ctx.state.hostStatus.password, 'ValidPass1');

  // 6c) 不可字符串化异常（如 Object.create(null)）：必须恢复 submitting 状态且不卡死弹窗
  ns.closeModal(ctx, true);
  ns.openCodeSettingsModal(ctx);
  const input2c = ctx.runtime.activeModal.backdrop.querySelector('input');
  const errEl2c = ctx.runtime.activeModal.backdrop.querySelector('.rc-modal__error');
  const saveBtn2c = ctx.runtime.activeModal.backdrop.querySelectorAll('button').find(b => b.textContent === '保存自定义');
  input2c.value = 'ValidPass2';
  saveBtn2c.dispatch('click');
  deferred.reject(Object.create(null));
  await flushMicrotasks();
  assert.strictEqual(saveBtn2c.disabled, false, 'submitting must recover even when error cannot be coerced to string');
  assert.strictEqual(errEl2c.hidden, false);
  assert.ok(errEl2c.textContent.includes('操作失败，请重试'));
  document.dispatch('keydown', { key: 'Escape' });
  assert.strictEqual(ctx.runtime.activeModal, null, 'modal must be dismissible again after uncoercible rejection');

  // 7) 外部抢占场景 B（在途 .catch）：不吞错、改走 toast，且不关新弹窗
  toasts.length = 0;
  ns.openCodeSettingsModal(ctx);
  const regenBtn3 = ctx.runtime.activeModal.backdrop.querySelectorAll('button').find(b => b.textContent === '刷新临时验证码');
  regenBtn3.dispatch('click');
  ns.openApprovalModal(ctx, { generation: 100, remote_addr: '1.2.3.4:6666', password_verified: false });
  const approvalModal2 = ctx.runtime.activeModal;

  deferred.reject('后台服务忙碌');
  await flushMicrotasks();
  assert.strictEqual(ctx.runtime.activeModal, approvalModal2);
  assert.ok(toasts.some(t => t.includes('刷新验证码失败：后台服务忙碌')));

  console.log('ALL_ISSUE14_UI_ASSERTIONS_PASSED');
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
        .expect("spawn node to test Issue #14 modal UI");

    assert!(
        output.status.success(),
        "Issue #14 Node UI test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("ALL_ISSUE14_UI_ASSERTIONS_PASSED"),
        "unexpected stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}
