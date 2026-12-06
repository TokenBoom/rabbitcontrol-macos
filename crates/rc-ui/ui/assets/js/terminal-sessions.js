/* terminal-sessions.js —— W3 终端会话管理列表、多标签、计时器、「...」菜单与重命名弹窗 */
(function () {
  'use strict';

  var ns = (globalThis.__rcTerminal = globalThis.__rcTerminal || {});

  function initSessions(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var Api = ctx.Api;

    var MAX_SESSIONS = ns.MAX_SESSIONS;
    var formatHms = ns.formatHms;
    var formatSessionTime = ns.formatSessionTime;
    var validateSessionName = ns.validateSessionName;
    var createMoreIconSvg = ns.createMoreIconSvg;
    var errMessage = ns.errMessage;

    function removePendingOpenKind(kind) {
      var idx = state.pendingOpenKinds.indexOf(kind);
      if (idx !== -1) state.pendingOpenKinds.splice(idx, 1);
    }

    function findSession(termId) {
      for (var i = 0; i < state.sessions.length; i += 1) {
        if (state.sessions[i].termId === termId) return state.sessions[i];
      }
      return null;
    }

    function upsertSession(rec) {
      if (!rec || rec.termId == null) return null;
      var existing = findSession(rec.termId);
      if (existing) {
        if (rec.name) existing.name = String(rec.name);
        if (rec.title) existing.title = String(rec.title);
        if (rec.cwd) existing.cwd = String(rec.cwd);
        if (rec.createdAtUnixSec) existing.createdAtUnixSec = Number(rec.createdAtUnixSec);
        if (rec.cols) existing.cols = Number(rec.cols);
        if (rec.rows) existing.rows = Number(rec.rows);
        if (typeof rec.attached === 'boolean') existing.attached = rec.attached;
        return existing;
      }
      var item = {
        termId: Number(rec.termId),
        name: String(rec.name || 'session' + rec.termId),
        title: String(rec.title || ''),
        cwd: String(rec.cwd || ''),
        createdAtUnixSec: Number(rec.createdAtUnixSec || 0),
        cols: Number(rec.cols || 80),
        rows: Number(rec.rows || 24),
        attached: Boolean(rec.attached)
      };
      state.sessions.push(item);
      state.sessions.sort(function (a, b) {
        if (a.createdAtUnixSec !== b.createdAtUnixSec) {
          return a.createdAtUnixSec - b.createdAtUnixSec;
        }
        return a.termId - b.termId;
      });
      return item;
    }

    function ensureTab(termId) {
      var key = String(termId);
      var existing = state.tabByTermId[key];
      if (existing) return existing;
      var sess = findSession(termId);
      var tab = {
        termId: Number(termId),
        name: sess ? sess.name : 'session' + termId,
        opening: false,
        connected: false,
        disconnectNoticed: false,
        title: sess ? sess.title : '',
        cwd: sess ? sess.cwd : ''
      };
      state.tabByTermId[key] = tab;
      return tab;
    }

    function getActiveTab() {
      if (state.activeTermId == null) return null;
      return state.tabByTermId[String(state.activeTermId)] || null;
    }

    /* ── 独立计时器 ─────────────────────────────────────────── */

    function syncTimerRunning() {
      var tab = getActiveTab();
      var running = Boolean(state.viewMode === 'terminal' && tab && tab.connected);
      if (running && !state.timerHandle) {
        state.timerHandle = window.setInterval(function () {
          state.elapsedSec += 1;
          if (dom.timerEl) dom.timerEl.textContent = formatHms(state.elapsedSec);
        }, 1000);
      } else if (!running && state.timerHandle) {
        window.clearInterval(state.timerHandle);
        state.timerHandle = 0;
      }
    }

    function resetSessionTimer() {
      if (state.timerHandle) {
        window.clearInterval(state.timerHandle);
        state.timerHandle = 0;
      }
      state.elapsedSec = 0;
      if (dom.timerEl) dom.timerEl.textContent = '00:00:00';
    }

    /* ── 视图切换与会话管理列表渲染 ─────────────────────────── */

    function setView(nextView) {
      state.viewMode = nextView === 'terminal' ? 'terminal' : 'list';
      dom.winEl.setAttribute('data-view', state.viewMode);
      if (state.viewMode === 'terminal') {
        dom.listViewEl.hidden = true;
        dom.liveViewEl.hidden = false;
        if (dom.backBtn) dom.backBtn.hidden = false;
        ctx.xterm.mountXtermIfNeeded();
        syncLiveChrome();
        window.requestAnimationFrame(function () {
          ctx.xterm.computeAndFitGrid(false);
        });
      } else {
        dom.liveViewEl.hidden = true;
        dom.listViewEl.hidden = false;
        if (dom.backBtn) dom.backBtn.hidden = true;
        syncTimerRunning();
        renderManagerView();
      }
    }

    function triggerSessionReconnect() {
      if (!IS_TAURI) {
        ctx.xterm.showToast('正在尝试重新连接…（预览）');
        return;
      }
      var sessionState = state.sessionState;
      var fn =
        typeof Bridge.triggerReconnectNow === 'function'
          ? Bridge.triggerReconnectNow
          : typeof Bridge.reconnectLastSession === 'function'
            ? Bridge.reconnectLastSession
            : null;
      if (!fn) {
        ctx.xterm.showToast('当前版本暂不支持自动重连，请从主窗口重新连接');
        return;
      }
      sessionState.active = true;
      sessionState.connected = false;
      sessionState.phase = 'connecting';
      state.lastEndedReason = '';
      if (state.viewMode === 'list') {
        renderManagerView();
      } else {
        hideNotice();
        syncLiveChrome();
      }
      ctx.xterm.showToast('正在重新连接…');
      fn().catch(function (err) {
        var msg = errMessage(err, '重新连接失败');
        sessionState.active = false;
        sessionState.connected = false;
        sessionState.phase = 'ended';
        state.lastEndedReason = msg;
        ctx.events.handleDisconnectState(msg);
        ctx.xterm.showToast(msg);
      });
    }

    function ensureMgrBanner() {
      if (state.mgrBannerEl || !dom.listViewEl) return state.mgrBannerEl;
      var box = document.createElement('div');
      box.className = 'tm-mgr-banner';
      box.hidden = true;

      var txt = document.createElement('span');
      txt.className = 'tm-mgr-banner__text';
      box.appendChild(txt);

      var btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'tm-btn-light tm-btn-light--primary';
      btn.textContent = '重新连接';
      btn.addEventListener('click', function () {
        triggerSessionReconnect();
      });
      box.appendChild(btn);

      if (dom.sessionListEl && dom.sessionListEl.parentNode === dom.listViewEl) {
        dom.listViewEl.insertBefore(box, dom.sessionListEl);
      } else {
        dom.listViewEl.appendChild(box);
      }
      state.mgrBannerEl = box;
      state.mgrBannerTextEl = txt;
      state.mgrBannerBtnEl = btn;
      return state.mgrBannerEl;
    }

    function syncMgrBanner() {
      var banner = ensureMgrBanner();
      var sessionState = state.sessionState;
      if (!banner || !state.mgrBannerTextEl || !state.mgrBannerBtnEl) return;
      if (!IS_TAURI || !state.initialSessionLoaded || ctx.events.isSessionReady() || sessionState.watchOnly) {
        banner.hidden = true;
        return;
      }
      if (sessionState.phase === 'reconnecting') {
        var attempt = sessionState.reconnectingAttempt || 1;
        var max = sessionState.reconnectingMax || 8;
        var detail = sessionState.reconnectingReason ? '（' + sessionState.reconnectingReason + '）' : '';
        state.mgrBannerTextEl.textContent =
          '连接中断，正在自动重连 (' + attempt + '/' + max + ')…' + detail;
        state.mgrBannerBtnEl.textContent = '立即重试';
        banner.hidden = false;
        return;
      }
      if (sessionState.active && !sessionState.connected) {
        banner.hidden = true;
        return;
      }
      if (!sessionState.active) {
        state.mgrBannerTextEl.textContent = state.lastEndedReason || '远控连接已断开';
        state.mgrBannerBtnEl.textContent = '重新连接';
        banner.hidden = false;
        return;
      }
      banner.hidden = true;
    }

    function renderManagerView() {
      var sessionState = state.sessionState;
      var terminalLockState = state.terminalLockState;
      if (dom.deviceNameEl) {
        dom.deviceNameEl.textContent = sessionState.deviceName || '远程设备';
      }

      var ready = ctx.events.isSessionReady();
      if (dom.mgrDotEl && dom.mgrStatusTextEl) {
        dom.mgrDotEl.classList.remove('is-online', 'is-warning');
        if (terminalLockState.allowTerminal === false && sessionState.active) {
          dom.mgrDotEl.classList.add('is-warning');
          dom.mgrStatusTextEl.textContent = '仅限本人使用';
        } else if (ready) {
          dom.mgrDotEl.classList.add('is-online');
          dom.mgrStatusTextEl.textContent = '已连接';
        } else if (sessionState.watchOnly) {
          dom.mgrDotEl.classList.add('is-warning');
          dom.mgrStatusTextEl.textContent = '只读观看模式';
        } else if (sessionState.phase === 'reconnecting') {
          dom.mgrDotEl.classList.add('is-warning');
          dom.mgrStatusTextEl.textContent =
            '自动重连中 (' +
            (sessionState.reconnectingAttempt || 1) +
            '/' +
            (sessionState.reconnectingMax || 8) +
            ')…';
        } else if (sessionState.active && !sessionState.connected) {
          dom.mgrDotEl.classList.add('is-warning');
          dom.mgrStatusTextEl.textContent = '正在建立安全连接…';
        } else if (!state.initialSessionLoaded) {
          dom.mgrStatusTextEl.textContent = '连接中…';
        } else {
          dom.mgrStatusTextEl.textContent = '未连接';
        }
      }

      syncMgrBanner();

      if (dom.titleEl && state.viewMode === 'list') {
        var listDevSuffix = sessionState.deviceName ? ' · ' + sessionState.deviceName : '';
        dom.titleEl.textContent = '终端远控';
        document.title = '终端远控' + listDevSuffix + ' — RabbitControl';
      }

      if (dom.createBtn) {
        dom.createBtn.disabled =
          !ready ||
          state.bgCreating ||
          state.sessions.length >= MAX_SESSIONS ||
          (terminalLockState.required && !terminalLockState.unlocked);
        dom.createBtn.textContent = state.bgCreating ? '创建中…' : '创建会话';
      }

      if (!dom.sessionListEl || !dom.emptyStateEl) return;
      dom.sessionListEl.textContent = '';

      if (!state.sessions.length) {
        dom.sessionListEl.hidden = true;
        dom.emptyStateEl.hidden = false;
        if (dom.emptyTextEl) {
          if (terminalLockState.allowTerminal === false && sessionState.active) {
            dom.emptyTextEl.textContent = '远程终端仅限本人账号使用，当前为他人协助会话';
          } else if (sessionState.watchOnly) {
            dom.emptyTextEl.textContent = '当前为只读观看模式，无法管理或打开远程终端';
          } else if (sessionState.phase === 'reconnecting') {
            dom.emptyTextEl.textContent =
              '连接中断，正在自动重连 (' +
              (sessionState.reconnectingAttempt || 1) +
              '/' +
              (sessionState.reconnectingMax || 8) +
              ')…';
          } else if (sessionState.active && !sessionState.connected) {
            dom.emptyTextEl.textContent = '正在建立安全连接，请稍候…';
          } else if (!state.initialSessionLoaded) {
            dom.emptyTextEl.textContent = '正在检查远控连接状态…';
          } else if (!sessionState.active) {
            dom.emptyTextEl.textContent = state.lastEndedReason || '远控会话未连接，可点击上方「重新连接」恢复';
          } else {
            dom.emptyTextEl.textContent = '暂无运行中的终端会话，点击右上角「创建会话」开始';
          }
        }
        return;
      }

      dom.emptyStateEl.hidden = true;
      dom.sessionListEl.hidden = false;

      var frag = document.createDocumentFragment();
      state.sessions.forEach(function (sess) {
        var card = document.createElement('div');
        card.className = 'tm-session-card';
        card.setAttribute('role', 'listitem');
        card.setAttribute('data-term-id', String(sess.termId));

        var meta = document.createElement('div');
        meta.className = 'tm-session-card__meta';

        var nameRow = document.createElement('div');
        nameRow.className = 'tm-session-card__name-row';

        var nameEl = document.createElement('span');
        nameEl.className = 'tm-session-card__name';
        nameEl.textContent = sess.name || 'session' + sess.termId;
        nameRow.appendChild(nameEl);
        meta.appendChild(nameRow);

        var timeText = formatSessionTime(sess.createdAtUnixSec);
        if (timeText) {
          var timeEl = document.createElement('span');
          timeEl.className = 'tm-session-card__time';
          timeEl.textContent = timeText;
          meta.appendChild(timeEl);
        }

        var actions = document.createElement('div');
        actions.className = 'tm-session-card__actions';

        var openBtn = document.createElement('button');
        openBtn.type = 'button';
        openBtn.className = 'tm-card-open-btn';
        openBtn.textContent = '打开终端';
        openBtn.disabled = !ready;
        openBtn.addEventListener('click', function () {
          openSessionTerminal(sess.termId);
        });
        actions.appendChild(openBtn);

        var moreBtn = document.createElement('button');
        moreBtn.type = 'button';
        moreBtn.className = 'tm-card-more-btn';
        moreBtn.setAttribute('aria-label', '会话操作');
        moreBtn.setAttribute('aria-haspopup', 'menu');
        moreBtn.setAttribute('aria-expanded', 'false');
        moreBtn.disabled = !ready;
        moreBtn.appendChild(createMoreIconSvg());
        moreBtn.addEventListener('click', function (ev) {
          ev.stopPropagation();
          toggleMoreMenu(moreBtn, sess.termId);
        });
        actions.appendChild(moreBtn);

        card.appendChild(meta);
        card.appendChild(actions);
        frag.appendChild(card);
      });
      dom.sessionListEl.appendChild(frag);
    }

    /* ── 「...」浮层菜单与重命名弹窗 ─────────────────────────── */

    function closeMoreMenu() {
      if (dom.moreMenuEl) dom.moreMenuEl.hidden = true;
      if (state.menuAnchorBtn) {
        state.menuAnchorBtn.setAttribute('aria-expanded', 'false');
        state.menuAnchorBtn = null;
      }
      state.menuTargetTermId = null;
    }

    function toggleMoreMenu(anchorBtn, termId) {
      if (!dom.moreMenuEl) return;
      if (!dom.moreMenuEl.hidden && state.menuTargetTermId === termId && state.menuAnchorBtn === anchorBtn) {
        closeMoreMenu();
        return;
      }
      closeMoreMenu();
      state.menuTargetTermId = termId;
      state.menuAnchorBtn = anchorBtn;
      anchorBtn.setAttribute('aria-expanded', 'true');

      dom.moreMenuEl.hidden = false;
      var anchorRect = anchorBtn.getBoundingClientRect();
      var menuW = dom.moreMenuEl.offsetWidth || 128;
      var menuH = dom.moreMenuEl.offsetHeight || 72;
      var left = Math.max(8, Math.min(window.innerWidth - menuW - 8, anchorRect.right - menuW));
      var top = anchorRect.bottom + 6;
      if (top + menuH > window.innerHeight - 8) {
        top = Math.max(8, anchorRect.top - menuH - 6);
      }
      dom.moreMenuEl.style.left = Math.round(left) + 'px';
      dom.moreMenuEl.style.top = Math.round(top) + 'px';
    }

    function openRenameModal(termId) {
      var sess = findSession(termId);
      if (!sess || !dom.renameBackdropEl || !dom.renameInputEl) return;
      closeMoreMenu();
      state.renameTargetTermId = termId;
      state.renameInFlight = false;
      if (dom.renameErrorEl) {
        dom.renameErrorEl.textContent = '';
        dom.renameErrorEl.hidden = true;
      }
      if (dom.renameConfirmBtn) dom.renameConfirmBtn.disabled = false;
      dom.renameInputEl.value = sess.name || '';
      dom.renameBackdropEl.hidden = false;
      window.setTimeout(function () {
        dom.renameInputEl.focus();
        dom.renameInputEl.select();
      }, 0);
    }

    function closeRenameModal() {
      state.renameTargetTermId = null;
      state.renameInFlight = false;
      if (dom.renameBackdropEl) dom.renameBackdropEl.hidden = true;
      if (dom.renameErrorEl) {
        dom.renameErrorEl.textContent = '';
        dom.renameErrorEl.hidden = true;
      }
      if (state.viewMode === 'terminal') {
        focusTerminal();
      }
    }

    function terminateSession(termId) {
      closeMoreMenu();
      if (!ctx.events.isSessionReady()) {
        ctx.xterm.showToast('当前会话未连接，无法终止远端终端');
        return;
      }
      Api.close(termId).catch(function (err) {
        ctx.xterm.showToast(errMessage(err, '终止会话失败'));
      });
    }

    if (dom.menuRenameBtn) {
      dom.menuRenameBtn.addEventListener('click', function () {
        if (state.menuTargetTermId != null) {
          openRenameModal(state.menuTargetTermId);
        }
      });
    }

    if (dom.menuTerminateBtn) {
      dom.menuTerminateBtn.addEventListener('click', function () {
        if (state.menuTargetTermId != null) {
          terminateSession(state.menuTargetTermId);
        }
      });
    }

    if (dom.renameCancelBtn) {
      dom.renameCancelBtn.addEventListener('click', closeRenameModal);
    }

    if (dom.renameBackdropEl) {
      dom.renameBackdropEl.addEventListener('mousedown', function (ev) {
        if (ev.target === dom.renameBackdropEl) {
          closeRenameModal();
        }
      });
      dom.renameBackdropEl.addEventListener('keydown', function (ev) {
        ev.stopPropagation();
        if (ev.key === 'Escape') {
          ev.preventDefault();
          closeRenameModal();
        }
      });
    }

    if (dom.renameFormEl) {
      dom.renameFormEl.addEventListener('submit', function (ev) {
        ev.preventDefault();
        if (state.renameTargetTermId == null || state.renameInFlight) return;
        var check = validateSessionName(dom.renameInputEl ? dom.renameInputEl.value : '');
        if (!check.ok) {
          if (dom.renameErrorEl) {
            dom.renameErrorEl.textContent = check.error;
            dom.renameErrorEl.hidden = false;
          }
          return;
        }
        var targetId = state.renameTargetTermId;
        state.renameInFlight = true;
        if (dom.renameConfirmBtn) dom.renameConfirmBtn.disabled = true;
        if (dom.renameErrorEl) {
          dom.renameErrorEl.textContent = '';
          dom.renameErrorEl.hidden = true;
        }
        Api.rename(targetId, check.name).catch(function (err) {
          state.renameInFlight = false;
          if (dom.renameConfirmBtn) dom.renameConfirmBtn.disabled = false;
          if (dom.renameErrorEl) {
            dom.renameErrorEl.textContent = errMessage(err, '重命名失败');
            dom.renameErrorEl.hidden = false;
          }
        });
      });
    }

    document.addEventListener('mousedown', function (ev) {
      if (dom.moreMenuEl && !dom.moreMenuEl.hidden) {
        if (
          !dom.moreMenuEl.contains(ev.target) &&
          !(state.menuAnchorBtn && state.menuAnchorBtn.contains(ev.target))
        ) {
          closeMoreMenu();
        }
      }
    });

    document.addEventListener('keydown', function (ev) {
      if (ev.key === 'Escape' && dom.moreMenuEl && !dom.moreMenuEl.hidden) {
        closeMoreMenu();
      }
    });

    dom.listViewEl.addEventListener('scroll', closeMoreMenu);
    window.addEventListener('resize', closeMoreMenu);

    /* ── 视图 2（交互终端）UI 同步 ─────────────────────────── */

    function setStatus(kind, text) {
      if (dom.statusTextEl) dom.statusTextEl.textContent = text;
      if (dom.statusDotEl) {
        dom.statusDotEl.classList.toggle('is-online', kind === 'online');
        dom.statusDotEl.classList.toggle('is-error', kind === 'error');
      }
    }

    function showNotice(message, showReconnect) {
      if (dom.noticeTextEl) dom.noticeTextEl.textContent = message;
      if (dom.noticeEl) dom.noticeEl.hidden = false;
      if (dom.noticeReconnectBtn) dom.noticeReconnectBtn.hidden = showReconnect === false;
      if (dom.reconnectBtn) dom.reconnectBtn.hidden = showReconnect === false;
    }

    function hideNotice() {
      if (dom.noticeEl) dom.noticeEl.hidden = true;
    }

    function renderLiveTabs() {
      var terminalLockState = state.terminalLockState;
      if (dom.tabsWrapEl) {
        dom.tabsWrapEl.hidden = false;
      }
      if (dom.tabListEl) {
        dom.tabListEl.textContent = '';
        state.sessions.forEach(function (sess) {
          var isActive = sess.termId === state.activeTermId;
          var btn = document.createElement('button');
          btn.type = 'button';
          btn.className = 'tm-tab' + (isActive ? ' is-active' : '');
          btn.setAttribute('role', 'tab');
          btn.setAttribute('aria-selected', isActive ? 'true' : 'false');

          var labelSpan = document.createElement('span');
          labelSpan.className = 'tm-tab__title';
          labelSpan.textContent = sess.name || 'session' + sess.termId;
          btn.appendChild(labelSpan);

          btn.addEventListener('click', function () {
            openSessionTerminal(sess.termId);
          });
          dom.tabListEl.appendChild(btn);
        });
      }
      if (dom.newTabBtn) {
        dom.newTabBtn.disabled =
          !ctx.events.isSessionReady() ||
          state.attachCreating ||
          state.sessions.length >= MAX_SESSIONS ||
          (terminalLockState.required && !terminalLockState.unlocked);
      }
    }

    function syncLiveChrome() {
      if (state.viewMode !== 'terminal') return;
      var sessionState = state.sessionState;
      var sess = state.activeTermId != null ? findSession(state.activeTermId) : null;
      var tab = getActiveTab();
      var devSuffix = sessionState.deviceName ? ' · ' + sessionState.deviceName : '';
      var displayName = (sess && sess.name) || (tab && (tab.name || tab.title)) || '终端远控';

      if (dom.titleEl) {
        dom.titleEl.textContent = displayName + devSuffix;
        document.title = displayName + devSuffix + ' — RabbitControl';
      }

      if (dom.liveMoreBtn) {
        dom.liveMoreBtn.hidden = !sess || !ctx.events.isSessionReady();
      }

      if (!tab) {
        if (dom.cwdEl) dom.cwdEl.hidden = true;
        if (state.pendingAttachViewTarget) {
          setStatus('connecting', '创建中…' + devSuffix);
        } else {
          setStatus('error', ctx.events.isSessionReady() ? '未选择终端' : '未连接');
        }
        if (dom.reconnectBtn) dom.reconnectBtn.hidden = true;
        renderLiveTabs();
        syncTimerRunning();
        return;
      }

      if (dom.cwdEl) {
        if (tab.cwd) {
          dom.cwdEl.textContent = tab.cwd;
          dom.cwdEl.hidden = false;
        } else {
          dom.cwdEl.hidden = true;
        }
      }

      if (tab.opening) {
        setStatus('connecting', '附着中…' + devSuffix);
        if (dom.reconnectBtn) dom.reconnectBtn.hidden = true;
      } else if (tab.connected) {
        setStatus('online', '已连接' + devSuffix);
        if (dom.reconnectBtn) dom.reconnectBtn.hidden = true;
      } else if (sessionState.phase === 'reconnecting') {
        setStatus(
          'connecting',
          '自动重连中 (' +
            (sessionState.reconnectingAttempt || 1) +
            '/' +
            (sessionState.reconnectingMax || 8) +
            ')…'
        );
        if (dom.reconnectBtn) {
          dom.reconnectBtn.textContent = '立即重试';
          dom.reconnectBtn.hidden = false;
        }
      } else if (sessionState.active && !sessionState.connected) {
        setStatus('connecting', '正在建立安全连接…' + devSuffix);
        if (dom.reconnectBtn) dom.reconnectBtn.hidden = true;
      } else {
        setStatus('error', '未连接' + devSuffix);
        var noticeBlocksReconnect = Boolean(
          dom.noticeEl && !dom.noticeEl.hidden && dom.noticeReconnectBtn && dom.noticeReconnectBtn.hidden
        );
        if (dom.reconnectBtn) {
          dom.reconnectBtn.textContent = ctx.events.isSessionReady() ? '重新附着' : '重新连接';
          dom.reconnectBtn.hidden = sessionState.watchOnly || noticeBlocksReconnect;
        }
      }

      renderLiveTabs();
      syncTimerRunning();
    }

    function focusTerminal() {
      if (state.viewMode !== 'terminal' || ctx.xterm.isAnyModalOpen()) return;
      var t = ctx.xterm.mountXtermIfNeeded();
      if (t) {
        t.focus();
      }
    }

    dom.screenEl.addEventListener('mousedown', function () {
      if (state.viewMode === 'terminal' && !ctx.xterm.isAnyModalOpen()) {
        window.setTimeout(focusTerminal, 0);
      }
    });

    /* ── 会话创建 / 打开终端 / 返回列表 / 切换动作 ───────────── */

    function finishBgCreate() {
      state.bgCreating = false;
      window.clearTimeout(state.bgCreateTimer);
      state.bgCreateTimer = 0;
    }

    function finishAttachCreate() {
      state.attachCreating = false;
      window.clearTimeout(state.attachCreateTimer);
      state.attachCreateTimer = 0;
    }

    function createBackgroundSession() {
      var sessionState = state.sessionState;
      if (!ctx.events.isSessionReady()) {
        ctx.xterm.showToast(sessionState.watchOnly ? '只读模式下无法创建会话' : '请先建立远控连接');
        return;
      }
      if (state.sessions.length >= MAX_SESSIONS) {
        ctx.xterm.showToast('最多支持同时运行 ' + MAX_SESSIONS + ' 个后台终端会话');
        return;
      }
      if (state.bgCreating) return;

      closeMoreMenu();
      state.bgCreating = true;
      state.pendingOpenKinds.push('bg');
      window.clearTimeout(state.bgCreateTimer);
      state.bgCreateTimer = window.setTimeout(function () {
        removePendingOpenKind('bg');
        finishBgCreate();
        renderManagerView();
      }, 6000);
      renderManagerView();

      Api.open(80, 24, null, false).catch(function (err) {
        removePendingOpenKind('bg');
        finishBgCreate();
        ctx.xterm.showToast(errMessage(err, '创建终端会话失败'));
        renderManagerView();
      });
    }

    function openAndAttachNewSession() {
      if (!ctx.events.isSessionReady() || state.attachCreating || state.sessions.length >= MAX_SESSIONS) return;
      closeMoreMenu();

      if (state.activeTermId != null) {
        var prevTab = state.tabByTermId[String(state.activeTermId)];
        if (prevTab) {
          prevTab.connected = false;
          prevTab.opening = false;
        }
        var detachOldId = state.activeTermId;
        state.activeTermId = null;
        Api.detach(detachOldId).catch(function () {});
      }

      state.attachCreating = true;
      state.pendingAttachViewTarget = true;
      state.pendingOpenKinds.push('attach');
      window.clearTimeout(state.attachCreateTimer);
      state.attachCreateTimer = window.setTimeout(function () {
        removePendingOpenKind('attach');
        finishAttachCreate();
        state.pendingAttachViewTarget = false;
        syncLiveChrome();
      }, 6000);

      hideNotice();
      setView('terminal');
      ctx.xterm.resetXtermView();
      var grid = ctx.xterm.computeAndFitGrid(false);

      Api.open(grid.cols, grid.rows, null, true).catch(function (err) {
        removePendingOpenKind('attach');
        finishAttachCreate();
        state.pendingAttachViewTarget = false;
        ctx.xterm.showToast(errMessage(err, '新建终端失败'));
        if (state.viewMode === 'terminal') syncLiveChrome();
        else renderManagerView();
      });
    }

    function openSessionTerminal(termId) {
      var sessionState = state.sessionState;
      closeMoreMenu();
      if (!ctx.events.isSessionReady()) {
        ctx.xterm.showToast(sessionState.watchOnly ? '只读模式下无法打开远程终端' : '请先建立远控连接');
        return;
      }

      var targetId = Number(termId);
      var existingTab = state.tabByTermId[String(targetId)];
      if (
        state.activeTermId === targetId &&
        state.viewMode === 'terminal' &&
        existingTab &&
        (existingTab.connected || existingTab.opening)
      ) {
        focusTerminal();
        return;
      }

      state.pendingAttachViewTarget = false;

      var prevId = state.activeTermId;
      if (prevId != null && prevId !== targetId) {
        var prevTab = state.tabByTermId[String(prevId)];
        if (prevTab) {
          prevTab.connected = false;
          prevTab.opening = false;
        }
        Api.detach(prevId).catch(function () {});
      }

      state.activeTermId = targetId;
      var tab = ensureTab(state.activeTermId);
      tab.opening = true;
      tab.connected = false;
      tab.disconnectNoticed = false;
      hideNotice();

      setView('terminal');
      ctx.xterm.resetXtermView();
      var grid = ctx.xterm.computeAndFitGrid(false);

      var mySeq = ++state.attachSeq;
      Api.attach(state.activeTermId, grid.cols, grid.rows).catch(function (err) {
        if (mySeq !== state.attachSeq || state.activeTermId !== targetId) return;
        tab.opening = false;
        tab.connected = false;
        showNotice(errMessage(err, '附着远程终端失败'), ctx.events.isSessionReady());
        syncLiveChrome();
      });
    }

    function returnToListView() {
      closeMoreMenu();
      state.pendingAttachViewTarget = false;
      var detachId = state.activeTermId;
      if (detachId != null) {
        var tab = state.tabByTermId[String(detachId)];
        if (tab) {
          tab.opening = false;
          tab.connected = false;
        }
        state.activeTermId = null;
        if (ctx.events.isSessionReady()) {
          Api.detach(detachId).catch(function () {});
        }
      }
      setView('list');
      if (ctx.events.isSessionReady()) {
        Api.list().catch(function () {});
      }
    }

    function refreshSessionList() {
      if (!ctx.events.isSessionReady()) {
        renderManagerView();
        return;
      }
      Api.list().catch(function () {});
    }

    if (dom.createBtn) {
      dom.createBtn.addEventListener('click', createBackgroundSession);
    }
    if (dom.backBtn) {
      dom.backBtn.addEventListener('click', returnToListView);
    }
    if (dom.noticeBackBtn) {
      dom.noticeBackBtn.addEventListener('click', returnToListView);
    }
    if (dom.newTabBtn) {
      dom.newTabBtn.addEventListener('click', openAndAttachNewSession);
    }
    if (dom.liveMoreBtn) {
      dom.liveMoreBtn.addEventListener('click', function (ev) {
        ev.stopPropagation();
        if (state.activeTermId != null) {
          toggleMoreMenu(dom.liveMoreBtn, state.activeTermId);
        }
      });
    }

    function reattachCurrentSession() {
      if (!ctx.events.isSessionReady()) {
        triggerSessionReconnect();
        return;
      }
      if (state.activeTermId != null) {
        openSessionTerminal(state.activeTermId);
      } else {
        returnToListView();
      }
    }

    if (dom.reconnectBtn) {
      dom.reconnectBtn.addEventListener('click', reattachCurrentSession);
    }
    if (dom.noticeReconnectBtn) {
      dom.noticeReconnectBtn.addEventListener('click', reattachCurrentSession);
    }

    ctx.sessions = {
      findSession: findSession,
      upsertSession: upsertSession,
      ensureTab: ensureTab,
      getActiveTab: getActiveTab,
      syncTimerRunning: syncTimerRunning,
      resetSessionTimer: resetSessionTimer,
      setView: setView,
      renderManagerView: renderManagerView,
      closeMoreMenu: closeMoreMenu,
      closeRenameModal: closeRenameModal,
      showNotice: showNotice,
      hideNotice: hideNotice,
      syncLiveChrome: syncLiveChrome,
      focusTerminal: focusTerminal,
      finishBgCreate: finishBgCreate,
      finishAttachCreate: finishAttachCreate,
      openSessionTerminal: openSessionTerminal,
      refreshSessionList: refreshSessionList,
      removePendingOpenKind: removePendingOpenKind
    };
  }

  ns.initSessions = initSessions;
})();
