/* session-menus.js —— 浮层定位与开合、S3 控制中心/子菜单/三级菜单、工具窗口、全屏与退窗 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  function initMenus(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var ErrorDisplay = ctx.ErrorDisplay;
    var toast = ns.toast;

    /* ════════════════════════════════════════════════════════════
     * 浮层管理（§7.4：点锚点开合、点外部关闭、同时只允许一个）
     * ════════════════════════════════════════════════════════════ */
    function setArrow(el, anchor) {
      if (!el.classList.contains('sn-security') && !el.classList.contains('sn-net-popover')) return;
      var pr = el.getBoundingClientRect();
      var ar = anchor.getBoundingClientRect();
      var x = Math.round(ar.left + ar.width / 2 - pr.left);
      var lo = 16;
      var hi = Math.max(lo, pr.width - 16);
      el.style.setProperty('--sn-arrow-x', Math.max(lo, Math.min(hi, x)) + 'px');
    }

    /* §3.6：距锚点垂直 8px；S2 水平居中于锚点，S3 右缘对齐锚点右缘。
     * 边界 = 会话窗口（Tauri 内窗口即视口；浏览器预览时窗口居中，不能溢出窗口）。 */
    function place(el, anchor, align) {
      var r = anchor.getBoundingClientRect();
      var w = el.offsetWidth;
      var h = el.offsetHeight;
      var bounds = dom.win.getBoundingClientRect();
      var gap = 8;
      var margin = 8;
      var loX = bounds.left + margin;
      var hiX = bounds.right - w - margin;
      var loY = bounds.top + margin;
      var hiY = bounds.bottom - h - margin;

      var left;
      if (align === 'center') {
        left = r.left + r.width / 2 - w / 2;
      } else if (align === 'left') {
        left = r.left;
      } else {
        left = r.right - w;
      }
      left = Math.max(loX, Math.min(left, Math.max(loX, hiX)));

      var top = r.bottom + gap;
      var above = false;
      if (top > hiY && r.top - gap - h >= loY) {
        top = r.top - gap - h; /* 文档未定义翻面；空间不足时的镜像兜底 */
        above = true;
      }
      top = Math.max(loY, Math.min(top, Math.max(loY, hiY)));

      el.style.left = Math.round(left) + 'px';
      el.style.top = Math.round(top) + 'px';
      el.classList.toggle('is-above', above);
      setArrow(el, anchor);
    }

    /* ── S3 二/三级子菜单管理 ──────────────────────────────────── */
    function cancelNestedClose() {
      if (state.nestedCloseTimer !== null) {
        window.clearTimeout(state.nestedCloseTimer);
        state.nestedCloseTimer = null;
      }
    }

    function closeNestedMenu() {
      cancelNestedClose();
      if (state.activeNestedEl) {
        state.activeNestedEl.hidden = true;
        state.activeNestedEl = null;
      }
      if (dom.screenMoreEl) dom.screenMoreEl.hidden = true;
      if (dom.privacyModeMenuEl) dom.privacyModeMenuEl.hidden = true;
      if (dom.mouseModeMenuEl) dom.mouseModeMenuEl.hidden = true;
      if (state.nestedAnchorItem) {
        state.nestedAnchorItem.classList.remove('is-open');
        state.nestedAnchorItem.setAttribute('aria-expanded', 'false');
      }
      state.nestedAnchorItem = null;
    }

    function scheduleNestedClose() {
      if (!state.activeNestedEl || state.activeNestedEl.hidden) return;
      cancelNestedClose();
      state.nestedCloseTimer = window.setTimeout(function () {
        state.nestedCloseTimer = null;
        closeNestedMenu();
      }, 180);
    }

    function closeSubmenu() {
      closeNestedMenu();
      if (state.activeSubmenuEl) {
        state.activeSubmenuEl.hidden = true;
        state.activeSubmenuEl = null;
      }
      if (dom.screenEl) dom.screenEl.hidden = true;
      if (dom.qualityEl) dom.qualityEl.hidden = true;
      if (dom.windowEl) dom.windowEl.hidden = true;
      if (dom.soundEl) dom.soundEl.hidden = true;
      if (dom.securitySubEl) dom.securitySubEl.hidden = true;
      if (dom.peripheralsEl) dom.peripheralsEl.hidden = true;
      if (dom.toolsEl) dom.toolsEl.hidden = true;
      if (dom.moreEl) dom.moreEl.hidden = true;
      if (state.submenuAnchorItem) {
        state.submenuAnchorItem.classList.remove('is-open');
        state.submenuAnchorItem.setAttribute('aria-expanded', 'false');
      }
      state.submenuAnchorItem = null;
    }

    function closePopover() {
      if (!state.openPopover) return;
      if (
        state.openPopover.el === dom.securityEl &&
        typeof ctx.fn.clearDesktopUnlockInput === 'function'
      ) {
        ctx.fn.clearDesktopUnlockInput();
      }
      state.openPopover.el.hidden = true;
      if (state.openPopover.anchor && state.openPopover.anchor.setAttribute) {
        state.openPopover.anchor.setAttribute('aria-expanded', 'false');
      }
      closeSubmenu();
      state.openPopover = null;
      if (typeof ctx.fn.syncShortcutTapSuspended === 'function') {
        ctx.fn.syncShortcutTapSuspended();
      }
      if (typeof ctx.fn.syncDesktopUnlockUi === 'function') {
        ctx.fn.syncDesktopUnlockUi();
      }
    }

    function openPopover(el, anchor, align) {
      if (state.openPopover && state.openPopover.el === el) {
        closePopover();
        return;
      }
      if (typeof ctx.fn.releaseActiveInputs === 'function') {
        ctx.fn.releaseActiveInputs(true);
      }
      closePopover();
      el.hidden = false;
      state.openPopover = { el: el, anchor: anchor, align: align };
      if (el === dom.securityEl && typeof ctx.fn.onSecurityPopoverOpened === 'function') {
        ctx.fn.onSecurityPopoverOpened();
      } else if (typeof ctx.fn.syncDesktopUnlockUi === 'function') {
        ctx.fn.syncDesktopUnlockUi();
      }
      place(el, anchor, align);
      if (anchor && anchor.setAttribute) {
        anchor.setAttribute('aria-expanded', 'true');
      }
      if (typeof ctx.fn.syncShortcutTapSuspended === 'function') {
        ctx.fn.syncShortcutTapSuspended();
      }
    }

    function onOutsidePointer(e) {
      if (!state.openPopover) return;
      if (state.openPopover.el.contains(e.target)) return;
      if (state.openPopover.anchor && state.openPopover.anchor.contains(e.target)) return;
      if (
        state.activeSubmenuEl &&
        !state.activeSubmenuEl.hidden &&
        state.activeSubmenuEl.contains(e.target)
      ) {
        return;
      }
      if (
        state.activeNestedEl &&
        !state.activeNestedEl.hidden &&
        state.activeNestedEl.contains(e.target)
      ) {
        return;
      }
      closePopover();
    }

    document.addEventListener('pointerdown', onOutsidePointer, true);

    /* 子菜单贴父菜单侧边展开（§4 NativeMenu，支持二/三级菜单） */
    function placeFloatingMenu(item, subEl, parentEl) {
      var hostEl = parentEl || dom.menuEl;
      if (!item || !subEl || !hostEl) return;
      var parentRect = hostEl.getBoundingClientRect();
      var itemRect = item.getBoundingClientRect();
      var bounds = dom.win.getBoundingClientRect();
      var w = subEl.offsetWidth;
      var h = subEl.offsetHeight;
      var margin = 8;

      var left = parentRect.right - 2;
      if (left + w > bounds.right - margin) left = parentRect.left - w + 2;
      left = Math.max(bounds.left + margin, left);
      var top = Math.max(bounds.top + margin, Math.min(itemRect.top, bounds.bottom - h - margin));

      subEl.style.left = Math.round(left) + 'px';
      subEl.style.top = Math.round(top) + 'px';
    }

    function placeSubmenu(item, subEl) {
      placeFloatingMenu(item, subEl, dom.menuEl);
    }

    function openNestedMenu(item, targetNested) {
      var nestEl = targetNested || dom.screenMoreEl;
      if (!nestEl || !item) return;
      var parentEl =
        item.closest('.sn-popover') ||
        state.activeSubmenuEl ||
        (state.openPopover && state.openPopover.el);
      if (state.nestedAnchorItem === item && state.activeNestedEl === nestEl && !nestEl.hidden) {
        placeFloatingMenu(item, nestEl, parentEl);
        return;
      }
      closeNestedMenu();
      state.nestedAnchorItem = item;
      state.activeNestedEl = nestEl;
      nestEl.hidden = false;
      item.classList.add('is-open');
      item.setAttribute('aria-expanded', 'true');
      placeFloatingMenu(item, nestEl, parentEl);
    }

    function openSubmenu(item, targetSubmenu) {
      var subEl = targetSubmenu || dom.qualityEl;
      if (!subEl) return;
      if (state.submenuAnchorItem === item && state.activeSubmenuEl === subEl && !subEl.hidden) {
        placeSubmenu(item, subEl);
        return;
      }
      closeSubmenu();
      state.submenuAnchorItem = item;
      state.activeSubmenuEl = subEl;
      subEl.hidden = false;
      item.classList.add('is-open');
      item.setAttribute('aria-expanded', 'true');
      placeSubmenu(item, subEl);
    }

    /* ── 全屏（§6 S3：使用 Tauri 原生 NSWindow 全屏，保留 sibling CAMetalLayer） ── */
    function syncFullscreenLabels() {
      var isFs = Boolean(state.nativeFullscreen || dom.win.classList.contains('is-fullscreen'));
      var text = isFs ? '退出全屏幕' : '进入全屏幕';
      var labels = document.querySelectorAll('.sn-fullscreen-label');
      Array.prototype.forEach.call(labels, function (el) {
        el.textContent = text;
      });
    }

    function applyNativeFullscreenState(isFs) {
      state.nativeFullscreen = Boolean(isFs);
      dom.win.classList.toggle('is-fullscreen', state.nativeFullscreen);
      syncFullscreenLabels();
      if (typeof window.__rcScheduleStageRectSync === 'function') {
        window.__rcScheduleStageRectSync();
      }
    }

    if (IS_TAURI) {
      if (typeof Bridge.isSessionFullscreen === 'function') {
        Bridge.isSessionFullscreen()
          .then(applyNativeFullscreenState)
          .catch(function () {});
      }
      if (typeof Bridge.onSessionFullscreenChanged === 'function') {
        Bridge.onSessionFullscreenChanged(function (payload) {
          applyNativeFullscreenState(Boolean(payload && payload.fullscreen));
        });
      }
    }

    function enterFallback() {
      dom.win.classList.add('is-fullscreen');
      syncFullscreenLabels();
    }

    function exitFallback() {
      dom.win.classList.remove('is-fullscreen');
      syncFullscreenLabels();
    }

    function toggleFullscreen() {
      if (IS_TAURI && typeof Bridge.toggleSessionFullscreen === 'function') {
        Bridge.toggleSessionFullscreen()
          .then(applyNativeFullscreenState)
          .catch(function (err) {
            toast('切换全屏失败：' + String(err || '未知错误'));
          });
        return;
      }
      if (dom.win.classList.contains('is-fullscreen')) {
        exitFallback();
      } else {
        enterFallback();
      }
    }

    /* ── 退出远控（§6 S3：断开并销毁 S1 窗口回到主窗口 P1）────────── */
    function cancelSessionSwitchTimer() {
      if (state.sessionSwitchTimer) {
        window.clearTimeout(state.sessionSwitchTimer);
        state.sessionSwitchTimer = 0;
      }
    }

    function closeSessionWindow(lockRemote) {
      state.sessionSwitchingPending = false;
      state.sessionSwitchAttempts = 0;
      cancelSessionSwitchTimer();
      var inTauri = !!(window.__TAURI_INTERNALS__ || window.__TAURI__);
      if (IS_TAURI && typeof Bridge.closeSessionWindow === 'function') {
        Bridge.closeSessionWindow(lockRemote).catch(function () {
          try {
            window.close();
          } catch (err) {
            /* 忽略 */
          }
        });
        return;
      }
      try {
        window.close();
      } catch (err) {
        /* 忽略：落到下方的回主窗口兜底 */
      }
      if (inTauri) return;

      /* 浏览器预览兜底：窗口没被关闭时跳到主窗口页 */
      window.setTimeout(function () {
        if (!window.closed) window.location.assign('index.html');
      }, 80);
    }

    function exitSession() {
      closePopover();
      closeSessionWindow(Boolean(dom.secLock && dom.secLock.checked));
    }

    /* ── 顶部栏按钮与控制中心主菜单事件接线 ────────────────────── */
    if (dom.shieldBtn) {
      dom.shieldBtn.addEventListener('click', function (e) {
        e.preventDefault();
        openPopover(dom.securityEl, dom.shieldBtn, 'center');
      });
    }

    if (dom.windowFullscreenBtn) {
      dom.windowFullscreenBtn.addEventListener('click', function (e) {
        e.preventDefault();
        closePopover();
        toggleFullscreen();
      });
    }

    if (dom.screenMoreEl) {
      dom.screenMoreEl.addEventListener('pointerenter', cancelNestedClose);
    }

    if (dom.ctrlBtn) {
      dom.ctrlBtn.addEventListener('click', function (e) {
        e.preventDefault();
        openPopover(dom.menuEl, dom.ctrlBtn, 'right');
      });
    }

    if (dom.menuEl) {
      var items = Array.prototype.slice.call(dom.menuEl.querySelectorAll('.sn-menu__item'));
      var submenuMap = {
        screen: dom.screenEl,
        quality: dom.qualityEl,
        window: dom.windowEl,
        sound: dom.soundEl,
        security: dom.securitySubEl,
        peripherals: dom.peripheralsEl,
        tools: dom.toolsEl,
        more: dom.moreEl
      };

      items.forEach(function (item) {
        var subKind = item.getAttribute('data-submenu');
        if (subKind && submenuMap[subKind]) {
          var subTarget = submenuMap[subKind];
          item.addEventListener('pointerenter', function () {
            openSubmenu(item, subTarget);
          });
          item.addEventListener('focus', function () {
            openSubmenu(item, subTarget);
          });
          item.addEventListener('click', function (e) {
            e.preventDefault();
            openSubmenu(item, subTarget);
          });
          return;
        }

        item.addEventListener('pointerenter', closeSubmenu);
        item.addEventListener('click', function (e) {
          e.preventDefault();
          var action = item.getAttribute('data-action');
          if (action === 'clipboard') {
            var prevClipboard = state.clipboardEnabled;
            var nextClipboard = !prevClipboard;
            state.clipboardEnabled = nextClipboard;
            ctx.fn.syncClipboardMenuUi();
            closePopover();
            if (IS_TAURI) {
              Bridge.sessionCommand({
                type: 'set_clipboard_enabled',
                enabled: nextClipboard
              })
                .then(function () {
                  toast(nextClipboard ? '已开启剪贴板同步' : '已关闭剪贴板同步');
                })
                .catch(function (err) {
                  state.clipboardEnabled = prevClipboard;
                  ctx.fn.syncClipboardMenuUi();
                  toast('切换剪贴板同步失败：' + String(err || '未知错误'));
                });
            } else {
              toast(nextClipboard ? '已开启剪贴板同步' : '已关闭剪贴板同步');
            }
            return;
          }
          if (action === 'fullscreen') {
            closePopover();
            toggleFullscreen();
            return;
          }
          if (action === 'exit') {
            exitSession();
            return;
          }
          if (action === 'next-screen') {
            closePopover();
            ctx.fn.switchToNextDisplay();
          }
        });
      });
    }

    if (dom.toolsEl) {
      var toolBtns = Array.prototype.slice.call(dom.toolsEl.querySelectorAll('[data-tool]'));
      toolBtns.forEach(function (btn) {
        btn.addEventListener('click', function (e) {
          e.preventDefault();
          var kind = btn.getAttribute('data-tool');
          var tp = state.toolPermissions;
          if (kind === 'app-windows') {
            if (state.watchMode) {
              toast('观看模式为只读，请先切换为完整控制模式');
              return;
            }
            closePopover();
            if (IS_TAURI) {
              var openViaCmd =
                typeof Bridge.openToolWindow === 'function'
                  ? Bridge.openToolWindow('app-windows')
                  : Promise.reject(new Error('no openToolWindow'));
              openViaCmd.catch(function () {
                if (typeof Bridge.emitToMain === 'function') {
                  var currentSid =
                    typeof Bridge.getWindowSessionId === 'function'
                      ? Bridge.getWindowSessionId() || null
                      : null;
                  Bridge.emitToMain('window-mode://open-picker-request', {
                    source: 'session',
                    sessionId: currentSid
                  })
                    .then(function () {
                      toast('已在主窗口打开应用窗口选择器');
                    })
                    .catch(function (err) {
                      toast('打开应用窗口选择器失败：' + String(err || '未知错误'));
                    });
                } else {
                  toast('打开应用窗口选择器失败');
                }
              });
              return;
            }
            toast('已在主窗口打开应用窗口选择器');
            return;
          }
          if (kind === 'transfer' && tp.allowFileTransfer === false) {
            toast('被控端已禁止本次远程协助使用文件传输');
            return;
          }
          if (kind === 'terminal' && tp.allowTerminal === false) {
            toast('远程终端仅限本人账号使用');
            return;
          }
          if (kind === 'portmap' && tp.allowPortMap === false) {
            toast('端口映射仅限本人账号使用');
            return;
          }
          closePopover();
          if (IS_TAURI && typeof Bridge.openToolWindow === 'function') {
            Bridge.openToolWindow(kind).catch(function (err) {
              var msg = ErrorDisplay
                ? ErrorDisplay.formatSummary(err, String(err || '未知错误'))
                : String(err || '未知错误');
              toast('打开工具窗口失败：' + msg);
            });
            return;
          }
          if (kind === 'transfer' || kind === 'terminal' || kind === 'portmap') {
            window.open(kind + '.html', '_blank', 'noopener');
          }
        });
      });
    }

    ctx.fn.setArrow = setArrow;
    ctx.fn.place = place;
    ctx.fn.closePopover = closePopover;
    ctx.fn.openPopover = openPopover;
    ctx.fn.cancelNestedClose = cancelNestedClose;
    ctx.fn.closeNestedMenu = closeNestedMenu;
    ctx.fn.scheduleNestedClose = scheduleNestedClose;
    ctx.fn.closeSubmenu = closeSubmenu;
    ctx.fn.placeFloatingMenu = placeFloatingMenu;
    ctx.fn.placeSubmenu = placeSubmenu;
    ctx.fn.openNestedMenu = openNestedMenu;
    ctx.fn.openSubmenu = openSubmenu;
    ctx.fn.syncFullscreenLabels = syncFullscreenLabels;
    ctx.fn.applyNativeFullscreenState = applyNativeFullscreenState;
    ctx.fn.toggleFullscreen = toggleFullscreen;
    ctx.fn.cancelSessionSwitchTimer = cancelSessionSwitchTimer;
    ctx.fn.closeSessionWindow = closeSessionWindow;
    ctx.fn.exitSession = exitSession;
  }

  function applyPreview(ctx) {
    /* ── 独立预览（?preview=s2|s3|s3-quality|s4）─────────────────
     * 浮层默认收起；带参数时自动打开对应浮层，便于 file:// 逐屏验收。
     * 不属于产品交互。 */
    var preview = ctx.state.params.get('preview') || '';
    if (preview === 's2') {
      ctx.fn.openPopover(ctx.dom.securityEl, ctx.dom.shieldBtn, 'center');
    } else if (preview === 's3' || preview === 's3-quality') {
      ctx.fn.openPopover(ctx.dom.menuEl, ctx.dom.ctrlBtn, 'right');
      if (preview === 's3-quality' && ctx.dom.qualityItem) {
        ctx.fn.openSubmenu(ctx.dom.qualityItem, ctx.dom.qualityEl);
      }
    } else if (preview === 's4') {
      /* HUD 常驻，无需额外动作 */
    }
  }

  ns.initMenus = initMenus;
  ns.applyPreview = applyPreview;
})();
