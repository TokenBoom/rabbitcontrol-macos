/* session-input.js —— 外设设置、系统快捷键弹窗、键鼠/滚轮热路径合并转发、Stage Rect 与窗口缩放 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  function initInput(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var peripheralsState = state.peripheralsState;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var ErrorDisplay = ctx.ErrorDisplay;
    var toast = ns.toast;

    /* Item #3：全局捕获阶段无条件拦截 contextmenu，彻底消除 WKWebView 原生「重新加载」菜单；
     * 不调用 stopPropagation，以确保 #screen-tab 自定义右键分辨率菜单正常触发。 */
    document.addEventListener(
      'contextmenu',
      function (e) {
        e.preventDefault();
      },
      true
    );

    /* 在舞台区提前阻断鼠标右键默认行为，防止 macOS WebKit 启动原生右键跟踪 */
    dom.stage.addEventListener('mousedown', function (e) {
      if (e.button === 2) {
        e.preventDefault();
      }
    });
    dom.stage.addEventListener('pointerdown', function (e) {
      if (e.button === 2) {
        e.preventDefault();
      }
    });

    function syncPeripheralsUi() {
      if (dom.optSendSysShortcutsBtn) {
        var on = Boolean(peripheralsState.sendSystemShortcuts);
        dom.optSendSysShortcutsBtn.setAttribute('aria-checked', on ? 'true' : 'false');
        var ck = dom.optSendSysShortcutsBtn.querySelector('.sn-check');
        if (ck) ck.hidden = !on;
      }
      var mm = peripheralsState.mouseMode || 'smart';
      if (dom.menuMouseModeValEl) {
        dom.menuMouseModeValEl.textContent = ns.MOUSE_MODE_LABELS[mm] || '智能鼠标';
      }
      if (dom.mouseModeMenuEl) {
        Array.prototype.forEach.call(
          dom.mouseModeMenuEl.querySelectorAll('[data-mouse-mode]'),
          function (btn) {
            var checked = btn.getAttribute('data-mouse-mode') === mm;
            btn.setAttribute('aria-checked', checked ? 'true' : 'false');
            var ck = btn.querySelector('.sn-check');
            if (ck) ck.hidden = !checked;
          }
        );
      }
      if (typeof ctx.fn.syncCursorVisibility === 'function') {
        ctx.fn.syncCursorVisibility();
      }
    }

    function applyMouseMode(mode, persist, showToast, rollbackOverride) {
      var prevMode =
        rollbackOverride && typeof rollbackOverride.mouseMode === 'string'
          ? rollbackOverride.mouseMode
          : peripheralsState.mouseMode;
      var norm = mode === 'remote' || mode === 'local' ? mode : 'smart';
      peripheralsState.mouseMode = norm;
      syncPeripheralsUi();
      if (IS_TAURI && typeof Bridge.setSessionPeripherals === 'function') {
        Bridge.setSessionPeripherals({
          mouseMode: norm,
          persist: persist !== false
        })
          .then(function () {
            if (showToast) {
              toast('鼠标模式已切换为：' + (ns.MOUSE_MODE_LABELS[norm] || '智能鼠标'));
            }
          })
          .catch(function (err) {
            peripheralsState.mouseMode = prevMode;
            syncPeripheralsUi();
            toast('切换鼠标模式失败：' + String(err || '未知错误'));
          });
      } else if (showToast) {
        toast('鼠标模式已切换为：' + (ns.MOUSE_MODE_LABELS[norm] || '智能鼠标'));
      }
    }

    function applySystemShortcuts(
      enabled,
      exceptions,
      persist,
      showToast,
      customSuccessToast,
      rollbackOverride
    ) {
      var prevEnabled =
        rollbackOverride && typeof rollbackOverride.sendSystemShortcuts === 'boolean'
          ? rollbackOverride.sendSystemShortcuts
          : peripheralsState.sendSystemShortcuts;
      var prevExceptions =
        rollbackOverride && Array.isArray(rollbackOverride.shortcutExceptions)
          ? rollbackOverride.shortcutExceptions.slice()
          : peripheralsState.shortcutExceptions.slice();
      peripheralsState.sendSystemShortcuts = Boolean(enabled);
      if (Array.isArray(exceptions)) {
        peripheralsState.shortcutExceptions = exceptions.slice();
      }
      syncPeripheralsUi();
      if (IS_TAURI && typeof Bridge.setSessionPeripherals === 'function') {
        Bridge.setSessionPeripherals({
          sendSystemShortcuts: peripheralsState.sendSystemShortcuts,
          shortcutExceptions: peripheralsState.shortcutExceptions,
          persist: persist !== false
        })
          .then(function () {
            if (customSuccessToast) {
              toast(customSuccessToast);
            } else if (showToast) {
              toast(
                peripheralsState.sendSystemShortcuts
                  ? '已开启发送系统快捷键到被控端'
                  : '已关闭发送系统快捷键到被控端'
              );
            }
          })
          .catch(function (err) {
            peripheralsState.sendSystemShortcuts = prevEnabled;
            peripheralsState.shortcutExceptions = prevExceptions;
            syncPeripheralsUi();
            toast('系统快捷键设置失败：' + String(err || '请检查辅助功能权限'));
          });
      } else if (customSuccessToast) {
        toast(customSuccessToast);
      } else if (showToast) {
        toast(
          peripheralsState.sendSystemShortcuts
            ? '已开启发送系统快捷键到被控端（预览）'
            : '已关闭发送系统快捷键到被控端（预览）'
        );
      }
    }

    function openShortcutsModal() {
      releaseActiveInputs(true);
      ctx.fn.closePopover();
      if (!dom.shortcutsModalBackdrop || !dom.shortcutsListEl) return;
      dom.shortcutsListEl.textContent = '';
      var excSet = Object.create(null);
      peripheralsState.shortcutExceptions.forEach(function (id) {
        excSet[String(id).toLowerCase()] = true;
      });
      ns.SHORTCUT_CATALOG.forEach(function (item) {
        var row = document.createElement('label');
        row.className = 'sn-shortcut-row';
        var left = document.createElement('span');
        left.className = 'sn-shortcut-row__left';
        var cb = document.createElement('input');
        cb.type = 'checkbox';
        cb.value = item.id;
        cb.checked = Boolean(excSet[item.id]);
        var lbl = document.createElement('span');
        lbl.textContent = item.label;
        left.appendChild(cb);
        left.appendChild(lbl);
        var keyEl = document.createElement('span');
        keyEl.className = 'sn-shortcut-row__key';
        keyEl.textContent = item.key;
        row.appendChild(left);
        row.appendChild(keyEl);
        dom.shortcutsListEl.appendChild(row);
      });
      dom.shortcutsModalBackdrop.hidden = false;
      syncShortcutTapSuspended();
    }

    function closeShortcutsModal() {
      if (dom.shortcutsModalBackdrop) dom.shortcutsModalBackdrop.hidden = true;
      syncShortcutTapSuspended();
    }

    function sendKeyCombo(modCodes, keyCode) {
      if (state.watchMode) {
        toast('观看模式下无法发送快捷键');
        return false;
      }
      if (!IS_TAURI || !state.realSessionActive) {
        toast('快捷键将在远控连接后生效');
        return false;
      }
      var mods = Array.isArray(modCodes) ? modCodes : [];
      var flags = { ctrl: false, shift: false, alt: false, meta: false };
      function setFlag(code, on) {
        if (code === 'ControlLeft' || code === 'ControlRight') flags.ctrl = on;
        if (code === 'ShiftLeft' || code === 'ShiftRight') flags.shift = on;
        if (code === 'AltLeft' || code === 'AltRight') flags.alt = on;
        if (code === 'MetaLeft' || code === 'MetaRight') flags.meta = on;
      }
      /* 严格串行化组合键 IPC 派发，杜绝并发 Promise 乱序导致抬起先于按下。 */
      var payloads = [];
      function queueKey(code, pressed) {
        payloads.push({
          kind: 'key',
          code: code,
          pressed: pressed,
          ctrl: flags.ctrl,
          shift: flags.shift,
          alt: flags.alt,
          meta: flags.meta
        });
      }
      mods.forEach(function (mc) {
        setFlag(mc, true);
        queueKey(mc, true);
      });
      queueKey(keyCode, true);
      queueKey(keyCode, false);
      for (var i = mods.length - 1; i >= 0; i--) {
        setFlag(mods[i], false);
        queueKey(mods[i], false);
      }
      var chain = Promise.resolve();
      payloads.forEach(function (payload) {
        chain = chain.then(function () {
          return Bridge.sendInputEvent(payload).catch(function () {});
        });
      });
      return true;
    }

    if (dom.secPrivacy && dom.secMute && dom.secLock) {
      syncPeripheralsUi();
    }

    if (dom.optSendSysShortcutsBtn) {
      dom.optSendSysShortcutsBtn.addEventListener('click', function (e) {
        e.preventDefault();
        applySystemShortcuts(
          !peripheralsState.sendSystemShortcuts,
          peripheralsState.shortcutExceptions,
          true,
          true
        );
        ctx.fn.closePopover();
      });
    }
    if (dom.btnConfigShortcuts) {
      dom.btnConfigShortcuts.addEventListener('click', function (e) {
        e.preventDefault();
        openShortcutsModal();
      });
    }
    if (dom.shortcutsModalCloseBtn) {
      dom.shortcutsModalCloseBtn.addEventListener('click', closeShortcutsModal);
    }
    if (dom.shortcutsCancelBtn) {
      dom.shortcutsCancelBtn.addEventListener('click', closeShortcutsModal);
    }
    if (dom.shortcutsModalBackdrop) {
      dom.shortcutsModalBackdrop.addEventListener('click', function (e) {
        if (e.target === dom.shortcutsModalBackdrop) closeShortcutsModal();
      });
    }
    if (dom.shortcutsResetBtn && dom.shortcutsListEl) {
      dom.shortcutsResetBtn.addEventListener('click', function () {
        Array.prototype.forEach.call(
          dom.shortcutsListEl.querySelectorAll('input[type="checkbox"]'),
          function (cb) {
            cb.checked = false;
          }
        );
      });
    }
    if (dom.shortcutsSaveBtn && dom.shortcutsListEl) {
      dom.shortcutsSaveBtn.addEventListener('click', function () {
        var nextExc = [];
        Array.prototype.forEach.call(
          dom.shortcutsListEl.querySelectorAll('input[type="checkbox"]'),
          function (cb) {
            if (cb.checked && cb.value) nextExc.push(cb.value);
          }
        );
        closeShortcutsModal();
        applySystemShortcuts(
          peripheralsState.sendSystemShortcuts,
          nextExc,
          true,
          false,
          '已保存快捷键例外配置（本机保留 ' + nextExc.length + ' 项）'
        );
      });
    }
    if (dom.peripheralsEl) {
      Array.prototype.forEach.call(
        dom.peripheralsEl.querySelectorAll('.sn-submenu__item, .sn-submenu__row'),
        function (mi) {
          if (mi !== dom.menuMouseModeItem) {
            mi.addEventListener('pointerenter', function () {
              ctx.fn.scheduleNestedClose();
            });
          }
        }
      );
      var COMBO_MAP = {
        spotlight: { mods: ['MetaLeft'], key: 'Space', label: 'Spotlight (⌘Space)' },
        'switch-app': { mods: ['MetaLeft'], key: 'Tab', label: '切换应用 (⌘Tab)' },
        'force-quit': { mods: ['AltLeft', 'MetaLeft'], key: 'Escape', label: '强制退出应用 (⌥⌘Esc)' },
        screenshot: { mods: ['ShiftLeft', 'MetaLeft'], key: 'Digit3', label: '截屏 (⇧⌘3)' }
      };
      Array.prototype.forEach.call(
        dom.peripheralsEl.querySelectorAll('[data-combo]'),
        function (btn) {
          btn.addEventListener('click', function (e) {
            e.preventDefault();
            var kind = btn.getAttribute('data-combo');
            ctx.fn.closePopover();
            if (kind === 'lock-screen') {
              ctx.fn.lockRemoteScreenNow();
              return;
            }
            var spec = COMBO_MAP[kind];
            if (!spec) return;
            if (sendKeyCombo(spec.mods, spec.key)) {
              toast('已发送快捷键：' + spec.label);
            }
          });
        }
      );
    }
    if (dom.menuMouseModeItem && dom.mouseModeMenuEl) {
      var openMouseSub = function () {
        ctx.fn.cancelNestedClose();
        ctx.fn.openNestedMenu(dom.menuMouseModeItem, dom.mouseModeMenuEl);
      };
      dom.menuMouseModeItem.addEventListener('pointerenter', openMouseSub);
      dom.menuMouseModeItem.addEventListener('focus', openMouseSub);
      dom.menuMouseModeItem.addEventListener('click', function (e) {
        e.preventDefault();
        openMouseSub();
      });
      dom.mouseModeMenuEl.addEventListener('pointerenter', function () {
        ctx.fn.cancelNestedClose();
      });
      Array.prototype.forEach.call(
        dom.mouseModeMenuEl.querySelectorAll('[data-mouse-mode]'),
        function (btn) {
          btn.addEventListener('click', function (e) {
            e.preventDefault();
            var mode = btn.getAttribute('data-mouse-mode') || 'smart';
            applyMouseMode(mode, true, true);
            ctx.fn.closePopover();
          });
        }
      );
    }

    /* ── 快捷键与键盘按压状态追踪（§7.3，防失焦/浮层/观看模式/⌘组合键卡键） ── */
    var swallowEscapeKeyup = false;
    var swallowNextScreenKeyup = false;
    /** 仅追踪已转发过 pressed:true 且尚未转发 pressed:false 的瞬时键（排除锁存键 CapsLock）。 */
    var forwardedPressedKeys = new Map();
    /** 最近一次在当前窗口观测到的本机 CapsLock 锁定态（null 表示尚未建立基线，失焦/切只读后重置）。 */
    var lastObservedCapsLock = null;
    var releasePointerButtonsFn = null;
    var lastSentTapSuspended = false;

    function syncShortcutTapSuspended(forceSuspended) {
      if (!IS_TAURI || !Bridge || typeof Bridge.setSessionShortcutTapSuspended !== 'function') {
        return;
      }
      var nextSuspended =
        typeof forceSuspended === 'boolean'
          ? forceSuspended
          : Boolean(
              state.openPopover ||
                ns.isAnySessionModalOpen(ctx) ||
                isTypingTarget(document.activeElement)
            );
      if (nextSuspended === lastSentTapSuspended) {
        return;
      }
      lastSentTapSuspended = nextSuspended;
      Bridge.setSessionShortcutTapSuspended(nextSuspended).catch(function () {});
    }

    function observeCapsLockState(e) {
      if (e && typeof e.getModifierState === 'function') {
        lastObservedCapsLock = Boolean(e.getModifierState('CapsLock'));
      }
    }

    function seedCapsLockState(on) {
      if (typeof on === 'boolean') {
        lastObservedCapsLock = on;
      }
    }

    function sendCapsLockPulse(e) {
      ctx.fn.flushStagePointerMove();
      ctx.fn.flushStageWheel();
      var base = {
        kind: 'key',
        code: 'CapsLock',
        ctrl: Boolean(e.ctrlKey),
        shift: Boolean(e.shiftKey),
        alt: Boolean(e.altKey),
        meta: Boolean(e.metaKey)
      };
      Bridge.sendInputEvent(Object.assign({}, base, { pressed: true })).catch(function () {});
      Bridge.sendInputEvent(Object.assign({}, base, { pressed: false })).catch(function () {});
    }

    function handleCapsLockEvent(e, isKeyDown) {
      if (e.repeat) return;
      var nextState =
        typeof e.getModifierState === 'function' ? Boolean(e.getModifierState('CapsLock')) : null;
      if (nextState !== null) {
        if (lastObservedCapsLock !== null) {
          if (nextState === lastObservedCapsLock) {
            return;
          }
          lastObservedCapsLock = nextState;
          sendCapsLockPulse(e);
          return;
        }
        lastObservedCapsLock = nextState;
        /* 尚未收到 OS 基线（如非 macOS 预览/未触发焦点事件）：macOS WKWebView 开启大写发 keydown(true)、
         * 关闭发 keyup(false)；真实获焦/建连/退出只读时均由后端 session://caps-lock-baseline 提前播种。 */
        if ((isKeyDown && nextState === true) || (!isKeyDown && nextState === false)) {
          sendCapsLockPulse(e);
        }
        return;
      }
      if (isKeyDown) {
        sendCapsLockPulse(e);
      }
    }

    function isTypingTarget(target) {
      return Boolean(
        target &&
          (target.tagName === 'INPUT' ||
            target.tagName === 'SELECT' ||
            target.tagName === 'TEXTAREA' ||
            target.isContentEditable)
      );
    }

    function isModifierKeyCode(code) {
      return (
        code === 'ControlLeft' ||
        code === 'ControlRight' ||
        code === 'ShiftLeft' ||
        code === 'ShiftRight' ||
        code === 'AltLeft' ||
        code === 'AltRight' ||
        code === 'MetaLeft' ||
        code === 'MetaRight'
      );
    }

    function modifierFlagsFromCodes(codes) {
      var flags = { ctrl: false, shift: false, alt: false, meta: false };
      for (var i = 0; i < codes.length; i++) {
        var c = codes[i];
        if (c === 'ControlLeft' || c === 'ControlRight') flags.ctrl = true;
        else if (c === 'ShiftLeft' || c === 'ShiftRight') flags.shift = true;
        else if (c === 'AltLeft' || c === 'AltRight') flags.alt = true;
        else if (c === 'MetaLeft' || c === 'MetaRight') flags.meta = true;
      }
      return flags;
    }

    function releaseForwardedKeys(sendEvents) {
      lastObservedCapsLock = null;
      swallowEscapeKeyup = false;
      swallowNextScreenKeyup = false;
      if (forwardedPressedKeys.size === 0) {
        return Promise.resolve();
      }
      var codes = Array.from(forwardedPressedKeys.keys());
      forwardedPressedKeys.clear();
      if (sendEvents === false || !IS_TAURI || !state.realSessionActive) {
        return Promise.resolve();
      }
      if (typeof ctx.fn.flushStagePointerMove === 'function') {
        ctx.fn.flushStagePointerMove();
      }
      if (typeof ctx.fn.flushStageWheel === 'function') {
        ctx.fn.flushStageWheel();
      }
      var normalKeys = [];
      var modKeys = [];
      for (var i = 0; i < codes.length; i++) {
        if (isModifierKeyCode(codes[i])) {
          modKeys.push(codes[i]);
        } else {
          normalKeys.push(codes[i]);
        }
      }
      var promises = [];
      var activeFlags = modifierFlagsFromCodes(modKeys);
      for (var n = 0; n < normalKeys.length; n++) {
        promises.push(
          Bridge.sendInputEvent({
            kind: 'key',
            code: normalKeys[n],
            pressed: false,
            ctrl: activeFlags.ctrl,
            shift: activeFlags.shift,
            alt: activeFlags.alt,
            meta: activeFlags.meta
          }).catch(function () {})
        );
      }
      for (var m = modKeys.length - 1; m >= 0; m--) {
        var modCode = modKeys.pop();
        var remFlags = modifierFlagsFromCodes(modKeys);
        promises.push(
          Bridge.sendInputEvent({
            kind: 'key',
            code: modCode,
            pressed: false,
            ctrl: remFlags.ctrl,
            shift: remFlags.shift,
            alt: remFlags.alt,
            meta: remFlags.meta
          }).catch(function () {})
        );
      }
      return promises.length > 0 ? Promise.all(promises) : Promise.resolve();
    }

    function releaseActiveInputs(sendEvents) {
      var kp = releaseForwardedKeys(sendEvents);
      var mp =
        typeof releasePointerButtonsFn === 'function'
          ? releasePointerButtonsFn(sendEvents)
          : Promise.resolve();
      return Promise.all([kp, mp]);
    }

    document.addEventListener('keydown', function (e) {
      var typing = isTypingTarget(e.target);

      if (e.key === 'Escape') {
        if (dom.privacyPreviewOverlay && !dom.privacyPreviewOverlay.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          ctx.fn.closePrivacyPreview();
          syncShortcutTapSuspended();
          return;
        }
        if (dom.privacyModalBackdrop && !dom.privacyModalBackdrop.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          ctx.fn.closePrivacyModal();
          syncShortcutTapSuspended();
          return;
        }
        if (dom.shortcutsModalBackdrop && !dom.shortcutsModalBackdrop.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          closeShortcutsModal();
          return;
        }
        if (ErrorDisplay && typeof ErrorDisplay.isModalOpen === 'function' && ErrorDisplay.isModalOpen()) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          ErrorDisplay.closeModal();
          syncShortcutTapSuspended();
          return;
        }
        if (dom.remoteUpdateModalBackdrop && !dom.remoteUpdateModalBackdrop.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          ctx.fn.closeRemoteUpdateModal();
          syncShortcutTapSuspended();
          return;
        }
        /* Esc 仅在有打开的菜单/气泡时逐级关闭并吞掉按压与抬起事件；否则透传给被控端 */
        if (state.activeNestedEl && !state.activeNestedEl.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          ctx.fn.closeNestedMenu();
          return;
        }
        if (state.activeSubmenuEl && !state.activeSubmenuEl.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          ctx.fn.closeSubmenu();
          return;
        }
        if (state.openPopover) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          ctx.fn.closePopover();
          return;
        }
      }

      if (typing || ns.isAnySessionModalOpen(ctx)) return;

      /* ⌥⌘N：切换下一个屏幕（macOS 上 Option+N 会产出 Dead/˜，必须按物理 e.code 匹配并吞掉对应 keyup） */
      if (
        e.altKey &&
        e.metaKey &&
        !e.ctrlKey &&
        (e.code === 'KeyN' || e.key === 'n' || e.key === 'N')
      ) {
        e.preventDefault();
        swallowNextScreenKeyup = true;
        ctx.fn.switchToNextDisplay();
        return;
      }

      /* Tauri 真实控制会话：转发键盘按下（含单键 f/F 与未消费的 Esc） */
      if (Bridge && Bridge.isTauri && state.realSessionActive && !state.watchMode && !state.openPopover) {
        var code = e.code || '';
        if (!code) return;
        e.preventDefault();
        if (code === 'CapsLock') {
          handleCapsLockEvent(e, true);
          return;
        }
        observeCapsLockState(e);
        if (!forwardedPressedKeys.has(code)) {
          forwardedPressedKeys.set(code, {
            pressedUnderMeta: Boolean(e.metaKey) && !isModifierKeyCode(code)
          });
        }
        ctx.fn.flushStagePointerMove();
        ctx.fn.flushStageWheel();
        Bridge.sendInputEvent({
          kind: 'key',
          code: code,
          pressed: true,
          ctrl: e.ctrlKey,
          shift: e.shiftKey,
          alt: e.altKey,
          meta: e.metaKey
        }).catch(function () {});
      }
    });

    if (IS_TAURI) {
      if (typeof Bridge.onCapsLockBaseline === 'function') {
        Bridge.onCapsLockBaseline(seedCapsLockState);
      }
      document.addEventListener(
        'pointerup',
        function (e) {
          if (!document.hidden && state.realSessionActive && !state.watchMode) {
            observeCapsLockState(e);
          }
        },
        true
      );
      function flushMetaChordKeys(e) {
        if (
          !state.realSessionActive ||
          forwardedPressedKeys.has('MetaLeft') ||
          forwardedPressedKeys.has('MetaRight')
        ) {
          return;
        }
        var metaStale = [];
        forwardedPressedKeys.forEach(function (metaInfo, heldCode) {
          if (metaInfo && metaInfo.pressedUnderMeta && !isModifierKeyCode(heldCode)) {
            metaStale.push(heldCode);
          }
        });
        for (var s = 0; s < metaStale.length; s++) {
          forwardedPressedKeys.delete(metaStale[s]);
          Bridge.sendInputEvent({
            kind: 'key',
            code: metaStale[s],
            pressed: false,
            ctrl: e.ctrlKey,
            shift: e.shiftKey,
            alt: e.altKey,
            meta: false
          }).catch(function () {});
        }
      }

      document.addEventListener('keyup', function (e) {
        var code = e.code || '';
        var typing = isTypingTarget(e.target);

        if (code !== 'CapsLock' && state.realSessionActive && !state.watchMode) {
          observeCapsLockState(e);
        }

        /* 只要该物理键此前已向被控端转发过 pressed:true，无论当前是否切入观看模式、
         * 打开浮层/弹窗或聚焦输入框，都必须成对补发 pressed:false，绝不卡键。 */
        if (code && forwardedPressedKeys.has(code)) {
          forwardedPressedKeys.delete(code);
          if (!typing) {
            e.preventDefault();
          }
          if (state.realSessionActive) {
            ctx.fn.flushStagePointerMove();
            ctx.fn.flushStageWheel();
            Bridge.sendInputEvent({
              kind: 'key',
              code: code,
              pressed: false,
              ctrl: e.ctrlKey,
              shift: e.shiftKey,
              alt: e.altKey,
              meta: e.metaKey
            }).catch(function () {});

            /* macOS WKWebView 在按住 Meta(⌘) 期间不会对非修饰键派发 keyup；
             * 当双侧 Meta 全部抬起时，补发所有在 Meta 按住期间压下的非修饰键释放事件。 */
            if (code === 'MetaLeft' || code === 'MetaRight') {
              flushMetaChordKeys(e);
            }
          }
          return;
        }

        /* 即使此前错过了 Meta 按下边沿（例如按住 ⌘ 切入 S1 窗口后触发 ⌘C 再松 ⌘），
         * 仍须在 Meta 抬起时补发按住 Meta 期间压下的非修饰键释放事件，杜绝卡键。 */
        if (code === 'MetaLeft' || code === 'MetaRight') {
          flushMetaChordKeys(e);
        }

        if (e.key === 'Escape' && swallowEscapeKeyup) {
          swallowEscapeKeyup = false;
          e.preventDefault();
          return;
        }
        if (swallowNextScreenKeyup && (code === 'KeyN' || e.key === 'n' || e.key === 'N')) {
          swallowNextScreenKeyup = false;
          e.preventDefault();
          return;
        }
        /* CapsLock 在 macOS WKWebView 为电平事件（关闭大写时仅发 keyup 无前置 keydown），
         * 统一经 handleCapsLockEvent 去重并归一化为 [down, up] 边沿脉冲。 */
        if (
          code === 'CapsLock' &&
          state.realSessionActive &&
          !state.watchMode &&
          !state.openPopover &&
          !ns.isAnySessionModalOpen(ctx) &&
          !typing
        ) {
          e.preventDefault();
          handleCapsLockEvent(e, false);
        }
      });

      document.addEventListener('focusin', function (e) {
        if (isTypingTarget(e.target)) {
          releaseForwardedKeys(true);
          syncShortcutTapSuspended(true);
        } else {
          syncShortcutTapSuspended();
        }
      });

      document.addEventListener('focusout', function (e) {
        syncShortcutTapSuspended(
          Boolean(
            state.openPopover ||
              ns.isAnySessionModalOpen(ctx) ||
              isTypingTarget(e && e.relatedTarget)
          )
        );
      });

      document.addEventListener('visibilitychange', function () {
        if (document.hidden) {
          releaseActiveInputs(true);
        }
      });

      document.addEventListener('rc-modal-open', function () {
        releaseActiveInputs(true);
        syncShortcutTapSuspended(true);
      });

      document.addEventListener('rc-modal-close', function () {
        syncShortcutTapSuspended();
      });

      /* Stage ResizeObserver → Rust stage_rect（CSS 像素，由 Rust 乘以 scale_factor） */
      var cachedStageLineHeight = 16;
      var cachedStageRect = { left: 0, top: 0, width: 0, height: 0 };

      ctx.fn.invalidateStageRectCache = function () {
        cachedStageRect.width = 0;
        cachedStageRect.height = 0;
      };

      function getStageRectFast() {
        if (cachedStageRect.width > 0 && cachedStageRect.height > 0) {
          return cachedStageRect;
        }
        var r = dom.stage.getBoundingClientRect();
        if (r.width > 0 && r.height > 0) {
          cachedStageRect.left = r.left;
          cachedStageRect.top = r.top;
          cachedStageRect.width = r.width;
          cachedStageRect.height = r.height;
        }
        return r;
      }

      function updateCachedStageLineHeight() {
        var lh = parseFloat(window.getComputedStyle(dom.stage).lineHeight);
        if (isFinite(lh) && lh > 0) cachedStageLineHeight = lh;
      }

      function reportStageRect() {
        updateCachedStageLineHeight();
        var r = dom.stage.getBoundingClientRect();
        if (!(r.width > 0 && r.height > 0)) return;
        cachedStageRect.left = r.left;
        cachedStageRect.top = r.top;
        cachedStageRect.width = r.width;
        cachedStageRect.height = r.height;
        Bridge.stageRect({
          x: r.left,
          y: r.top,
          width: r.width,
          height: r.height
        }).catch(function () {});
      }

      ctx.fn.reportStageRect = reportStageRect;

      var stageSyncRafId = 0;
      var stageSyncTimer120 = 0;
      var stageSyncTimer350 = 0;
      window.__rcScheduleStageRectSync = function () {
        if (stageSyncRafId && typeof window.cancelAnimationFrame === 'function') {
          window.cancelAnimationFrame(stageSyncRafId);
          stageSyncRafId = 0;
        }
        if (stageSyncTimer120) {
          window.clearTimeout(stageSyncTimer120);
          stageSyncTimer120 = 0;
        }
        if (stageSyncTimer350) {
          window.clearTimeout(stageSyncTimer350);
          stageSyncTimer350 = 0;
        }
        if (typeof window.requestAnimationFrame === 'function') {
          stageSyncRafId = window.requestAnimationFrame(function () {
            stageSyncRafId = 0;
            reportStageRect();
          });
        } else {
          reportStageRect();
        }
        stageSyncTimer120 = window.setTimeout(function () {
          stageSyncTimer120 = 0;
          reportStageRect();
        }, 120);
        stageSyncTimer350 = window.setTimeout(function () {
          stageSyncTimer350 = 0;
          reportStageRect();
        }, 350);
      };

      if (IS_TAURI && typeof Bridge.onSessionScaleFactorChanged === 'function') {
        Bridge.onSessionScaleFactorChanged(function () {
          window.__rcScheduleStageRectSync();
        });
      }

      if (typeof window.ResizeObserver === 'function') {
        var ro = new window.ResizeObserver(reportStageRect);
        ro.observe(dom.stage);
      }

      /* Stage 指针与滚轮输入转发（按实时 watchMode 动态门控，观看模式零注入，T21 U9 / U-M7）
       * 性能 HUD 全程点击穿透，绝不拦截落在其区域的指针/滚轮事件。 */
      function isStageInputTarget(target) {
        if (!target) return false;
        if (dom.stageOverlayEl && !dom.stageOverlayEl.hidden && dom.stageOverlayEl.contains(target)) {
          return false;
        }
        if (state.openPopover || ns.isAnySessionModalOpen(ctx)) return false;
        return true;
      }

      var MOVE_COALESCE_WINDOW_MS = 2;
      var capturedPointerId = null;
      var capturedButtonsMask = 0;
      var moveBatch = {
        pending: false,
        x: 0,
        y: 0,
        stageW: 0,
        stageH: 0,
        rafId: 0,
        timerId: 0,
        lastEmitMs: null
      };

      function cancelPointerMoveSchedule() {
        if (moveBatch.rafId && typeof window.cancelAnimationFrame === 'function') {
          window.cancelAnimationFrame(moveBatch.rafId);
        }
        moveBatch.rafId = 0;
        if (moveBatch.timerId) {
          window.clearTimeout(moveBatch.timerId);
          moveBatch.timerId = 0;
        }
      }

      function emitPointerMovePayload(x, y, stageW, stageH) {
        if (!(stageW > 0 && stageH > 0)) return;
        moveBatch.lastEmitMs = ns.clock.nowMs();
        Bridge.sendInputEvent({
          kind: 'mouse_move',
          x: x,
          y: y,
          stage_w: stageW,
          stage_h: stageH
        }).catch(function () {});
      }

      function flushPointerMoveBatch() {
        cancelPointerMoveSchedule();
        if (!moveBatch.pending) return;
        var x = moveBatch.x;
        var y = moveBatch.y;
        var sw = moveBatch.stageW;
        var sh = moveBatch.stageH;
        moveBatch.pending = false;
        emitPointerMovePayload(x, y, sw, sh);
      }

      function schedulePointerMoveFlush() {
        if (moveBatch.rafId || moveBatch.timerId) return;
        if (typeof window.requestAnimationFrame === 'function') {
          moveBatch.rafId = window.requestAnimationFrame(flushPointerMoveBatch);
        }
        moveBatch.timerId = window.setTimeout(flushPointerMoveBatch, MOVE_COALESCE_WINDOW_MS);
      }

      ctx.fn.flushStagePointerMove = flushPointerMoveBatch;

      function sendStagePointerMoveNow(e) {
        cancelPointerMoveSchedule();
        moveBatch.pending = false;
        var r = getStageRectFast();
        if (!(r.width > 0 && r.height > 0)) return;
        emitPointerMovePayload(e.clientX - r.left, e.clientY - r.top, r.width, r.height);
      }

      function enqueueStagePointerMove(e) {
        var r = getStageRectFast();
        if (!(r.width > 0 && r.height > 0)) return;
        var x = e.clientX - r.left;
        var y = e.clientY - r.top;
        var now = ns.clock.nowMs();
        if (
          !moveBatch.pending &&
          (moveBatch.lastEmitMs === null || now - moveBatch.lastEmitMs >= MOVE_COALESCE_WINDOW_MS)
        ) {
          emitPointerMovePayload(x, y, r.width, r.height);
          return;
        }
        moveBatch.x = x;
        moveBatch.y = y;
        moveBatch.stageW = r.width;
        moveBatch.stageH = r.height;
        moveBatch.pending = true;
        schedulePointerMoveFlush();
      }

      var WHEEL_COALESCE_WINDOW_MS = 6;
      var wheelBatch = {
        dx: 0,
        dy: 0,
        mode: 0,
        active: false,
        rafId: 0,
        timerId: 0,
        lastEmitMs: null
      };

      function emitWheelPayload(dx, dy, mode) {
        if ((!dx && !dy) || !isFinite(dx) || !isFinite(dy)) return;
        wheelBatch.lastEmitMs = ns.clock.nowMs();
        Bridge.sendInputEvent({
          kind: 'mouse_wheel',
          delta_y_px: dy,
          line_height_px: cachedStageLineHeight,
          delta_x_px: dx,
          delta_mode: mode
        }).catch(function () {});
      }

      function cancelWheelSchedule() {
        if (wheelBatch.rafId && typeof window.cancelAnimationFrame === 'function') {
          window.cancelAnimationFrame(wheelBatch.rafId);
        }
        wheelBatch.rafId = 0;
        if (wheelBatch.timerId) {
          window.clearTimeout(wheelBatch.timerId);
          wheelBatch.timerId = 0;
        }
      }

      function flushWheelBatch() {
        cancelWheelSchedule();
        if (!wheelBatch.active) return;
        var dx = wheelBatch.dx;
        var dy = wheelBatch.dy;
        var mode = wheelBatch.mode;
        wheelBatch.dx = 0;
        wheelBatch.dy = 0;
        wheelBatch.active = false;
        emitWheelPayload(dx, dy, mode);
      }

      function scheduleWheelFlush() {
        if (wheelBatch.rafId || wheelBatch.timerId) return;
        if (typeof window.requestAnimationFrame === 'function') {
          wheelBatch.rafId = window.requestAnimationFrame(flushWheelBatch);
        }
        wheelBatch.timerId = window.setTimeout(flushWheelBatch, WHEEL_COALESCE_WINDOW_MS);
      }

      ctx.fn.flushStageWheel = flushWheelBatch;

      function releaseCapturedButtons(pointerIdOpt, sendEvents) {
        if (pointerIdOpt !== null && pointerIdOpt !== undefined && capturedPointerId !== null) {
          if (typeof dom.stage.releasePointerCapture === 'function') {
            try {
              dom.stage.releasePointerCapture(pointerIdOpt);
            } catch (_) {}
          }
        }
        var mask = capturedButtonsMask;
        capturedPointerId = null;
        capturedButtonsMask = 0;
        if (!mask || sendEvents === false || !state.realSessionActive) {
          return Promise.resolve();
        }
        flushWheelBatch();
        flushPointerMoveBatch();
        var promises = [];
        for (var btn = 0; btn <= 4; btn++) {
          if (mask & (1 << btn)) {
            promises.push(
              Bridge.sendInputEvent({
                kind: 'mouse_button',
                button: btn,
                pressed: false
              }).catch(function () {})
            );
          }
        }
        return promises.length > 0 ? Promise.all(promises) : Promise.resolve();
      }

      releasePointerButtonsFn = function (sendEvents) {
        return releaseCapturedButtons(capturedPointerId, sendEvents);
      };

      dom.stage.addEventListener('pointermove', function (e) {
        var isCaptured = capturedPointerId !== null && e.pointerId === capturedPointerId;
        if (!state.realSessionActive || state.watchMode || (!isCaptured && !isStageInputTarget(e.target))) {
          return;
        }
        observeCapsLockState(e);
        enqueueStagePointerMove(e);
      });

      dom.stage.addEventListener('pointerdown', function (e) {
        if (e.button === 2) {
          e.preventDefault();
        }
        if (!state.realSessionActive || state.watchMode || !isStageInputTarget(e.target)) return;
        observeCapsLockState(e);
        if (e.button === 0 || e.button === 1) {
          e.preventDefault();
        }
        if (e.button >= 0 && e.button <= 4) {
          capturedButtonsMask |= 1 << e.button;
        }
        if (typeof dom.stage.setPointerCapture === 'function') {
          try {
            dom.stage.setPointerCapture(e.pointerId);
            capturedPointerId = e.pointerId;
          } catch (_) {
            capturedPointerId = null;
          }
        }
        flushWheelBatch();
        sendStagePointerMoveNow(e);
        Bridge.sendInputEvent({
          kind: 'mouse_button',
          button: e.button,
          pressed: true
        }).catch(function () {});
      });

      dom.stage.addEventListener('pointerup', function (e) {
        var isCaptured = capturedPointerId !== null && e.pointerId === capturedPointerId;
        var btn = e.button;
        var hadTrackedBtn = btn >= 0 && btn <= 4 && (capturedButtonsMask & (1 << btn)) !== 0;
        if (btn >= 0 && btn <= 4) {
          capturedButtonsMask &= ~(1 << btn);
        }
        if (isCaptured && capturedButtonsMask === 0) {
          capturedPointerId = null;
          if (typeof dom.stage.releasePointerCapture === 'function') {
            try {
              dom.stage.releasePointerCapture(e.pointerId);
            } catch (_) {}
          }
        }
        if (!state.realSessionActive) return;
        if (!isCaptured && !hadTrackedBtn && (state.watchMode || !isStageInputTarget(e.target))) {
          return;
        }
        flushWheelBatch();
        sendStagePointerMoveNow(e);
        if (btn >= 0 && btn <= 4) {
          Bridge.sendInputEvent({
            kind: 'mouse_button',
            button: btn,
            pressed: false
          }).catch(function () {});
        }
      });

      dom.stage.addEventListener('pointercancel', function (e) {
        releaseCapturedButtons(e.pointerId);
      });

      dom.stage.addEventListener('lostpointercapture', function () {
        releaseCapturedButtons(null);
      });

      function flushAllStageInputBatches() {
        flushPointerMoveBatch();
        flushWheelBatch();
      }
      dom.stage.addEventListener('pointerleave', flushAllStageInputBatches);
      window.addEventListener('blur', function () {
        releaseActiveInputs(true);
        flushAllStageInputBatches();
        lastSentTapSuspended = false;
      });
      window.addEventListener('focus', function () {
        syncShortcutTapSuspended();
      });

      dom.stage.addEventListener(
        'wheel',
        function (e) {
          if (!state.realSessionActive || state.watchMode || !isStageInputTarget(e.target)) return;
          e.preventDefault();
          var dx = Number(e.deltaX) || 0;
          var dy = Number(e.deltaY) || 0;
          if (!dx && !dy) return;
          var mode = e.deltaMode || 0;
          var now = ns.clock.nowMs();
          if (wheelBatch.active && wheelBatch.mode !== mode) {
            flushWheelBatch();
          }
          if (
            !wheelBatch.active &&
            (wheelBatch.lastEmitMs === null || now - wheelBatch.lastEmitMs >= WHEEL_COALESCE_WINDOW_MS)
          ) {
            emitWheelPayload(dx, dy, mode);
            return;
          }
          wheelBatch.dx += dx;
          wheelBatch.dy += dy;
          wheelBatch.mode = mode;
          wheelBatch.active = true;
          scheduleWheelFlush();
        },
        { passive: false }
      );
    }

    /* 窗口尺寸变化：刷新舞台缓存与浮层定位（§3.6 定位跟随锚点） */
    window.addEventListener('resize', function () {
      ctx.fn.invalidateStageRectCache();
      if (state.openPopover) {
        ctx.fn.place(state.openPopover.el, state.openPopover.anchor, state.openPopover.align);
      }
      if (state.activeSubmenuEl && !state.activeSubmenuEl.hidden && state.submenuAnchorItem) {
        ctx.fn.placeSubmenu(state.submenuAnchorItem, state.activeSubmenuEl);
      }
      if (state.activeNestedEl && !state.activeNestedEl.hidden && state.nestedAnchorItem) {
        var parentEl =
          state.nestedAnchorItem.closest('.sn-popover') ||
          state.activeSubmenuEl ||
          (state.openPopover && state.openPopover.el);
        ctx.fn.placeFloatingMenu(state.nestedAnchorItem, state.activeNestedEl, parentEl);
      }
    });

    ctx.fn.syncPeripheralsUi = syncPeripheralsUi;
    ctx.fn.applyMouseMode = applyMouseMode;
    ctx.fn.applySystemShortcuts = applySystemShortcuts;
    ctx.fn.openShortcutsModal = openShortcutsModal;
    ctx.fn.closeShortcutsModal = closeShortcutsModal;
    ctx.fn.sendKeyCombo = sendKeyCombo;
    ctx.fn.releaseForwardedKeys = releaseForwardedKeys;
    ctx.fn.releaseActiveInputs = releaseActiveInputs;
    ctx.fn.seedCapsLockState = seedCapsLockState;
    ctx.fn.syncShortcutTapSuspended = syncShortcutTapSuspended;
  }

  ns.initInput = initInput;
})();
