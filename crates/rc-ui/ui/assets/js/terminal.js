/* terminal.js —— W3 终端远控管理器（亮色会话列表 + xterm.js 暗色交互终端，零 innerHTML）
 *
 * 模块加载顺序（由 terminal.html 维护）：
 *   1. terminal-mock.js     —— 常量、时间/名称/CSS/SVG 工具、createBrowserMockTransport
 *   2. terminal-xterm.js    —— xterm.js/FitAddon/Unicode11Addon 实例、快捷键、ResizeObserver 与 Toast
 *   3. terminal-fonts.js    —— 终端字体管理（本机/远程字体列表、下载加载、字号与偏好持久化）
 *   4. terminal-sessions.js —— 会话管理列表、多标签、计时器、「...」菜单、重命名弹窗与视图切换
 *   5. terminal-events.js   —— 系统锁屏门禁、远端事件流与会话状态同步处理
 *   6. terminal.js          —— 本入口编排器（DOM 缓存、共享状态、Bridge 监听与 init 启动）
 *
 * 架构与约束：
 *   - 视图 1（list）：展示远程设备状态、创建后台会话按钮与会话卡片列表（打开终端 / ... 重命名 & 终止会话）；
 *   - 视图 2（terminal）：基于离线内置 xterm.js（+ FitAddon + Unicode11Addon）的完整 VT100/xterm-256color/
 *     TrueColor 终端模拟器，原生兼容 agy / vim / htop / tmux 等复杂交互式 TUI、CJK 双倍字符宽、
 *     括号粘贴、中文 IME 组合输入与 100ms 防抖自适应 Resize；
 *   - 关闭窗口或返回列表仅执行 detach（暂停实时流），不会终止远端后台 PTY，仅在点击「终止会话」时关闭 PTY；
 *   - 严禁使用 innerHTML / insertAdjacentHTML：所有自定义 DOM 节点一律经 createElement / createElementNS + textContent 渲染。
 */

