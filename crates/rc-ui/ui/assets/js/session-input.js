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

    /* ── 外设：鼠标模式 & 光标可见性（WindowServer CSS/DOM 硬件光标层）& 系统快捷键 ── */
    var MAX_CURSOR_CACHE_ENTRIES = 64;
    var cursorShapeCache = new Map();
    var preloadingCursorKeys = new Set();
    var cursorCacheEpoch = 0;
    var cursorRefreshRaf = 0;
    var cursorRefreshSeq = 0;
    var lastAppliedStageCursorRaw = '';
    var lastAppliedStageCursorReadback = '';
    var needsFirstPointerMoveCursorRefresh = false;
    var seenFirstCursorBitmap = false;
    var wasActiveCtrl = false;

    function applyStageCursor(val) {
      if (!dom.stage || !dom.stage.style) return;
      dom.stage.style.cursor = val;
      lastAppliedStageCursorRaw = val;
      lastAppliedStageCursorReadback = dom.stage.style.cursor || '';
    }

    function isStageCursorApplied(target) {
      if (!dom.stage || !dom.stage.style) return false;
      var cur = dom.stage.style.cursor || '';
      if (cur === target) return true;
      return (
        target !== '' &&
        lastAppliedStageCursorRaw === target &&
        cur === lastAppliedStageCursorReadback
      );
    }

    function cancelCursorRefreshRaf() {
      cursorRefreshSeq += 1;
      if (cursorRefreshRaf && typeof window.cancelAnimationFrame === 'function') {
        window.cancelAnimationFrame(cursorRefreshRaf);
      }
      cursorRefreshRaf = 0;
    }

    function storeCachedCursorShape(key, cssVal) {
      if (cursorShapeCache.has(key)) {
        cursorShapeCache.delete(key);
      }
      while (cursorShapeCache.size >= MAX_CURSOR_CACHE_ENTRIES) {
        var oldest = cursorShapeCache.keys().next().value;
        if (oldest === undefined) break;
        cursorShapeCache.delete(oldest);
      }
      cursorShapeCache.set(key, cssVal);
    }

    function decodeBase64Bytes(b64) {
      if (typeof atob !== 'function') return null;
      try {
        var bin = atob(b64);
        var out = new Uint8ClampedArray(bin.length);
        for (var i = 0; i < bin.length; i++) {
          out[i] = bin.charCodeAt(i);
        }
        return out;
      } catch (_err) {
        return null;
      }
    }

    function cursorCacheKey(cs) {
      var scalePct = Math.round(Number(cs && cs.scalePct) || 0);
      return String(cs.shapeId) + ':' + String(scalePct);
    }

    function cacheCursorShapeIfReady(cs) {
      if (!cs || !cs.hasCustomShape || !cs.shapeId) return;
      var key = cursorCacheKey(cs);
      if (cursorShapeCache.has(key)) {
        storeCachedCursorShape(key, cursorShapeCache.get(key));
        return;
      }
      if (preloadingCursorKeys.has(key)) return;
      if (typeof cs.rgbaB64 !== 'string' || !cs.rgbaB64 || !(cs.width > 0) || !(cs.height > 0)) {
        return;
      }
      var w = Math.round(Number(cs.width));
      var h = Math.round(Number(cs.height));
      if (!(w > 0 && h > 0 && w <= 512 && h <= 512)) return;
      var bytes = decodeBase64Bytes(cs.rgbaB64);
      if (!bytes || bytes.length !== w * h * 4) return;
      var maxAlpha = 0;
      for (var p = 3; p < bytes.length; p += 4) {
        if (bytes[p] > maxAlpha) {
          maxAlpha = bytes[p];
          break;
        }
      }
      if (maxAlpha === 0) return;

      var srcCanvas = document.createElement('canvas');
      srcCanvas.width = w;
      srcCanvas.height = h;
      var srcCtx = typeof srcCanvas.getContext === 'function' ? srcCanvas.getContext('2d') : null;
      if (!srcCtx || typeof srcCtx.createImageData !== 'function') return;
      var imgData = srcCtx.createImageData(w, h);
      if (!imgData || !imgData.data) return;
      if (typeof imgData.data.set === 'function') {
        imgData.data.set(bytes);
      } else {
        for (var i = 0; i < bytes.length; i++) imgData.data[i] = bytes[i];
      }
      srcCtx.putImageData(imgData, 0, 0);

      var scalePct = Math.round(Number(cs.scalePct) || 0);
      var outW = w;
      var outH = h;
      var useRetina2x = false;
      if (scalePct >= 50 && scalePct <= 800) {
        var scale = scalePct / 100;
        outW = Math.max(1, Math.round(w / scale));
        outH = Math.max(1, Math.round(h / scale));
        // WebKit `-webkit-image-set` 要求 2x 位图严格为 1x 的精确 2 倍且 <= 128px 上限
        useRetina2x = scalePct === 200 && w % 2 === 0 && h % 2 === 0 && w <= 128 && h <= 128;
      } else if (w > 36 || h > 36) {
        // 兼容未升级的旧被控端（未携带 scale_pct / scale_pct == 0）：沿用原 >36px 启发式
        outW = Math.max(1, Math.round(w / 2));
        outH = Math.max(1, Math.round(h / 2));
      }

      var outCanvas = srcCanvas;
      if (outW !== w || outH !== h) {
        outCanvas = document.createElement('canvas');
        outCanvas.width = outW;
        outCanvas.height = outH;
        var outCtx = typeof outCanvas.getContext === 'function' ? outCanvas.getContext('2d') : null;
        if (!outCtx || typeof outCtx.drawImage !== 'function') return;
        outCtx.drawImage(srcCanvas, 0, 0, outW, outH);
      }

      var chx = Math.max(0, Math.min(outW - 1, Math.round((Number(cs.hotspotX) || 0) * (outW / w))));
      var chy = Math.max(0, Math.min(outH - 1, Math.round((Number(cs.hotspotY) || 0) * (outH / h))));
      var dataUrl1x = typeof outCanvas.toDataURL === 'function' ? outCanvas.toDataURL('image/png') : '';
      if (typeof dataUrl1x !== 'string' || dataUrl1x.indexOf('data:image/') !== 0) return;

      var dataUrl2x = '';
      if (useRetina2x) {
        dataUrl2x = typeof srcCanvas.toDataURL === 'function' ? srcCanvas.toDataURL('image/png') : '';
        if (typeof dataUrl2x !== 'string' || dataUrl2x.indexOf('data:image/') !== 0) {
          useRetina2x = false;
        }
      }

      var cssVal = useRetina2x
        ? '-webkit-image-set(url("' +
          dataUrl1x +
          '") 1x, url("' +
          dataUrl2x +
          '") 2x) ' +
          chx +
          ' ' +
          chy +
          ', url("' +
          dataUrl1x +
          '") ' +
          chx +
          ' ' +
          chy +
          ', auto'
        : 'url("' + dataUrl1x + '") ' + chx + ' ' + chy + ', auto';

      if (typeof Image === 'function') {
        var epoch = cursorCacheEpoch;
        preloadingCursorKeys.add(key);
        var urlsToLoad = useRetina2x ? [dataUrl1x, dataUrl2x] : [dataUrl1x];
        var remaining = urlsToLoad.length;
        var failed = false;
        urlsToLoad.forEach(function (srcUrl) {
          var img = new Image();
          img.onload = function () {
            if (failed || epoch !== cursorCacheEpoch) return;
            if (!(img.naturalWidth > 0)) {
              failed = true;
              preloadingCursorKeys.delete(key);
              return;
            }
            remaining -= 1;
            if (remaining === 0) {
              preloadingCursorKeys.delete(key);
              storeCachedCursorShape(key, cssVal);
              if (!seenFirstCursorBitmap) {
                seenFirstCursorBitmap = true;
                needsFirstPointerMoveCursorRefresh = true;
              }
              syncCursorVisibility(true);
            }
          };
          img.onerror = function () {
            if (failed || epoch !== cursorCacheEpoch) return;
            failed = true;
            preloadingCursorKeys.delete(key);
          };
          img.src = srcUrl;
        });
      } else {
        storeCachedCursorShape(key, cssVal);
        if (!seenFirstCursorBitmap) {
          seenFirstCursorBitmap = true;
          needsFirstPointerMoveCursorRefresh = true;
        }
      }
    }

    function clearCursorShapeCache() {
      cursorCacheEpoch += 1;
      cursorShapeCache.clear();
      preloadingCursorKeys.clear();
      lastAppliedStageCursorRaw = '';
      lastAppliedStageCursorReadback = '';
      seenFirstCursorBitmap = false;
      needsFirstPointerMoveCursorRefresh = false;
      wasActiveCtrl = false;
      cancelCursorRefreshRaf();
    }

    function syncCursorVisibility(forceRefresh) {
      var mm = peripheralsState.mouseMode || 'smart';
      var activeCtrl = Boolean(
        state.realSessionActive && state.sessionLifecycleState === 'active' && !state.watchMode
      );
      if (activeCtrl && !wasActiveCtrl) {
        wasActiveCtrl = true;
        needsFirstPointerMoveCursorRefresh = true;
      } else if (!activeCtrl) {
        wasActiveCtrl = false;
      }
      var cs = state.cursorShapeState || { visible: true, hasCustomShape: false, shapeId: 0 };
      var remoteCursor = mm === 'remote';
      var hideDom = false;
      var stageCursor = '';
      if (remoteCursor) {
        hideDom = true;
      } else if (mm === 'smart' && activeCtrl) {
        if (cs.visible !== false && cs.hasCustomShape && cs.shapeId) {
          var cachedCss = cursorShapeCache.get(cursorCacheKey(cs));
          if (cachedCss) {
            stageCursor = cachedCss;
          }
        }
      }
      if (dom.stage && dom.stage.style) {
        var alreadyApplied = isStageCursorApplied(stageCursor);
        if (forceRefresh === true && stageCursor && alreadyApplied) {
          cancelCursorRefreshRaf();
          var expectedSeq = cursorRefreshSeq;
          var targetCursor = stageCursor;
          if (typeof window.requestAnimationFrame === 'function') {
            applyStageCursor('default');
            cursorRefreshRaf = window.requestAnimationFrame(function () {
              cursorRefreshRaf = 0;
              if (cursorRefreshSeq !== expectedSeq) return;
              cursorRefreshRaf = window.requestAnimationFrame(function () {
                cursorRefreshRaf = 0;
                if (cursorRefreshSeq !== expectedSeq) return;
                applyStageCursor(targetCursor);
              });
            });
          } else {
            applyStageCursor('');
            applyStageCursor(targetCursor);
          }
        } else if (forceRefresh === true || !alreadyApplied) {
          cancelCursorRefreshRaf();
          applyStageCursor(stageCursor);
        }
      }
      dom.stage.classList.toggle('is-remote-cursor', remoteCursor);
      dom.stage.classList.toggle('is-cursor-hidden', hideDom);
      dom.stage.classList.toggle('is-smart-cursor', mm === 'smart');
      dom.stage.classList.toggle('is-local-cursor', mm === 'local');
    }

    function handleStageFirstHoverCursorRefresh() {
      if (!needsFirstPointerMoveCursorRefresh) return;
      needsFirstPointerMoveCursorRefresh = false;
      syncCursorVisibility(true);
    }

    if (dom.stage && typeof dom.stage.addEventListener === 'function') {
      dom.stage.addEventListener('pointerenter', function () {
        needsFirstPointerMoveCursorRefresh = false;
        syncCursorVisibility(true);
      });
      dom.stage.addEventListener('pointermove', handleStageFirstHoverCursorRefresh);
      dom.stage.addEventListener('mouseover', handleStageFirstHoverCursorRefresh);
    }
    if (typeof window.addEventListener === 'function') {
      window.addEventListener('focus', function () {
        syncCursorVisibility(true);
      });
    }

    function onCursorShapeState(cs) {
      cacheCursorShapeIfReady(cs);
      syncCursorVisibility();
    }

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
      syncCursorVisibility();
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
    }

    function closeShortcutsModal() {
      if (dom.shortcutsModalBackdrop) dom.shortcutsModalBackdrop.hidden = true;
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
      function sendKey(code, pressed) {
        Bridge.sendInputEvent({
          kind: 'key',
          code: code,
          pressed: pressed,
          ctrl: flags.ctrl,
          shift: flags.shift,
          alt: flags.alt,
          meta: flags.meta
        }).catch(function () {});
      }
      mods.forEach(function (mc) {
        setFlag(mc, true);
        sendKey(mc, true);
      });
      sendKey(keyCode, true);
      sendKey(keyCode, false);
      for (var i = mods.length - 1; i >= 0; i--) {
        setFlag(mods[i], false);
        sendKey(mods[i], false);
      }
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

    /* ── 快捷键（§7.3）────────────────────────────────────────── */
    var swallowEscapeKeyup = false;
    var swallowNextScreenKeyup = false;

    document.addEventListener('keydown', function (e) {
      var target = e.target;
      var typing =
        target &&
        (target.tagName === 'INPUT' ||
          target.tagName === 'SELECT' ||
          target.tagName === 'TEXTAREA' ||
          target.isContentEditable);

      if (e.key === 'Escape') {
        if (dom.privacyPreviewOverlay && !dom.privacyPreviewOverlay.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          ctx.fn.closePrivacyPreview();
          return;
        }
        if (dom.privacyModalBackdrop && !dom.privacyModalBackdrop.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          ctx.fn.closePrivacyModal();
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
          return;
        }
        if (dom.remoteUpdateModalBackdrop && !dom.remoteUpdateModalBackdrop.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          ctx.fn.closeRemoteUpdateModal();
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
        e.preventDefault();
        ctx.fn.flushStagePointerMove();
        ctx.fn.flushStageWheel();
        Bridge.sendInputEvent({
          kind: 'key',
          code: e.code || '',
          pressed: true,
          ctrl: e.ctrlKey,
          shift: e.shiftKey,
          alt: e.altKey,
          meta: e.metaKey
        }).catch(function () {});
      }
    });

    if (IS_TAURI) {
      document.addEventListener('keyup', function (e) {
        if (e.key === 'Escape' && swallowEscapeKeyup) {
          swallowEscapeKeyup = false;
          e.preventDefault();
          return;
        }
        if (swallowNextScreenKeyup && (e.code === 'KeyN' || e.key === 'n' || e.key === 'N')) {
          swallowNextScreenKeyup = false;
          e.preventDefault();
          return;
        }
        if (
          !state.realSessionActive ||
          state.watchMode ||
          state.openPopover ||
          ns.isAnySessionModalOpen(ctx)
        ) {
          return;
        }
        var target = e.target;
        var typing =
          target &&
          (target.tagName === 'INPUT' ||
            target.tagName === 'SELECT' ||
            target.tagName === 'TEXTAREA' ||
            target.isContentEditable);
        if (typing) return;
        e.preventDefault();
        ctx.fn.flushStagePointerMove();
        ctx.fn.flushStageWheel();
        Bridge.sendInputEvent({
          kind: 'key',
          code: e.code || '',
          pressed: false,
          ctrl: e.ctrlKey,
          shift: e.shiftKey,
          alt: e.altKey,
          meta: e.metaKey
        }).catch(function () {});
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

      window.__rcScheduleStageRectSync = function () {
        if (typeof window.requestAnimationFrame === 'function') {
          window.requestAnimationFrame(reportStageRect);
        } else {
          reportStageRect();
        }
        window.setTimeout(reportStageRect, 120);
        window.setTimeout(reportStageRect, 350);
      };

      if (typeof window.ResizeObserver === 'function') {
        var ro = new window.ResizeObserver(reportStageRect);
        ro.observe(dom.stage);
      }

      /* Stage 指针与滚轮输入转发（按实时 watchMode 动态门控，观看模式零注入，T21 U9 / U-M7） */
      function isStageInputTarget(target) {
        if (!target) return false;
        if (dom.hudWrap && dom.hudWrap.contains(target)) return false;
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

      function releaseCapturedButtons(pointerIdOpt) {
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
        if (!mask || !state.realSessionActive) return;
        flushWheelBatch();
        flushPointerMoveBatch();
        for (var btn = 0; btn <= 4; btn++) {
          if (mask & (1 << btn)) {
            Bridge.sendInputEvent({
              kind: 'mouse_button',
              button: btn,
              pressed: false
            }).catch(function () {});
          }
        }
      }

      dom.stage.addEventListener('pointermove', function (e) {
        var isCaptured = capturedPointerId !== null && e.pointerId === capturedPointerId;
        if (!state.realSessionActive || state.watchMode || (!isCaptured && !isStageInputTarget(e.target))) {
          return;
        }
        enqueueStagePointerMove(e);
      });

      dom.stage.addEventListener('pointerdown', function (e) {
        if (e.button === 2) {
          e.preventDefault();
        }
        if (!state.realSessionActive || state.watchMode || !isStageInputTarget(e.target)) return;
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
        releaseCapturedButtons(capturedPointerId);
        flushAllStageInputBatches();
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

    ctx.fn.onCursorShapeState = onCursorShapeState;
    ctx.fn.clearCursorShapeCache = clearCursorShapeCache;
    ctx.fn.syncCursorVisibility = syncCursorVisibility;
    ctx.fn.syncPeripheralsUi = syncPeripheralsUi;
    ctx.fn.applyMouseMode = applyMouseMode;
    ctx.fn.applySystemShortcuts = applySystemShortcuts;
    ctx.fn.openShortcutsModal = openShortcutsModal;
    ctx.fn.closeShortcutsModal = closeShortcutsModal;
    ctx.fn.sendKeyCombo = sendKeyCombo;
  }

  ns.initInput = initInput;
})();
