/* terminal-events.js —— W3 系统密码锁屏门禁、远端事件流与会话状态同步 */
(function () {
  'use strict';

  var ns = (globalThis.__rcTerminal = globalThis.__rcTerminal || {});

  function initEvents(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var Api = ctx.Api;
    var errMessage = ns.errMessage;

    var lockGateWasVisible = false;
    var lockGateWasAutoInFlight = false;

    function isSessionReady() {
      var sessionState = state.sessionState;
      var terminalLockState = state.terminalLockState;
      return Boolean(
        sessionState.active &&
          sessionState.connected &&
          !sessionState.watchOnly &&
          terminalLockState.allowTerminal !== false &&
          !terminalLockState.pending &&
          (!terminalLockState.required || terminalLockState.unlocked)
      );
    }

    function resetLockPasswordVisibility() {
      if (dom.lockPasswordEl) dom.lockPasswordEl.type = 'password';
      if (dom.lockToggleVisBtn) dom.lockToggleVisBtn.textContent = '显示';
    }

    function focusLockGateInput() {
      if (!dom.lockGateEl || dom.lockGateEl.hidden || state.terminalLockState.autoInFlight) return;
      if (dom.lockUserRowEl && !dom.lockUserRowEl.hidden && dom.lockUsernameEl && !dom.lockUsernameEl.value) {
        dom.lockUsernameEl.focus();
      } else if (dom.lockPasswordEl) {
        dom.lockPasswordEl.focus();
      }
    }

    function remainingCooldownSecs() {
      if (!state.terminalLockState.cooldownUntilMs) return 0;
      var diff = Math.ceil((state.terminalLockState.cooldownUntilMs - Date.now()) / 1000);
      return diff > 0 ? diff : 0;
    }

    function stopLockCooldownTimer() {
      if (state.lockCooldownTimer) {
        window.clearInterval(state.lockCooldownTimer);
        state.lockCooldownTimer = 0;
      }
      state.terminalLockState.cooldownUntilMs = 0;
    }

    function setLockCooldown(secs) {
      var n = Math.max(0, Math.round(Number(secs) || 0));
      if (n <= 0) {
        stopLockCooldownTimer();
        return;
      }
      state.terminalLockState.cooldownUntilMs = Date.now() + n * 1000;
      if (!state.lockCooldownTimer) {
        state.lockCooldownTimer = window.setInterval(function () {
          if (remainingCooldownSecs() <= 0) {
            stopLockCooldownTimer();
          }
          syncLockGateUi();
        }, 500);
      }
    }

    function setLockError(msg) {
      if (!dom.lockErrorEl) return;
      if (msg) {
        dom.lockErrorEl.textContent = String(msg);
        dom.lockErrorEl.hidden = false;
      } else {
        dom.lockErrorEl.textContent = '';
        dom.lockErrorEl.hidden = true;
      }
    }

    function syncLockGateUi() {
      if (!dom.lockGateEl) return;
      var sessionState = state.sessionState;
      var terminalLockState = state.terminalLockState;
      var blockedByPolicy =
        terminalLockState.allowTerminal === false ||
        !sessionState.active ||
        !sessionState.connected ||
        sessionState.watchOnly;
      var shouldShow = Boolean(
        !blockedByPolicy && terminalLockState.required && !terminalLockState.unlocked
      );
      dom.lockGateEl.hidden = !shouldShow;
      if (!shouldShow) {
        lockGateWasVisible = false;
        lockGateWasAutoInFlight = false;
        stopLockCooldownTimer();
        resetLockPasswordVisibility();
        if (terminalLockState.unlocked && dom.lockPasswordEl) {
          dom.lockPasswordEl.value = '';
          setLockError('');
        }
        return;
      }

      var justBecameVisible = !lockGateWasVisible;
      if (justBecameVisible) {
        lockGateWasVisible = true;
        if (dom.renameBackdropEl && !dom.renameBackdropEl.hidden) {
          ctx.sessions.closeRenameModal();
        }
        if (dom.fontBackdropEl && !dom.fontBackdropEl.hidden) {
          ctx.fonts.closeFontModal();
        }
      }
      var autoJustEnded = lockGateWasAutoInFlight && !terminalLockState.autoInFlight;
      lockGateWasAutoInFlight = Boolean(terminalLockState.autoInFlight);

      if (dom.lockUserBadgeEl && dom.lockUserNameEl && dom.lockUserRowEl) {
        if (terminalLockState.username) {
          dom.lockUserNameEl.textContent = terminalLockState.username;
          dom.lockUserBadgeEl.hidden = false;
          dom.lockUserRowEl.hidden = true;
        } else {
          dom.lockUserBadgeEl.hidden = true;
          dom.lockUserRowEl.hidden = false;
        }
      }
      if (dom.lockClearSavedBtn) {
        dom.lockClearSavedBtn.hidden = !terminalLockState.hasSavedPassword;
        dom.lockClearSavedBtn.disabled =
          terminalLockState.submitting || terminalLockState.autoInFlight;
      }
      if (dom.lockSubmitBtn) {
        var rem = remainingCooldownSecs();
        if (terminalLockState.autoInFlight) {
          dom.lockSubmitBtn.disabled = true;
          dom.lockSubmitBtn.textContent = '正在自动验证已保存密码…';
        } else if (terminalLockState.submitting) {
          dom.lockSubmitBtn.disabled = true;
          dom.lockSubmitBtn.textContent = '验证中…';
        } else if (rem > 0) {
          dom.lockSubmitBtn.disabled = true;
          dom.lockSubmitBtn.textContent = '请等待 ' + rem + 's';
        } else {
          dom.lockSubmitBtn.disabled = false;
          dom.lockSubmitBtn.textContent = '验证并进入';
        }
      }
      if (justBecameVisible || autoJustEnded) {
        focusLockGateInput();
      }
    }

    function maybeTriggerAutoUnlock() {
      var sessionState = state.sessionState;
      var terminalLockState = state.terminalLockState;
      if (
        !IS_TAURI ||
        !sessionState.active ||
        !sessionState.connected ||
        sessionState.watchOnly ||
        terminalLockState.allowTerminal === false ||
        !terminalLockState.required ||
        terminalLockState.unlocked ||
        !terminalLockState.hasSavedPassword ||
        terminalLockState.autoAttempted ||
        terminalLockState.autoInFlight ||
        remainingCooldownSecs() > 0 ||
        typeof Bridge.terminalTryAutoUnlock !== 'function'
      ) {
        return;
      }
      terminalLockState.autoAttempted = true;
      terminalLockState.autoInFlight = true;
      var autoSeq = state.lockStateSeq;
      setLockError('');
      syncLockGateUi();
      Bridge.terminalTryAutoUnlock()
        .then(function (submitted) {
          if (autoSeq !== state.lockStateSeq) return;
          if (!submitted) {
            terminalLockState.autoInFlight = false;
            syncLockGateUi();
          }
        })
        .catch(function () {
          if (autoSeq !== state.lockStateSeq) return;
          terminalLockState.autoInFlight = false;
          syncLockGateUi();
        });
    }

    function resetLockGateSessionState(resetAllowTerminal) {
      var terminalLockState = state.terminalLockState;
      state.lockStateSeq += 1;
      terminalLockState.required = false;
      terminalLockState.unlocked = false;
      terminalLockState.pending = false;
      terminalLockState.username = '';
      terminalLockState.hasSavedPassword = false;
      terminalLockState.deviceKey = '';
      terminalLockState.submitting = false;
      terminalLockState.autoAttempted = false;
      terminalLockState.autoInFlight = false;
      if (resetAllowTerminal) {
        terminalLockState.allowTerminal = true;
      }
      if (dom.lockPasswordEl) dom.lockPasswordEl.value = '';
      if (dom.lockUsernameEl) dom.lockUsernameEl.value = '';
      setLockError('');
      resetLockPasswordVisibility();
      stopLockCooldownTimer();
      syncLockGateUi();
    }

    function fetchTerminalLockState() {
      var terminalLockState = state.terminalLockState;
      var reqSeq = ++state.lockStateSeq;
      if (!IS_TAURI || typeof Bridge.terminalGetLockState !== 'function') {
        terminalLockState.pending = false;
        return Promise.resolve(null);
      }
      if (!terminalLockState.required && !terminalLockState.unlocked) {
        terminalLockState.pending = true;
      }
      return Bridge.terminalGetLockState()
        .then(function (snap) {
          if (reqSeq !== state.lockStateSeq) return null;
          terminalLockState.pending = false;
          if (!state.sessionState.active || !state.sessionState.connected) return null;
          if (!snap || typeof snap !== 'object') return null;
          if (typeof snap.allowTerminal === 'boolean') {
            terminalLockState.allowTerminal = snap.allowTerminal;
          }
          if (typeof snap.required === 'boolean') {
            terminalLockState.required = snap.required;
          }
          if (typeof snap.unlocked === 'boolean') {
            terminalLockState.unlocked = snap.unlocked;
          }
          terminalLockState.username = snap.username ? String(snap.username) : '';
          terminalLockState.hasSavedPassword = Boolean(snap.hasSavedPassword);
          terminalLockState.deviceKey = snap.deviceKey ? String(snap.deviceKey) : '';
          var retrySecs = Number(snap.retryAfterSecs || 0);
          if (retrySecs > 0) {
            setLockCooldown(retrySecs);
          }
          syncLockGateUi();
          if (state.viewMode === 'list') ctx.sessions.renderManagerView();
          else ctx.sessions.syncLiveChrome();
          maybeTriggerAutoUnlock();
          return snap;
        })
        .catch(function () {
          if (reqSeq === state.lockStateSeq) {
            terminalLockState.pending = false;
          }
          return null;
        });
    }

    if (dom.lockToggleVisBtn && dom.lockPasswordEl) {
      dom.lockToggleVisBtn.addEventListener('click', function () {
        var showing = dom.lockPasswordEl.type === 'text';
        dom.lockPasswordEl.type = showing ? 'password' : 'text';
        dom.lockToggleVisBtn.textContent = showing ? '显示' : '隐藏';
        dom.lockPasswordEl.focus();
      });
    }

    if (dom.lockClearSavedBtn) {
      dom.lockClearSavedBtn.addEventListener('click', function () {
        if (!IS_TAURI || typeof Bridge.terminalClearSavedPassword !== 'function') return;
        Bridge.terminalClearSavedPassword(state.terminalLockState.deviceKey || null)
          .then(function () {
            state.terminalLockState.hasSavedPassword = false;
            syncLockGateUi();
            ctx.xterm.showToast('已清除本机保存的设备系统密码');
          })
          .catch(function (err) {
            ctx.xterm.showToast(errMessage(err, '清除已保存密码失败'));
          });
      });
    }

    if (dom.lockGateEl) {
      document.addEventListener('keydown', function (ev) {
        if (ev.key !== 'Tab' || !dom.lockGateEl || dom.lockGateEl.hidden) return;
        var candidates = [
          dom.lockUsernameEl,
          dom.lockPasswordEl,
          dom.lockToggleVisBtn,
          dom.lockRememberEl,
          dom.lockClearSavedBtn,
          dom.lockSubmitBtn
        ].filter(function (item) {
          return item && !item.disabled && !item.hidden && item.offsetParent !== null;
        });
        if (!candidates.length) return;
        var first = candidates[0];
        var last = candidates[candidates.length - 1];
        var cur = document.activeElement;
        if (!dom.lockGateEl.contains(cur)) {
          ev.preventDefault();
          (ev.shiftKey ? last : first).focus();
          return;
        }
        if (ev.shiftKey && cur === first) {
          ev.preventDefault();
          last.focus();
        } else if (!ev.shiftKey && cur === last) {
          ev.preventDefault();
          first.focus();
        }
      });
    }

    if (dom.lockFormEl) {
      dom.lockFormEl.addEventListener('submit', function (ev) {
        ev.preventDefault();
        var terminalLockState = state.terminalLockState;
        if (terminalLockState.submitting || terminalLockState.autoInFlight) return;
        var rem = remainingCooldownSecs();
        if (rem > 0) {
          setLockError('验证过于频繁，请 ' + rem + ' 秒后再试');
          syncLockGateUi();
          return;
        }
        var pw = dom.lockPasswordEl ? dom.lockPasswordEl.value : '';
        if (!pw) {
          setLockError('请输入被控端系统登录密码');
          if (dom.lockPasswordEl) dom.lockPasswordEl.focus();
          return;
        }
        var userArg = null;
        if (dom.lockUserRowEl && !dom.lockUserRowEl.hidden && dom.lockUsernameEl) {
          var uTrim = dom.lockUsernameEl.value.trim();
          if (!uTrim) {
            setLockError('当前处于登录界面，请输入系统用户名');
            dom.lockUsernameEl.focus();
            return;
          }
          userArg = uTrim;
        }
        var remember = Boolean(dom.lockRememberEl && dom.lockRememberEl.checked);
        terminalLockState.submitting = true;
        var submitSeq = state.lockStateSeq;
        setLockError('');
        syncLockGateUi();
        if (!IS_TAURI || typeof Bridge.terminalUnlock !== 'function') {
          terminalLockState.submitting = false;
          terminalLockState.required = false;
          terminalLockState.unlocked = true;
          syncLockGateUi();
          return;
        }
        Bridge.terminalUnlock(pw, userArg, remember).catch(function (err) {
          if (submitSeq !== state.lockStateSeq) return;
          terminalLockState.submitting = false;
          setLockError(errMessage(err, '发送密码验证请求失败'));
          syncLockGateUi();
        });
      });
    }

    /* ── 远端事件与会话状态处理 ─────────────────────────────── */

    function handleTerminalEvent(ev) {
      if (!ev || !ev.type) return;
      var fontState = state.fontState;

      if (ev.type === 'fontList') {
        fontState.remoteLoading = false;
        fontState.remoteFonts = Array.isArray(ev.fonts) ? ev.fonts : [];
        if (fontState.modalTab === 'remote' && dom.fontBackdropEl && !dom.fontBackdropEl.hidden) {
          ctx.fonts.renderFontList();
        }
        return;
      }

      if (ev.type === 'fontReady') {
        var pf = fontState.pendingFetch;
        if (pf && pf.reqId === ev.reqId) {
          fontState.pendingFetch = null;
        }
        if (!ev.ok) {
          if (!pf || !pf.userInitiated) {
            fontState.autoRestoredRemote = false;
          }
          if (dom.fontApplyBtn) dom.fontApplyBtn.disabled = false;
          ctx.fonts.setFontStatus('远程字体下载失败：' + String(ev.error || '未知错误'));
          if (pf && pf.userInitiated) {
            ctx.xterm.showToast('远程字体下载失败：' + String(ev.error || '未知错误'));
          }
          return;
        }
        var targetSize = pf ? pf.size : fontState.size;
        var targetFamily = ev.family || (pf ? pf.family : fontState.family);
        var userInitiated = pf ? pf.userInitiated : false;
        ctx.fonts.installAndUseRemoteFont(ev.fontId, targetFamily, targetSize, userInitiated, true)
          .then(function () {
            if (userInitiated && dom.fontBackdropEl && !dom.fontBackdropEl.hidden) {
              ctx.fonts.closeFontModal();
            }
          })
          .catch(function (err) {
            if (dom.fontApplyBtn) dom.fontApplyBtn.disabled = false;
            ctx.fonts.setFontStatus('应用远程字体失败：' + String(err || '未知错误'));
          });
        return;
      }

      if (ev.type === 'sessionList') {
        var incoming = Array.isArray(ev.sessions) ? ev.sessions : [];
        state.sessions = [];
        var liveIds = Object.create(null);
        incoming.forEach(function (item) {
          var s = ctx.sessions.upsertSession(item);
          if (s) {
            liveIds[String(s.termId)] = true;
            var tab = state.tabByTermId[String(s.termId)];
            if (tab) tab.name = s.name;
          }
        });
        Object.keys(state.tabByTermId).forEach(function (k) {
          if (!liveIds[k]) {
            delete state.tabByTermId[k];
          }
        });
        if (state.activeTermId != null && !liveIds[String(state.activeTermId)]) {
          state.activeTermId = null;
          if (state.viewMode === 'terminal') {
            ctx.sessions.setView('list');
            ctx.xterm.showToast('该终端会话已结束');
          }
        } else if (state.viewMode === 'terminal') {
          ctx.sessions.syncLiveChrome();
        } else {
          ctx.sessions.renderManagerView();
        }
        return;
      }

      if (ev.type === 'opened') {
        var openKind = state.pendingOpenKinds.length > 0
          ? state.pendingOpenKinds.shift()
          : (ev.attached === true ? 'attach' : 'bg');
        var isAttachFlow = openKind === 'attach';
        if (isAttachFlow) {
          ctx.sessions.finishAttachCreate();
        } else {
          ctx.sessions.finishBgCreate();
        }

        if (!ev.ok) {
          if (isAttachFlow) state.pendingAttachViewTarget = false;
          ctx.xterm.showToast(ev.error || '创建终端会话失败');
          if (state.viewMode === 'list') ctx.sessions.renderManagerView();
          else ctx.sessions.syncLiveChrome();
          return;
        }

        var wantsSwitchToOpened = isAttachFlow && state.pendingAttachViewTarget && state.viewMode === 'terminal' && state.activeTermId == null;
        if (isAttachFlow) state.pendingAttachViewTarget = false;
        var openedRec = ctx.sessions.upsertSession({
          termId: ev.termId,
          name: ev.name || 'session' + ev.termId,
          title: ev.title || '',
          cwd: ev.cwd || '',
          createdAtUnixSec: ev.createdAtUnixSec || Math.floor(Date.now() / 1000),
          cols: 80,
          rows: 24,
          attached: wantsSwitchToOpened
        });
        var openedTab = ctx.sessions.ensureTab(openedRec.termId);
        openedTab.name = openedRec.name;
        openedTab.title = openedRec.title;
        openedTab.cwd = openedRec.cwd;
        openedTab.disconnectNoticed = false;

        if (wantsSwitchToOpened) {
          state.activeTermId = openedRec.termId;
          openedTab.opening = false;
          openedTab.connected = true;
          ctx.sessions.hideNotice();
          ctx.sessions.setView('terminal');
          ctx.xterm.resetXtermView();
          ctx.xterm.computeAndFitGrid(true);
          ctx.sessions.focusTerminal();
        } else {
          if (ev.attached) {
            Api.detach(openedRec.termId).catch(function () {});
          }
          if (state.viewMode === 'terminal') ctx.sessions.syncLiveChrome();
          else ctx.sessions.renderManagerView();
        }
        return;
      }

      if (ev.type === 'attached') {
        if (!ev.ok) {
          var failedTab = state.tabByTermId[String(ev.termId)];
          if (failedTab) {
            failedTab.opening = false;
            failedTab.connected = false;
          }
          if (state.activeTermId === ev.termId && state.viewMode === 'terminal') {
            ctx.sessions.showNotice(ev.error || '无法附着到终端会话', false);
            ctx.sessions.syncLiveChrome();
          } else if (ctx.sessions.findSession(ev.termId)) {
            ctx.xterm.showToast(ev.error || '无法附着到终端会话');
          }
          ctx.sessions.refreshSessionList();
          return;
        }

        if (state.activeTermId !== ev.termId || state.viewMode !== 'terminal') {
          var staleTab = state.tabByTermId[String(ev.termId)];
          if (staleTab) {
            staleTab.opening = false;
            staleTab.connected = false;
          }
          Api.detach(ev.termId).catch(function () {});
          return;
        }

        var attTab = ctx.sessions.ensureTab(ev.termId);
        attTab.opening = false;
        if (ev.session) {
          var synced = ctx.sessions.upsertSession(ev.session);
          if (synced) {
            attTab.name = synced.name;
            attTab.title = synced.title;
            attTab.cwd = synced.cwd;
          }
        }
        attTab.connected = true;
        attTab.disconnectNoticed = false;
        ctx.xterm.resetXtermView();
        ctx.sessions.hideNotice();
        ctx.sessions.syncLiveChrome();
        ctx.xterm.computeAndFitGrid(true);
        ctx.sessions.focusTerminal();
        return;
      }

      if (ev.type === 'renamed') {
        if (!ev.ok) {
          if (state.renameTargetTermId === ev.termId) {
            state.renameInFlight = false;
            if (dom.renameConfirmBtn) dom.renameConfirmBtn.disabled = false;
            if (dom.renameErrorEl) {
              dom.renameErrorEl.textContent = ev.error || '重命名失败';
              dom.renameErrorEl.hidden = false;
            }
          } else {
            ctx.xterm.showToast(ev.error || '重命名失败');
          }
          return;
        }
        var renSess = ctx.sessions.findSession(ev.termId);
        if (renSess) renSess.name = String(ev.name || renSess.name);
        var renTab = state.tabByTermId[String(ev.termId)];
        if (renTab) renTab.name = String(ev.name || renTab.name);
        if (state.renameTargetTermId === ev.termId) {
          ctx.sessions.closeRenameModal();
        }
        ctx.xterm.showToast('已重命名为 ' + ev.name);
        if (state.viewMode === 'list') ctx.sessions.renderManagerView();
        else ctx.sessions.syncLiveChrome();
        return;
      }

      if (ev.type === 'output') {
        var outTab = state.tabByTermId[String(ev.termId)];
        if (!outTab || !outTab.connected || ev.termId !== state.activeTermId) return;
        var t = ctx.xterm.mountXtermIfNeeded();
        if (!t) return;
        if (Array.isArray(ev.bytes) && ev.bytes.length > 0) {
          t.write(new Uint8Array(ev.bytes));
        } else if (ev.bytes instanceof Uint8Array && ev.bytes.length > 0) {
          t.write(ev.bytes);
        } else if (ev.textUtf8Lossy) {
          t.write(ev.textUtf8Lossy);
        }
        return;
      }

      if (ev.type === 'exited') {
        if (ctx.xterm && typeof ctx.xterm.clearInputQueue === 'function') {
          ctx.xterm.clearInputQueue(ev.termId);
        }
        var wasActive = state.activeTermId === ev.termId;
        delete state.tabByTermId[String(ev.termId)];
        state.sessions = state.sessions.filter(function (s) {
          return s.termId !== ev.termId;
        });
        if (state.renameTargetTermId === ev.termId) {
          ctx.sessions.closeRenameModal();
        }
        if (state.menuTargetTermId === ev.termId) {
          ctx.sessions.closeMoreMenu();
        }
        if (wasActive && state.viewMode === 'terminal') {
          state.activeTermId = null;
          ctx.sessions.setView('list');
          ctx.xterm.showToast('会话已终止');
        } else if (state.viewMode === 'terminal') {
          ctx.sessions.syncLiveChrome();
        } else {
          ctx.sessions.renderManagerView();
        }
      }
    }

    function handleDisconnectState(reasonText, opts) {
      var options = opts || {};
      state.fontState.autoRestoredRemote = false;
      state.pendingOpenKinds = [];
      ctx.sessions.finishBgCreate();
      ctx.sessions.finishAttachCreate();
      state.pendingAttachViewTarget = false;
      ctx.sessions.closeMoreMenu();
      Object.keys(state.tabByTermId).forEach(function (k) {
        var tab = state.tabByTermId[k];
        tab.opening = false;
        tab.connected = false;
      });
      if (state.viewMode === 'terminal') {
        var activeTab = ctx.sessions.getActiveTab();
        if (activeTab && !activeTab.disconnectNoticed) {
          activeTab.disconnectNoticed = true;
          ctx.xterm.writeSystemNoticeToXterm('[' + (reasonText || '远控会话已断开') + ']');
        }
        if (options.showNotice !== false && !state.sessionState.watchOnly) {
          if (dom.noticeReconnectBtn) {
            dom.noticeReconnectBtn.textContent = options.reconnectLabel || '重新连接';
          }
          ctx.sessions.showNotice(reasonText || '远控会话已断开', true);
        }
        ctx.sessions.syncLiveChrome();
      } else {
        ctx.sessions.renderManagerView();
      }
    }

    function maybeAutoRestoreRemoteFont() {
      var fontState = state.fontState;
      if (
        !fontState.autoRestoredRemote &&
        fontState.source === 'remote' &&
        fontState.fontId &&
        !fontState.loadedAliases[fontState.fontId] &&
        isSessionReady()
      ) {
        fontState.autoRestoredRemote = true;
        ctx.fonts.fetchAndApplyRemoteFont(fontState.fontId, fontState.family, fontState.size, false);
      }
    }

    function applySessionInfo(raw) {
      var sessionState = state.sessionState;
      var terminalLockState = state.terminalLockState;
      state.initialSessionLoaded = true;
      var s = raw && typeof raw === 'object' ? raw : {};
      var wasReady = isSessionReady();
      sessionState.active = Boolean(s.active);
      sessionState.connected = Boolean(s.connected);
      sessionState.watchOnly = Boolean(
        s.watchOnly !== undefined ? s.watchOnly : s.watch_only
      );
      var rawPhase = s.phase ? String(s.phase) : '';
      sessionState.phase =
        rawPhase || (sessionState.connected ? 'connected' : sessionState.active ? 'connecting' : '');
      if (s.deviceName || s.device_name || s.target) {
        sessionState.deviceName = String(s.deviceName || s.device_name || s.target);
      }
      var permsRaw = s.toolPermissions || s.tool_permissions || null;
      if (permsRaw && typeof permsRaw === 'object') {
        if (typeof permsRaw.allowTerminal === 'boolean') {
          terminalLockState.allowTerminal = permsRaw.allowTerminal;
        } else if (typeof permsRaw.allow_terminal === 'boolean') {
          terminalLockState.allowTerminal = permsRaw.allow_terminal;
        }
      }

      if (!sessionState.active) {
        resetLockGateSessionState(true);
        handleDisconnectState(state.lastEndedReason || '远控会话已断开', { reconnectLabel: '重新连接' });
        return;
      }

      if (sessionState.phase === 'reconnecting') {
        resetLockGateSessionState(false);
        var recMsg =
          '连接中断，正在自动重连 (' +
          (sessionState.reconnectingAttempt || 1) +
          '/' +
          (sessionState.reconnectingMax || 8) +
          ')…';
        handleDisconnectState(recMsg, { reconnectLabel: '立即重试' });
        return;
      }

      state.lastEndedReason = '';

      if (sessionState.watchOnly) {
        syncLockGateUi();
        handleDisconnectState('当前为只读观看模式，无法使用远程终端', { showNotice: false });
        return;
      }

      if (terminalLockState.allowTerminal === false) {
        syncLockGateUi();
        handleDisconnectState('远程终端仅限本人账号使用，当前为他人协助会话', {
          showNotice: state.viewMode === 'terminal'
        });
        return;
      }

      if (!sessionState.connected) {
        syncLockGateUi();
        if (state.viewMode === 'list') ctx.sessions.renderManagerView();
        else ctx.sessions.syncLiveChrome();
        return;
      }

      ctx.sessions.hideNotice();
      fetchTerminalLockState().then(function () {
        if (!wasReady && isSessionReady()) {
          ctx.sessions.resetSessionTimer();
          ctx.sessions.refreshSessionList();
          if (state.viewMode === 'terminal' && state.activeTermId != null) {
            ctx.sessions.openSessionTerminal(state.activeTermId);
          }
          maybeAutoRestoreRemoteFont();
        }
        if (state.viewMode === 'list') ctx.sessions.renderManagerView();
        else ctx.sessions.syncLiveChrome();
      });
    }

    function handleSessionUpdate(upd) {
      if (!upd || !upd.kind) return;
      var sessionState = state.sessionState;
      var terminalLockState = state.terminalLockState;
      state.initialSessionLoaded = true;
      var data = upd.data || {};
      if (upd.kind === 'tool_permissions_updated') {
        if (typeof data.allow_terminal === 'boolean') {
          terminalLockState.allowTerminal = data.allow_terminal;
        } else if (typeof data.allowTerminal === 'boolean') {
          terminalLockState.allowTerminal = data.allowTerminal;
        }
        if (terminalLockState.allowTerminal === false) {
          state.sessions = [];
          handleDisconnectState('远程终端仅限本人账号使用，当前为他人协助会话', {
            showNotice: state.viewMode === 'terminal'
          });
        }
        syncLockGateUi();
        if (state.viewMode === 'list') ctx.sessions.renderManagerView();
        else ctx.sessions.syncLiveChrome();
        return;
      }
      if (upd.kind === 'tool_permission_denied') {
        if (data && data.channel === 2) {
          terminalLockState.allowTerminal = false;
          syncLockGateUi();
          ctx.xterm.showToast('远程终端仅限本人账号使用');
          if (state.viewMode === 'list') ctx.sessions.renderManagerView();
          else ctx.sessions.syncLiveChrome();
        }
        return;
      }
      if (upd.kind === 'terminal_lock_state') {
        var prevUnlocked = terminalLockState.unlocked;
        state.lockStateSeq += 1;
        terminalLockState.pending = false;
        terminalLockState.required = Boolean(data.required);
        terminalLockState.unlocked = Boolean(data.unlocked);
        terminalLockState.username = data.username ? String(data.username) : '';
        var retryLockSecs = Number(data.retry_after_secs || 0);
        if (retryLockSecs > 0) setLockCooldown(retryLockSecs);
        if (!terminalLockState.required || terminalLockState.unlocked) {
          terminalLockState.submitting = false;
          terminalLockState.autoInFlight = false;
          setLockError('');
          if (dom.lockPasswordEl) dom.lockPasswordEl.value = '';
        }
        syncLockGateUi();
        if (!terminalLockState.required || terminalLockState.unlocked) {
          if (!prevUnlocked && isSessionReady()) {
            ctx.sessions.refreshSessionList();
            if (state.viewMode === 'terminal' && state.activeTermId != null) {
              var curTab = ctx.sessions.getActiveTab();
              if (!curTab || (!curTab.connected && !curTab.opening)) {
                ctx.sessions.openSessionTerminal(state.activeTermId);
              }
            }
            maybeAutoRestoreRemoteFont();
          }
        } else {
          Object.keys(state.tabByTermId).forEach(function (k) {
            if (state.tabByTermId[k]) state.tabByTermId[k].opening = false;
          });
          fetchTerminalLockState();
        }
        if (state.viewMode === 'list') ctx.sessions.renderManagerView();
        else ctx.sessions.syncLiveChrome();
        return;
      }
      if (upd.kind === 'terminal_unlock_result') {
        var wasAuto = terminalLockState.autoInFlight;
        state.lockStateSeq += 1;
        terminalLockState.submitting = false;
        terminalLockState.autoInFlight = false;
        var resRetrySecs = Number(data.retry_after_secs || 0);
        if (resRetrySecs > 0) setLockCooldown(resRetrySecs);
        if (data.ok) {
          terminalLockState.pending = false;
          terminalLockState.required = false;
          terminalLockState.unlocked = true;
          terminalLockState.autoAttempted = false;
          if (dom.lockPasswordEl) dom.lockPasswordEl.value = '';
          setLockError('');
          syncLockGateUi();
          ctx.xterm.showToast('系统密码验证通过');
          fetchTerminalLockState();
          ctx.sessions.refreshSessionList();
          maybeAutoRestoreRemoteFont();
          if (state.viewMode === 'terminal' && state.activeTermId != null) {
            var activeTab = ctx.sessions.getActiveTab();
            if (!activeTab || (!activeTab.connected && !activeTab.opening)) {
              ctx.sessions.openSessionTerminal(state.activeTermId);
            } else {
              ctx.sessions.focusTerminal();
            }
          }
        } else {
          if (wasAuto) {
            terminalLockState.hasSavedPassword = false;
            setLockError('已保存的系统密码已失效，请重新输入');
          } else {
            setLockError(data.error ? String(data.error) : '系统密码错误，请重试');
          }
          syncLockGateUi();
          if (dom.lockPasswordEl) {
            dom.lockPasswordEl.focus();
            dom.lockPasswordEl.select();
          }
        }
        return;
      }
      if (upd.kind === 'connecting') {
        sessionState.active = true;
        sessionState.connected = false;
        sessionState.phase = 'connecting';
        state.lastEndedReason = '';
        if (data.device_name || data.device) {
          sessionState.deviceName = String(data.device_name || data.device);
        }
        if (state.viewMode === 'list') ctx.sessions.renderManagerView();
        else ctx.sessions.syncLiveChrome();
        return;
      }
      if (upd.kind === 'reconnecting') {
        sessionState.active = true;
        sessionState.connected = false;
        sessionState.phase = 'reconnecting';
        resetLockGateSessionState(false);
        sessionState.reconnectingAttempt = Number(data.attempt) || 1;
        sessionState.reconnectingMax = Number(data.max_attempts || data.maxAttempts) || 8;
        sessionState.reconnectingReason = data.reason ? String(data.reason) : '';
        var recMsg =
          '连接中断，正在自动重连 (' +
          sessionState.reconnectingAttempt +
          '/' +
          sessionState.reconnectingMax +
          ')…';
        handleDisconnectState(recMsg, { reconnectLabel: '立即重试' });
        return;
      }
      if (upd.kind === 'ended') {
        var reason = (data && data.reason) || '远控会话已断开';
        state.lastEndedReason = reason;
        sessionState.active = false;
        sessionState.connected = false;
        sessionState.watchOnly = false;
        sessionState.phase = 'ended';
        resetLockGateSessionState(true);
        handleDisconnectState(reason, { reconnectLabel: '重新连接' });
        return;
      }
      if (upd.kind === 'negotiated') {
        var wasReady = isSessionReady();
        state.lastEndedReason = '';
        sessionState.active = true;
        sessionState.connected = true;
        sessionState.phase = 'connected';
        if (typeof data.watch_only === 'boolean') {
          sessionState.watchOnly = data.watch_only;
        }
        if (data.device_name || data.device) {
          sessionState.deviceName = String(data.device_name || data.device);
        }
        if (sessionState.watchOnly) {
          syncLockGateUi();
          handleDisconnectState('当前为只读观看模式，无法使用远程终端', { showNotice: false });
          return;
        }
        ctx.sessions.hideNotice();
        fetchTerminalLockState().then(function () {
          if (!wasReady && isSessionReady()) {
            ctx.sessions.resetSessionTimer();
            ctx.sessions.refreshSessionList();
            if (state.viewMode === 'terminal' && state.activeTermId != null) {
              ctx.sessions.openSessionTerminal(state.activeTermId);
            }
            maybeAutoRestoreRemoteFont();
          }
          if (state.viewMode === 'list') ctx.sessions.renderManagerView();
          else ctx.sessions.syncLiveChrome();
        });
      }
    }

    ctx.events = {
      isSessionReady: isSessionReady,
      syncLockGateUi: syncLockGateUi,
      resetLockGateSessionState: resetLockGateSessionState,
      fetchTerminalLockState: fetchTerminalLockState,
      handleTerminalEvent: handleTerminalEvent,
      handleDisconnectState: handleDisconnectState,
      maybeAutoRestoreRemoteFont: maybeAutoRestoreRemoteFont,
      applySessionInfo: applySessionInfo,
      handleSessionUpdate: handleSessionUpdate
    };
  }

  ns.initEvents = initEvents;
})();