(function () {
  'use strict';

  var ns = (globalThis.__rcTerminal = globalThis.__rcTerminal || {});
  var Bridge = window.RCBridge;
  var IS_TAURI = Boolean(Bridge && Bridge.isTauri);

  function collectDom() {
    return {
      winEl: document.getElementById('terminal-window'),
      titleEl: document.getElementById('terminal-title'),
      backBtn: document.getElementById('tm-back-to-list'),

      listViewEl: document.getElementById('terminal-list-view'),
      deviceNameEl: document.getElementById('tm-device-name'),
      mgrDotEl: document.getElementById('tm-mgr-dot'),
      mgrStatusTextEl: document.getElementById('tm-mgr-status-text'),
      createBtn: document.getElementById('tm-create-session'),
      sessionListEl: document.getElementById('tm-session-list'),
      emptyStateEl: document.getElementById('tm-empty-state'),
      emptyTextEl: document.getElementById('tm-empty-text'),

      liveViewEl: document.getElementById('terminal-live-view'),
      tabsWrapEl: document.getElementById('terminal-tabs'),
      tabListEl: document.getElementById('terminal-tab-list'),
      newTabBtn: document.getElementById('terminal-new-tab'),
      timerEl: document.getElementById('terminal-timer'),
      statusDotEl: document.getElementById('terminal-status-dot'),
      statusTextEl: document.getElementById('terminal-status-text'),
      cwdEl: document.getElementById('terminal-cwd'),
      liveMoreBtn: document.getElementById('tm-live-more'),
      reconnectBtn: document.getElementById('terminal-reconnect'),
      screenEl: document.getElementById('terminal-screen'),
      noticeEl: document.getElementById('terminal-notice'),
      noticeTextEl: document.getElementById('terminal-notice-text'),
      noticeBackBtn: document.getElementById('terminal-notice-back'),
      noticeReconnectBtn: document.getElementById('terminal-notice-reconnect'),

      moreMenuEl: document.getElementById('tm-more-menu'),
      menuRenameBtn: document.getElementById('tm-menu-rename'),
      menuTerminateBtn: document.getElementById('tm-menu-terminate'),

      renameBackdropEl: document.getElementById('tm-rename-backdrop'),
      renameFormEl: document.getElementById('tm-rename-form'),
      renameInputEl: document.getElementById('tm-rename-input'),
      renameErrorEl: document.getElementById('tm-rename-error'),
      renameCancelBtn: document.getElementById('tm-rename-cancel'),
      renameConfirmBtn: document.getElementById('tm-rename-confirm'),

      fontBtnEl: document.getElementById('tm-font-btn'),
      fontBackdropEl: document.getElementById('tm-font-backdrop'),
      fontTabLocalEl: document.getElementById('tm-font-tab-local'),
      fontTabRemoteEl: document.getElementById('tm-font-tab-remote'),
      fontSearchEl: document.getElementById('tm-font-search'),
      fontMonoOnlyEl: document.getElementById('tm-font-mono-only'),
      fontRefreshBtn: document.getElementById('tm-font-refresh'),
      fontListEl: document.getElementById('tm-font-list'),
      fontSizeInputEl: document.getElementById('tm-font-size'),
      fontSizeValEl: document.getElementById('tm-font-size-val'),
      fontPreviewEl: document.getElementById('tm-font-preview'),
      fontStatusEl: document.getElementById('tm-font-status'),
      fontResetBtn: document.getElementById('tm-font-reset'),
      fontCancelBtn: document.getElementById('tm-font-cancel'),
      fontApplyBtn: document.getElementById('tm-font-apply'),

      lockGateEl: document.getElementById('tm-lock-gate'),
      lockUserBadgeEl: document.getElementById('tm-lock-user-badge'),
      lockUserNameEl: document.getElementById('tm-lock-user-name'),
      lockFormEl: document.getElementById('tm-lock-form'),
      lockUserRowEl: document.getElementById('tm-lock-user-row'),
      lockUsernameEl: document.getElementById('tm-lock-username'),
      lockPasswordEl: document.getElementById('tm-lock-password'),
      lockToggleVisBtn: document.getElementById('tm-lock-toggle-vis'),
      lockRememberEl: document.getElementById('tm-lock-remember'),
      lockErrorEl: document.getElementById('tm-lock-error'),
      lockClearSavedBtn: document.getElementById('tm-lock-clear-saved'),
      lockSubmitBtn: document.getElementById('tm-lock-submit'),

      toastEl: document.getElementById('tm-toast')
    };
  }

  function createInitialState() {
    return {
      initialSessionLoaded: !IS_TAURI,
      sessionState: {
        active: !IS_TAURI,
        connected: !IS_TAURI,
        watchOnly: false,
        phase: !IS_TAURI ? 'connected' : '',
        reconnectingAttempt: 0,
        reconnectingMax: 8,
        reconnectingReason: '',
        deviceName: IS_TAURI ? '' : 'yii’s MacBook Pro'
      },
      lastEndedReason: '',
      terminalLockState: {
        required: false,
        unlocked: false,
        pending: false,
        username: '',
        retryAfterSecs: 0,
        hasSavedPassword: false,
        deviceKey: '',
        allowTerminal: true,
        submitting: false,
        autoAttempted: false,
        autoInFlight: false,
        cooldownUntilMs: 0
      },
      lockStateSeq: 0,
      lockCooldownTimer: 0,
      mgrBannerEl: null,
      mgrBannerTextEl: null,
      mgrBannerBtnEl: null,
      viewMode: 'list', // 'list' | 'terminal'
      sessions: [], // [{ termId, name, title, cwd, createdAtUnixSec, cols, rows, attached }]
      tabByTermId: Object.create(null),
      activeTermId: null,
      bgCreating: false,
      bgCreateTimer: 0,
      attachCreating: false,
      attachCreateTimer: 0,
      pendingAttachViewTarget: false,
      pendingOpenKinds: [],
      attachSeq: 0,
      menuTargetTermId: null,
      menuAnchorBtn: null,
      renameTargetTermId: null,
      renameInFlight: false,
      elapsedSec: 0,
      timerHandle: 0,
      toastTimer: 0,
      lastCols: 80,
      lastRows: 24,
      resizeTimer: 0,
      fontState: null
    };
  }

  function init() {
    var dom = collectDom();
    if (!dom.winEl || !dom.listViewEl || !dom.liveViewEl || !dom.screenEl) return;

    var state = createInitialState();
    var ctx = {
      dom: dom,
      state: state,
      Bridge: Bridge,
      IS_TAURI: IS_TAURI,
      Api: null,
      xterm: null,
      fonts: null,
      sessions: null,
      events: null
    };

    ctx.Api = IS_TAURI
      ? {
          list: function () {
            return Bridge.terminalList();
          },
          open: function (cols, rows, name, attach) {
            return Bridge.terminalOpen(cols, rows, name, attach);
          },
          attach: function (termId, cols, rows) {
            return Bridge.terminalAttach(termId, cols, rows);
          },
          detach: function (termId) {
            return Bridge.terminalDetach(termId);
          },
          rename: function (termId, name) {
            return Bridge.terminalRename(termId, name);
          },
          input: function (termId, data) {
            return Bridge.terminalInput(termId, data);
          },
          inputBinary: function (termId, dataB64) {
            return Bridge.terminalInputBinary(termId, dataB64);
          },
          resize: function (termId, cols, rows) {
            return Bridge.terminalResize(termId, cols, rows);
          },
          close: function (termId) {
            return Bridge.terminalClose(termId);
          }
        }
      : ns.createBrowserMockTransport(function (ev) {
          ctx.events.handleTerminalEvent(ev);
        });

    ns.initXterm(ctx);
    ns.initFonts(ctx);
    ns.initSessions(ctx);
    ns.initEvents(ctx);

    /* ── 窗口关闭仅脱离 UI（保持被控端后台 PTY 存活） ─────────── */

    window.addEventListener('beforeunload', function () {
      if (IS_TAURI && state.activeTermId != null) {
        Bridge.terminalDetach(state.activeTermId).catch(function () {});
      }
    });

    /* ── 初始化监听与首屏拉取 ──────────────────────────────── */

    ctx.sessions.setView('list');

    if (!IS_TAURI) {
      ctx.sessions.refreshSessionList();
      return;
    }

    ctx.fonts.loadInitialAppFontPrefs();

    Promise.all([
      Promise.resolve(Bridge.onTerminalEvent(ctx.events.handleTerminalEvent)).catch(function () {}),
      Promise.resolve(
        typeof Bridge.onSessionUpdate === 'function'
          ? Bridge.onSessionUpdate(ctx.events.handleSessionUpdate)
          : null
      ).catch(function () {}),
      Promise.resolve(
        typeof Bridge.onActiveSessionState === 'function'
          ? Bridge.onActiveSessionState(ctx.events.applySessionInfo)
          : null
      ).catch(function () {})
    ]).then(function () {
      if (typeof Bridge.getActiveSessionInfo === 'function') {
        Bridge.getActiveSessionInfo()
          .then(ctx.events.applySessionInfo)
          .catch(function () {
            state.initialSessionLoaded = true;
            ctx.sessions.renderManagerView();
          });
      } else {
        state.initialSessionLoaded = true;
        state.sessionState.active = true;
        state.sessionState.connected = true;
        ctx.sessions.refreshSessionList();
      }
    });
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();
