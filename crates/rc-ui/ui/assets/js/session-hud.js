/* session-hud.js —— HUD 性能渲染、舞台覆盖层、连接模式切换、重连/接管面板与工具权限 UI */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  function initHud(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var ErrorDisplay = ctx.ErrorDisplay;
    var toast = ns.toast;

    function syncToolPermissionsUi() {
      if (!dom.toolsEl) return;
      var tp = state.toolPermissions;
      var transferBtn = dom.toolsEl.querySelector('[data-tool="transfer"]');
      if (transferBtn) {
        var transferAllowed = tp.allowFileTransfer !== false;
        transferBtn.disabled = !transferAllowed;
        transferBtn.classList.toggle('is-disabled', !transferAllowed);
        transferBtn.setAttribute('aria-disabled', transferAllowed ? 'false' : 'true');
        transferBtn.title = transferAllowed
          ? '文件传输'
          : '被控端已禁止本次远程协助使用文件传输';
      }
      var terminalBtn = dom.toolsEl.querySelector('[data-tool="terminal"]');
      if (terminalBtn) {
        var terminalAllowed = tp.allowTerminal !== false;
        terminalBtn.disabled = !terminalAllowed;
        terminalBtn.classList.toggle('is-disabled', !terminalAllowed);
        terminalBtn.setAttribute('aria-disabled', terminalAllowed ? 'false' : 'true');
        terminalBtn.title = terminalAllowed
          ? '远程终端'
          : '远程终端仅限本人账号使用';
      }
      var portmapBtn = dom.toolsEl.querySelector('[data-tool="portmap"]');
      if (portmapBtn) {
        var portmapAllowed = tp.allowPortMap !== false;
        portmapBtn.disabled = !portmapAllowed;
        portmapBtn.classList.toggle('is-disabled', !portmapAllowed);
        portmapBtn.setAttribute('aria-disabled', portmapAllowed ? 'false' : 'true');
        portmapBtn.title = portmapAllowed
          ? '端口映射'
          : '端口映射仅限本人账号使用';
      }
    }

    function applyToolPermissionsData(raw) {
      if (!raw || typeof raw !== 'object') return;
      var tp = state.toolPermissions;
      if (typeof raw.allow_file_transfer === 'boolean') {
        tp.allowFileTransfer = raw.allow_file_transfer;
      } else if (typeof raw.allowFileTransfer === 'boolean') {
        tp.allowFileTransfer = raw.allowFileTransfer;
      }
      if (typeof raw.allow_terminal === 'boolean') {
        tp.allowTerminal = raw.allow_terminal;
      } else if (typeof raw.allowTerminal === 'boolean') {
        tp.allowTerminal = raw.allowTerminal;
      }
      if (typeof raw.allow_port_map === 'boolean') {
        tp.allowPortMap = raw.allow_port_map;
      } else if (typeof raw.allowPortMap === 'boolean') {
        tp.allowPortMap = raw.allowPortMap;
      }
      syncToolPermissionsUi();
    }

    function syncClipboardMenuUi() {
      if (dom.clipboardItem) {
        dom.clipboardItem.setAttribute('aria-checked', state.clipboardEnabled ? 'true' : 'false');
      }
      if (dom.clipboardStateEl) {
        dom.clipboardStateEl.textContent = state.clipboardEnabled ? '已开启' : '已关闭';
      }
    }

    function setWatchMode(enabled) {
      state.watchMode = Boolean(enabled);
      if (state.watchMode) {
        if (typeof ctx.fn.releaseActiveInputs === 'function') {
          ctx.fn.releaseActiveInputs(true);
        }
        if (typeof ctx.fn.clearDesktopUnlockInput === 'function') {
          ctx.fn.clearDesktopUnlockInput();
        }
        dom.win.setAttribute('data-watch', '');
        if (dom.watchPill) dom.watchPill.hidden = false;
      } else {
        dom.win.removeAttribute('data-watch');
        if (dom.watchPill) dom.watchPill.hidden = true;
      }
      if (dom.watchOnlyMenuBtn) {
        dom.watchOnlyMenuBtn.setAttribute('aria-checked', state.watchMode ? 'true' : 'false');
        var wc = dom.watchOnlyMenuBtn.querySelector('.sn-check');
        if (wc) wc.hidden = !state.watchMode;
      }
      if (dom.lockNowBtn) {
        dom.lockNowBtn.setAttribute('aria-disabled', state.watchMode ? 'true' : 'false');
      }
      if (dom.peripheralsEl) {
        Array.prototype.forEach.call(
          dom.peripheralsEl.querySelectorAll('[data-combo]'),
          function (btn) {
            btn.setAttribute('aria-disabled', state.watchMode ? 'true' : 'false');
          }
        );
      }
      if (typeof ctx.fn.syncCursorVisibility === 'function') {
        ctx.fn.syncCursorVisibility();
      }
      syncStageHintForHostScreenState();
      if (typeof ctx.fn.syncDesktopUnlockUi === 'function') {
        ctx.fn.syncDesktopUnlockUi();
      }
    }

    function syncConnectionModeUi(mode) {
      state.currentConnectionMode = ns.normalizeConnectionMode(mode);
      dom.connModeSegs.forEach(function (seg) {
        if (!seg) return;
        Array.prototype.forEach.call(seg.querySelectorAll('[data-conn-mode]'), function (btn) {
          var active = btn.getAttribute('data-conn-mode') === state.currentConnectionMode;
          btn.classList.toggle('is-active', active);
          btn.setAttribute('aria-checked', active ? 'true' : 'false');
          btn.disabled = false;
        });
      });
    }

    function setHasVideo(active) {
      var on = Boolean(active);
      document.body.classList.toggle('has-video', on);
      dom.stage.classList.toggle('has-video', on);
    }

    function syncStageEndedPanelVariant(variant) {
      state.endedVariant = variant || 'normal';
      var isTakeoverMode =
        state.endedVariant === 'preempted' || state.endedVariant === 'busy_controlled';
      if (dom.stageEndedModeWrapEl) {
        dom.stageEndedModeWrapEl.hidden = isTakeoverMode;
      }
      if (dom.btnStageReconnect) {
        if (state.endedVariant === 'preempted') {
          dom.btnStageReconnect.textContent = '重新接管';
        } else if (state.endedVariant === 'busy_controlled') {
          dom.btnStageReconnect.textContent = '接管设备';
        } else {
          dom.btnStageReconnect.textContent = '重新连接';
        }
      }
      if (dom.btnStageClose) {
        dom.btnStageClose.textContent = isTakeoverMode ? '返回主页' : '关闭窗口';
      }
    }

    function showStageOverlay(stateKind, title, desc, uiError, variant) {
      if (typeof ctx.fn.releaseActiveInputs === 'function') {
        ctx.fn.releaseActiveInputs(false);
      }
      if (!dom.stageOverlayEl) return;
      var kind = stateKind || 'connecting';
      dom.stageOverlayEl.setAttribute('data-state', kind);
      dom.stageOverlayEl.hidden = false;
      if (dom.stageSpinnerEl) {
        dom.stageSpinnerEl.hidden = !(kind === 'connecting' || kind === 'reconnecting');
      }
      var ui = uiError && ErrorDisplay ? ErrorDisplay.extractUiError(uiError) : null;
      if (dom.stageTitleEl) {
        dom.stageTitleEl.textContent = (ui && ui.title) || title || '';
      }
      if (dom.stageDescEl) {
        var d = (ui && ui.message) || (desc ? String(desc).trim() : '');
        dom.stageDescEl.textContent = d;
        dom.stageDescEl.hidden = !d;
      }
      if (dom.stageUiErrEl) {
        if (kind === 'ended' && ui && ErrorDisplay && (ui.suggestion || ui.detail)) {
          ErrorDisplay.renderInline(dom.stageUiErrEl, ui, {
            variant: 'stage',
            omitTitle: true,
            omitMessage: true
          });
        } else {
          dom.stageUiErrEl.textContent = '';
          dom.stageUiErrEl.hidden = true;
        }
      }
      if (dom.stageReconnectingActionsEl) {
        dom.stageReconnectingActionsEl.hidden = kind !== 'reconnecting';
      }
      if (dom.stageEndedPanelEl) {
        dom.stageEndedPanelEl.hidden = kind !== 'ended';
      }
      if (kind === 'ended') {
        syncStageEndedPanelVariant(variant || 'normal');
        syncConnectionModeUi(state.currentConnectionMode);
      } else {
        syncStageEndedPanelVariant('normal');
      }
    }

    function hideStageOverlay() {
      if (!dom.stageOverlayEl) return;
      dom.stageOverlayEl.hidden = true;
      if (dom.stageUiErrEl) {
        dom.stageUiErrEl.textContent = '';
        dom.stageUiErrEl.hidden = true;
      }
    }

    function syncStageHintForHostScreenState() {
      if (!dom.stageOverlayEl) return;
      if (
        state.sessionSwitchingPending ||
        state.sessionLifecycleState === 'connecting' ||
        state.sessionLifecycleState === 'reconnecting' ||
        state.sessionLifecycleState === 'ended'
      ) {
        return;
      }
      if (state.sessionLifecycleState !== 'active') {
        if (typeof ctx.fn.syncDesktopUnlockUi === 'function') ctx.fn.syncDesktopUnlockUi();
        return;
      }
      /* 对齐 UU 远程：被控端锁屏期间不遮挡桌面远控画面（允许直接看到锁屏画面并输入密码解锁桌面）；
       * 仅在无可用显示输出、显示器熄屏恢复采集过渡、锁屏便携模式采集挂起或降级模式下提示。 */
      if (state.hostNoDisplayOutput) {
        var noDisplayDesc =
          state.hostNoDisplayHint ||
          '被控端当前未检测到可用显示器输出，请检查显示器电源/连接或安装虚拟显示器驱动。';
        showStageOverlay('notice', '被控端无可用显示输出', noDisplayDesc);
        if (typeof ctx.fn.syncDesktopUnlockUi === 'function') ctx.fn.syncDesktopUnlockUi();
        return;
      }
      if (state.hostCaptureSuspended) {
        if (state.hostScreenLocked || state.hostLoginWindow) {
          var lockDesc =
            state.supportsDesktopUnlock && !state.hostLoginWindow
              ? state.watchMode
                ? '当前处于观看模式（只读），退出观看模式后可点击左上角「安全状态」盾牌图标输入系统密码解锁，或在本机解锁后自动恢复画面。'
                : '可点击左上角「安全状态」盾牌图标输入系统密码直接解锁，或在本机解锁后自动恢复画面。'
              : '被控端当前可能为便携模式（未安装系统后台服务），请在本机解锁后恢复画面；安装系统后台服务后可远程操作锁屏界面。';
          showStageOverlay('notice', '被控端已锁屏，画面采集已暂停', lockDesc);
        } else {
          showStageOverlay('notice', '正在唤醒被控端显示器并恢复画面…', '');
        }
        if (typeof ctx.fn.syncDesktopUnlockUi === 'function') ctx.fn.syncDesktopUnlockUi();
        return;
      }
      if (state.degradedVideoNotice) {
        showStageOverlay('notice', '硬件视频渲染不可用（当前为降级模式）', '');
        if (typeof ctx.fn.syncDesktopUnlockUi === 'function') ctx.fn.syncDesktopUnlockUi();
        return;
      }
      hideStageOverlay();
      if (typeof ctx.fn.syncDesktopUnlockUi === 'function') ctx.fn.syncDesktopUnlockUi();
    }

    function syncLinkSecurityUi() {
      var ls = state.linkSecurityState;
      if (dom.secTransportModeEl) {
        var badge = ns.formatTransportBadge(ls.transport);
        dom.secTransportModeEl.textContent = badge;
        dom.secTransportModeEl.setAttribute(
          'data-direct',
          ns.isDirectTransport(ls.transport) ? 'true' : 'false'
        );
      }
      if (dom.secMtlsStatusEl) {
        dom.secMtlsStatusEl.textContent = 'mTLS 1.3 双向证书已验证';
        dom.secMtlsStatusEl.classList.remove('is-off');
      }
      if (dom.secPeerFpEl) {
        dom.secPeerFpEl.textContent =
          '对端证书指纹：' + ns.formatFingerprintAbbr(ls.peerFingerprint);
      }
    }

    function syncTransportUi(transport) {
      if (typeof transport === 'string' && transport) {
        state.linkSecurityState.transport = transport;
        syncLinkSecurityUi();
      }
    }

    function applyHudVisibility(show, persist) {
      var prevVisible = dom.hudEl ? !dom.hudEl.hidden : true;
      var visible = Boolean(show);
      if (dom.hudEl) {
        dom.hudEl.hidden = !visible;
      }
      if (dom.showHudBtn) {
        dom.showHudBtn.setAttribute('aria-checked', visible ? 'true' : 'false');
        var check = dom.showHudBtn.querySelector('.sn-check');
        if (check) check.hidden = !visible;
      }
      if (persist && IS_TAURI && typeof Bridge.saveStreamPrefs === 'function') {
        Bridge.saveStreamPrefs({ showHud: visible }).catch(function (err) {
          applyHudVisibility(prevVisible, false);
          toast('保存悬浮窗显示设置失败：' + String(err || '未知错误'));
        });
      }
    }

    state.localTicker = ns.startTicker(function (elapsed, text) {
      if (dom.timerEl) dom.timerEl.textContent = text;
      if (dom.hudElapsedEl) dom.hudElapsedEl.textContent = text;
    });

    function stopLocalTicker() {
      if (state.localTicker) {
        state.localTicker.stop();
        state.localTicker = null;
      }
    }

    function applyHudSnapshot(snap) {
      if (!snap) return;
      state.hasHudSnapshot = true;
      if (snap.elapsed) {
        if (dom.timerEl) dom.timerEl.textContent = snap.elapsed;
        if (dom.hudElapsedEl) dom.hudElapsedEl.textContent = snap.elapsed;
      }
      if (snap.transport != null) {
        state.linkSecurityState.transport = String(snap.transport);
        syncLinkSecurityUi();
      }
      if (dom.hudRows.length >= 8) {
        if (snap.transport != null) {
          var rawTransport = String(snap.transport).trim();
          dom.hudRows[1].textContent =
            rawTransport === 'TCP Relay' || rawTransport === 'Relay'
              ? rawTransport
              : ns.formatTransportBadge(rawTransport);
        }
        dom.hudRows[2].textContent = (isFinite(snap.fps) ? Math.round(snap.fps) : 0) + ' fps';
        dom.hudRows[3].textContent = ns.formatHudBitrate(snap.bitrate_kbps);
        dom.hudRows[4].textContent =
          snap.rtt_ms != null && isFinite(snap.rtt_ms) ? snap.rtt_ms.toFixed(1) + ' ms' : '-- ms';
        dom.hudRows[5].textContent =
          snap.frame_ms != null && isFinite(snap.frame_ms)
            ? snap.frame_ms.toFixed(1) + ' ms frm.'
            : '-- ms frm.';
        dom.hudRows[6].textContent =
          (isFinite(snap.loss_pct) ? snap.loss_pct.toFixed(1) : '0.0') + '% loss';
        if (
          Number(snap.display_width) > 0 &&
          Number(snap.display_height) > 0
        ) {
          state.streamState.displayWidth = Number(snap.display_width);
          state.streamState.displayHeight = Number(snap.display_height);
          state.streamState.displayHidpi = Boolean(snap.display_hidpi);
        }
        if (snap.resolution) {
          ctx.fn.applyHudResolutionRows(String(snap.resolution), snap);
        }
      }
      if (typeof ctx.fn.updateNetDetailFromHud === 'function') {
        ctx.fn.updateNetDetailFromHud(snap);
      }
    }

    /* ── 三档连接模式切换（控制中心 & 画面失败常驻面板共用，任何状态始终可点）── */
    function switchConnectionMode(rawMode) {
      var nextMode = ns.normalizeConnectionMode(rawMode);
      var modeLabel = ns.formatConnectionModeLabel(nextMode);
      state.hasActiveSessionConnectionMode = true;
      syncConnectionModeUi(nextMode);
      ctx.fn.closePopover();
      if (!IS_TAURI) {
        toast('已切换连接模式：' + modeLabel + '（预览）');
        return;
      }
      if (typeof Bridge.setSessionConnectionMode !== 'function') {
        toast('当前版本不支持切换连接模式');
        return;
      }
      state.sessionSwitchingPending = false;
      state.sessionSwitchAttempts = 0;
      ctx.fn.cancelSessionSwitchTimer();
      state.sessionLifecycleState = 'connecting';
      state.hasHardwareVideo = false;
      setHasVideo(false);
      state.realSessionActive = false;
      if (typeof ctx.fn.renderAllResolutionLists === 'function') {
        ctx.fn.renderAllResolutionLists();
      }
      if (typeof ctx.fn.resetNetDetailSession === 'function') {
        ctx.fn.resetNetDetailSession();
      }
      if (typeof ctx.fn.resetDesktopUnlockState === 'function') {
        ctx.fn.resetDesktopUnlockState(false);
      }
      if (typeof ctx.fn.syncCursorVisibility === 'function') {
        ctx.fn.syncCursorVisibility();
      }
      showStageOverlay(
        'connecting',
        '正在按「' + modeLabel + '」模式连接…',
        '持久化保存，切换后立即按新模式连接。'
      );
      toast('正在按「' + modeLabel + '」模式连接…');
      Bridge.setSessionConnectionMode(nextMode)
        .then(function (label) {
          if (dom.hudRows.length >= 2 && label) {
            dom.hudRows[1].textContent = String(label);
          }
        })
        .catch(function (err) {
          var errMsg = String(err || '切换连接模式失败');
          state.sessionLifecycleState = 'ended';
          state.hasHardwareVideo = false;
          setHasVideo(false);
          state.realSessionActive = false;
          if (typeof ctx.fn.resetNetDetailSession === 'function') {
            ctx.fn.resetNetDetailSession();
          }
          if (typeof ctx.fn.resetDesktopUnlockState === 'function') {
            ctx.fn.resetDesktopUnlockState(false);
          }
          if (typeof ctx.fn.syncCursorVisibility === 'function') {
            ctx.fn.syncCursorVisibility();
          }
          showStageOverlay('ended', '连接失败', errMsg);
          toast(errMsg);
          if (typeof Bridge.getAppPrefs === 'function') {
            Bridge.getAppPrefs()
              .then(function (prefs) {
                if (
                  state.sessionLifecycleState === 'ended' &&
                  prefs &&
                  typeof prefs.connectionMode === 'string' &&
                  prefs.connectionMode
                ) {
                  syncConnectionModeUi(prefs.connectionMode);
                }
              })
              .catch(function () {});
          }
        });
    }

    function isBusyControlledError(err) {
      if (!err) return false;
      if (typeof err === 'object') {
        var ui = err.uiError || err.ui_error || (err.code ? err : null);
        if (ui && ui.code === 'signal.target_in_session') return true;
      }
      var text = String((err && err.message) || err || '');
      var lower = text.toLowerCase();
      return (
        lower.indexOf('target_in_session') !== -1 ||
        lower.indexOf('hostbusycontrolled') !== -1 ||
        lower.indexOf('host_busy_controlled') !== -1
      );
    }

    function triggerStageReconnectNow(takeover) {
      if (!IS_TAURI) {
        toast('正在重新连接…（预览）');
        return;
      }
      var useTakeover = Boolean(takeover);
      state.sessionSwitchingPending = false;
      state.sessionSwitchAttempts = 0;
      ctx.fn.cancelSessionSwitchTimer();
      state.pendingDisconnectFlags.preempted = false;
      state.pendingDisconnectFlags.busyControlled = false;
      var modeLabel = ns.formatConnectionModeLabel(state.currentConnectionMode);
      state.sessionLifecycleState = 'connecting';
      state.hasHardwareVideo = false;
      setHasVideo(false);
      state.realSessionActive = false;
      if (typeof ctx.fn.renderAllResolutionLists === 'function') {
        ctx.fn.renderAllResolutionLists();
      }
      if (typeof ctx.fn.syncSignalIcon === 'function') {
        ctx.fn.syncSignalIcon();
      }
      if (typeof ctx.fn.resetDesktopUnlockState === 'function') {
        ctx.fn.resetDesktopUnlockState(false);
      }
      if (typeof ctx.fn.syncCursorVisibility === 'function') {
        ctx.fn.syncCursorVisibility();
      }
      showStageOverlay(
        'connecting',
        useTakeover
          ? '正在接管设备并重新连接…'
          : '正在按「' + modeLabel + '」模式重新连接…',
        ''
      );
      var fn =
        typeof Bridge.triggerReconnectNow === 'function'
          ? Bridge.triggerReconnectNow
          : typeof Bridge.reconnectLastSession === 'function'
            ? Bridge.reconnectLastSession
            : null;
      if (!fn) {
        state.sessionLifecycleState = 'ended';
        if (typeof ctx.fn.syncSignalIcon === 'function') {
          ctx.fn.syncSignalIcon();
        }
        showStageOverlay('ended', '连接失败', '当前版本暂不支持手动重连');
        return;
      }
      fn(useTakeover).catch(function (err) {
        var errMsg = String(err || '重新连接失败');
        state.sessionLifecycleState = 'ended';
        if (typeof ctx.fn.syncSignalIcon === 'function') {
          ctx.fn.syncSignalIcon();
        }
        if (!useTakeover && isBusyControlledError(err)) {
          showStageOverlay(
            'ended',
            '接管当前设备',
            '当前设备正在被控中，接管设备后可进行远控。',
            null,
            'busy_controlled'
          );
          return;
        }
        showStageOverlay('ended', '连接失败', errMsg);
        toast(errMsg);
      });
    }

    /* ── S4 HUD 显隐（控制中心 → 更多 → 显示网络状态）─────────────── */
    if (dom.showHudBtn) {
      dom.showHudBtn.addEventListener('click', function (e) {
        e.preventDefault();
        var show = dom.hudEl ? dom.hudEl.hidden : true;
        applyHudVisibility(show, true);
        toast(show ? '已显示网络状态' : '已隐藏网络状态');
        ctx.fn.closePopover();
      });
    }

    dom.connModeSegs.forEach(function (seg) {
      if (!seg) return;
      Array.prototype.forEach.call(seg.querySelectorAll('[data-conn-mode]'), function (btn) {
        btn.addEventListener('click', function (e) {
          e.preventDefault();
          e.stopPropagation();
          var targetMode = btn.getAttribute('data-conn-mode');
          if (targetMode) {
            switchConnectionMode(targetMode);
          }
        });
      });
    });

    if (dom.btnStageRetryNow) {
      dom.btnStageRetryNow.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        triggerStageReconnectNow();
      });
    }
    if (dom.btnStageDisconnect) {
      dom.btnStageDisconnect.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        ctx.fn.exitSession();
      });
    }
    if (dom.btnStageReconnect) {
      dom.btnStageReconnect.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        triggerStageReconnectNow(
          state.endedVariant === 'preempted' || state.endedVariant === 'busy_controlled'
        );
      });
    }
    if (dom.btnStageClose) {
      dom.btnStageClose.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        ctx.fn.closeSessionWindow(false);
      });
    }

    setWatchMode(state.watchMode);
    syncConnectionModeUi(state.currentConnectionMode);
    syncLinkSecurityUi();

    ctx.fn.syncToolPermissionsUi = syncToolPermissionsUi;
    ctx.fn.applyToolPermissionsData = applyToolPermissionsData;
    ctx.fn.syncClipboardMenuUi = syncClipboardMenuUi;
    ctx.fn.setWatchMode = setWatchMode;
    ctx.fn.syncConnectionModeUi = syncConnectionModeUi;
    ctx.fn.setHasVideo = setHasVideo;
    ctx.fn.syncStageEndedPanelVariant = syncStageEndedPanelVariant;
    ctx.fn.showStageOverlay = showStageOverlay;
    ctx.fn.hideStageOverlay = hideStageOverlay;
    ctx.fn.syncStageHintForHostScreenState = syncStageHintForHostScreenState;
    ctx.fn.syncLinkSecurityUi = syncLinkSecurityUi;
    ctx.fn.syncTransportUi = syncTransportUi;
    ctx.fn.applyHudVisibility = applyHudVisibility;
    ctx.fn.stopLocalTicker = stopLocalTicker;
    ctx.fn.applyHudSnapshot = applyHudSnapshot;
    ctx.fn.switchConnectionMode = switchConnectionMode;
    ctx.fn.isBusyControlledError = isBusyControlledError;
    ctx.fn.triggerStageReconnectNow = triggerStageReconnectNow;
  }

  ns.initHud = initHud;
})();
