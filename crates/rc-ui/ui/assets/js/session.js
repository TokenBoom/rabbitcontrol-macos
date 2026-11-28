/* session.js —— W3 终端窗口 + S1 会话窗口 / S2 安全状态 / S3 控制中心 / S4 HUD
 *
 * 唯一依据：docs/reference/design/08-ui-design.md
 *   §6 W3 终端：prompt 两枚 12px 灰描边标签 + ~（ACCENT）+ >（ONLINE）+ 10×18
 *      ACCENT 光标块（800ms 闪烁）；右上 TERMINAL_MUTED mono 14px 计时，
 *      注入时钟，从 00:00:00 起每秒 +1
 *   §6 S1：计时从 00:00:00 起（注入时钟）；观看模式变体 = 只读态 + 左上灰 Pill
 *   §6 S2：需关注判定（防窥=关闭 或 自动锁屏=关）；说明文字随状态切换
 *   §6 S3：控制中心 NativeMenu；显示屏分辨率（含「其他分辨率」二级菜单）、画质两单选组（默认 超清 14M / 144 帧）、
 *      声音/安全（观看模式/立即锁屏/退出时锁屏）/外设（macOS 组合键）/窗口/工具/更多；进入全屏幕；退出远控回主窗口 P1
 *   §6 S4：HUD 首行随计时同步，其余 7 行静态 mock
 *   §7.3 快捷键：⌥⌘N 切换下一个屏幕、F 进入/退出全屏幕、Esc 关闭当前浮层
 *   §7.4 浮层：点锚点开合、点外部关闭、同时只允许一个
 *   §8.6.2 时钟注入：本文件的时间一律由可注入的时钟源提供（一期逻辑时钟）
 *
 * 同一文件服务两个页面：
 *   terminal.html —— W3（计时 only）
 *   session.html  —— S1 + S2 + S3 + S4
 */
(function () {
  'use strict';

  /* ── §8.6.2 时钟注入 ─────────────────────────────────────────────
   * 时间只从 clock.nowMs() 取；后续接线 Rust 侧会话时间时替换此函数即可。
   * 暴露 window.RCSession.setClock(fn) 作为注入点（返回毫秒）。
   */
  var clock = {
    nowMs: function () {
      return Date.now();
    }
  };

  function pad2(n) {
    return n < 10 ? '0' + n : String(n);
  }

  /* HH:MM:SS（<24h；与 T21 契约 HudSnapshot.elapsed 同格式） */
  function formatHms(totalSeconds) {
    var s = Math.max(0, Math.floor(totalSeconds));
    var h = Math.floor(s / 3600);
    var m = Math.floor((s % 3600) / 60);
    var sec = s % 60;
    return pad2(h) + ':' + pad2(m) + ':' + pad2(sec);
  }

  /* 统一走时器：250ms 轮询 + 仅在秒变化时写 DOM（避免每帧 reflow） */
  function startTicker(onSecond) {
    var startMs = clock.nowMs();
    var lastShown = -1;

    function tick() {
      var elapsed = Math.floor((clock.nowMs() - startMs) / 1000);
      if (elapsed === lastShown) return;
      lastShown = elapsed;
      onSecond(elapsed, formatHms(elapsed));
    }

    tick();
    var timerId = window.setInterval(tick, 250);
    return {
      stop: function () {
        window.clearInterval(timerId);
      }
    };
  }

  /* ── Toast（§4 / §3.6：HUD_BG 底白字 13px、高 36、距底 24 居中、1.8s 单条）─ */
  var toastEl = null;
  var toastTimer = 0;

  function toast(text) {
    if (!toastEl) {
      toastEl = document.getElementById('session-toast');
      if (!toastEl) return;
    }
    toastEl.textContent = text;
    toastEl.classList.remove('is-visible');
    void toastEl.offsetWidth; /* 重启过渡：同一时刻仅一条，新的顶替旧的 */
    toastEl.classList.add('is-visible');
    window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(function () {
      toastEl.classList.remove('is-visible');
    }, 1800);
  }

  /* ════════════════════════════════════════════════════════════════
   * W3 终端（terminal.html）
   * ════════════════════════════════════════════════════════════════ */
  function initTerminal() {
    var timerEl = document.getElementById('terminal-timer');
    if (!timerEl) return;
    startTicker(function (elapsed, text) {
      timerEl.textContent = text;
    });
  }

  /* ════════════════════════════════════════════════════════════════
   * S1–S4 会话窗口（session.html）
   * ════════════════════════════════════════════════════════════════ */

  /* §6.0 mock（逐字取自设计文档，禁止自编）：
   *   S1 会话：设备=yii's MacBook Pro；屏幕 tab=显示屏1 (Built-in Retina Display)
   *   S4 HUD 静态 7 行：UDP LAN / 2 fps / 227.2 Kbps / 110 ms / 20 ms frm. / 0.0% loss / 2K
   * 计时器与 HUD 首行同源（从 00:00:00 起每秒 +1）。
   */
  var MOCK = {
    screenName: '显示屏1 (Built-in Retina Display)'
  };

  function initSession() {
    var win = document.getElementById('session-window');
    var stage = document.getElementById('session-stage');
    if (!win || !stage) return;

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
    stage.addEventListener('mousedown', function (e) {
      if (e.button === 2) {
        e.preventDefault();
      }
    });
    stage.addEventListener('pointerdown', function (e) {
      if (e.button === 2) {
        e.preventDefault();
      }
    });

    var timerEl = document.getElementById('session-timer');
    var hudElapsedEl = document.getElementById('hud-elapsed');
    var hudEl = document.getElementById('session-hud');
    var shieldBtn = document.getElementById('btn-shield');
    var ctrlBtn = document.getElementById('btn-control-center');
    var screenTabEl = document.getElementById('screen-tab');
    var screenTabsEl = document.getElementById('screen-tabs');
    var addScreenBtn = document.getElementById('btn-add-screen');
    var nextScreenMenuBtn = document.getElementById('menu-next-screen');
    var screenResMenuEl = document.getElementById('screen-res-menu');
    var screenResListEl = document.getElementById('screen-res-list');
    var tabFitWindowBtn = document.getElementById('btn-tab-fit-window');
    var securityEl = document.getElementById('security-popover');
    var menuEl = document.getElementById('control-menu');
    var screenEl = document.getElementById('screen-menu');
    var screenItem = document.getElementById('menu-screen');
    var screenMainResListEl = document.getElementById('screen-main-res-list');
    var screenMoreEl = document.getElementById('screen-more-menu');
    var screenMoreResListEl = document.getElementById('screen-more-res-list');
    var qualityEl = document.getElementById('quality-menu');
    var qualityItem = document.getElementById('menu-quality');
    var fpsMoreMenuItem = document.getElementById('menu-fps-more');
    var fpsMoreCheckEl = document.getElementById('menu-fps-more-check');
    var fpsMoreValEl = document.getElementById('menu-fps-more-val');
    var fpsMoreEl = document.getElementById('fps-more-menu');
    var codecAv1Btn = document.getElementById('opt-codec-av1');
    var codecHevcBtn = document.getElementById('opt-codec-hevc');
    var codecH264Btn = document.getElementById('opt-codec-h264');
    var qualityAdvisoryHintEl = document.getElementById('quality-advisory-hint');
    var screenAdvisoryHintEl = document.getElementById('screen-advisory-hint');
    var screenResAdvisoryHintEl = document.getElementById('screen-res-advisory-hint');
    var windowEl = document.getElementById('window-menu');
    var windowItem = document.getElementById('menu-window');
    var soundEl = document.getElementById('sound-menu');
    var soundItem = document.getElementById('menu-sound');
    var soundPlayBtn = document.getElementById('opt-sound-play');
    var securitySubEl = document.getElementById('security-menu');
    var securityItem = document.getElementById('menu-security');
    var watchOnlyMenuBtn = document.getElementById('opt-watch-only');
    var lockNowBtn = document.getElementById('btn-lock-remote-now');
    var autoLockExitBtn = document.getElementById('opt-auto-lock-exit');
    var hostMuteBtn = document.getElementById('opt-host-mute');
    var hostRestoreAudioBtn = document.getElementById('opt-host-restore-audio');
    var privacyModeMenuItem = document.getElementById('menu-privacy-mode');
    var privacyModeValEl = document.getElementById('menu-privacy-mode-val');
    var privacyModeMenuEl = document.getElementById('privacy-mode-menu');
    var openPrivacyModalBtn = document.getElementById('btn-open-privacy-modal');
    var privacyModalBackdrop = document.getElementById('privacy-modal-backdrop');
    var privacyModalCloseBtn = document.getElementById('btn-privacy-modal-close');
    var privacyUploadBtn = document.getElementById('btn-privacy-upload');
    var privacyFileInput = document.getElementById('privacy-file-input');
    var privacyCustomCard = document.getElementById('privacy-custom-card');
    var privacyCustomImg = document.getElementById('privacy-custom-img');
    var privacyCustomEmpty = document.getElementById('privacy-custom-empty');
    var privacyLastUsedBadge = document.getElementById('privacy-last-used-badge');
    var privacyPresetsGrid = document.getElementById('privacy-presets-grid');
    var privacyPreviewBtn = document.getElementById('btn-privacy-preview');
    var privacyCancelBtn = document.getElementById('btn-privacy-cancel');
    var privacyConfirmBtn = document.getElementById('btn-privacy-confirm');
    var privacyPreviewOverlay = document.getElementById('privacy-preview-overlay');
    var privacyPreviewSurface = document.getElementById('privacy-preview-surface');
    var privacyPreviewImg = document.getElementById('privacy-preview-img');
    var privacyPreviewCaption = document.getElementById('privacy-preview-caption');
    var privacyPreviewCloseBtn = document.getElementById('btn-privacy-preview-close');
    var optSendSysShortcutsBtn = document.getElementById('opt-send-sys-shortcuts');
    var btnConfigShortcuts = document.getElementById('btn-config-shortcuts');
    var menuMouseModeItem = document.getElementById('menu-mouse-mode');
    var menuMouseModeValEl = document.getElementById('menu-mouse-mode-val');
    var mouseModeMenuEl = document.getElementById('mouse-mode-menu');
    var shortcutsModalBackdrop = document.getElementById('shortcuts-modal-backdrop');
    var shortcutsModalCloseBtn = document.getElementById('btn-shortcuts-modal-close');
    var shortcutsListEl = document.getElementById('shortcuts-list');
    var shortcutsResetBtn = document.getElementById('btn-shortcuts-reset');
    var shortcutsCancelBtn = document.getElementById('btn-shortcuts-cancel');
    var shortcutsSaveBtn = document.getElementById('btn-shortcuts-save');
    var mtlsSwitchEl = document.getElementById('opt-mtls');
    var secTransportModeEl = document.getElementById('sec-transport-mode');
    var secMtlsStatusEl = document.getElementById('sec-mtls-status');
    var secPeerFpEl = document.getElementById('sec-peer-fp');
    var linkSecurityState = {
      encryptConnection: true,
      transport: 'UDP LAN',
      peerFingerprint: ''
    };
    var peripheralsEl = document.getElementById('peripherals-menu');
    var peripheralsItem = document.getElementById('menu-peripherals');
    var fitWindowBtn = document.getElementById('btn-fit-window');
    var windowFullscreenBtn = document.getElementById('btn-window-fullscreen');
    var toolsEl = document.getElementById('tools-menu');
    var toolsItem = document.getElementById('menu-tools');
    var moreEl = document.getElementById('more-menu');
    var moreItem = document.getElementById('menu-more');
    var showHudBtn = document.getElementById('opt-show-hud');
    var btnRemoteUpdate = document.getElementById('btn-remote-update');
    var menuRemoteUpdateSep = document.getElementById('menu-remote-update-sep');
    var btnMenuRemoteUpdate = document.getElementById('btn-menu-remote-update');
    var menuRemoteUpdateLabel = document.getElementById('menu-remote-update-label');
    var remoteUpdateModalBackdrop = document.getElementById('remote-update-modal-backdrop');
    var remoteUpdateCloseBtn = document.getElementById('btn-remote-update-close');
    var remoteUpdateVerPill = document.getElementById('remote-update-ver-pill');
    var remoteUpdateArch = document.getElementById('remote-update-arch');
    var remoteUpdateDesc = document.getElementById('remote-update-desc');
    var remoteUpdateNotes = document.getElementById('remote-update-notes');
    var remoteUpdateProgress = document.getElementById('remote-update-progress');
    var remoteUpdateBarFill = document.getElementById('remote-update-bar-fill');
    var remoteUpdateStage = document.getElementById('remote-update-stage');
    var remoteUpdateBytes = document.getElementById('remote-update-bytes');
    var remoteUpdateError = document.getElementById('remote-update-error');
    var remoteUpdateCancelBtn = document.getElementById('btn-remote-update-cancel');
    var remoteUpdateConfirmBtn = document.getElementById('btn-remote-update-confirm');
    var remoteUpdateState = {
      hostVersion: null,
      latestRelease: null,
      inProgress: false,
      stage: 'idle',
      targetVersion: '',
      lastError: ''
    };
    var connModeSegs = Array.prototype.slice.call(
      document.querySelectorAll('#conn-mode-seg, #stage-conn-mode-seg')
    );
    var stageOverlayEl = document.getElementById('stage-overlay');
    var stageSpinnerEl = document.getElementById('stage-spinner');
    var stageTitleEl = document.getElementById('stage-title');
    var stageDescEl = document.getElementById('stage-desc');
    var stageUiErrEl = document.getElementById('stage-uierr');
    var stageReconnectingActionsEl = document.getElementById('stage-reconnecting-actions');
    var stageEndedPanelEl = document.getElementById('stage-ended-panel');
    var stageEndedModeWrapEl = stageEndedPanelEl
      ? stageEndedPanelEl.querySelector('.sn-stage__mode-wrap')
      : null;
    var ErrorDisplay = window.RCErrorDisplay || null;
    var endedVariant = 'normal';
    var pendingDisconnectFlags = {
      preempted: false,
      busyControlled: false
    };
    var toolPermissions = {
      allowFileTransfer: true,
      allowTerminal: true,
      allowPortMap: true
    };
    function syncToolPermissionsUi() {
      if (!toolsEl) return;
      var transferBtn = toolsEl.querySelector('[data-tool="transfer"]');
      if (transferBtn) {
        var transferAllowed = toolPermissions.allowFileTransfer !== false;
        transferBtn.disabled = !transferAllowed;
        transferBtn.classList.toggle('is-disabled', !transferAllowed);
        transferBtn.setAttribute('aria-disabled', transferAllowed ? 'false' : 'true');
        transferBtn.title = transferAllowed
          ? '文件传输'
          : '被控端已禁止本次远程协助使用文件传输';
      }
      var terminalBtn = toolsEl.querySelector('[data-tool="terminal"]');
      if (terminalBtn) {
        var terminalAllowed = toolPermissions.allowTerminal !== false;
        terminalBtn.disabled = !terminalAllowed;
        terminalBtn.classList.toggle('is-disabled', !terminalAllowed);
        terminalBtn.setAttribute('aria-disabled', terminalAllowed ? 'false' : 'true');
        terminalBtn.title = terminalAllowed
          ? '远程终端'
          : '远程终端仅限本人账号使用';
      }
      var portmapBtn = toolsEl.querySelector('[data-tool="portmap"]');
      if (portmapBtn) {
        var portmapAllowed = toolPermissions.allowPortMap !== false;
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
      if (typeof raw.allow_file_transfer === 'boolean') {
        toolPermissions.allowFileTransfer = raw.allow_file_transfer;
      } else if (typeof raw.allowFileTransfer === 'boolean') {
        toolPermissions.allowFileTransfer = raw.allowFileTransfer;
      }
      if (typeof raw.allow_terminal === 'boolean') {
        toolPermissions.allowTerminal = raw.allow_terminal;
      } else if (typeof raw.allowTerminal === 'boolean') {
        toolPermissions.allowTerminal = raw.allowTerminal;
      }
      if (typeof raw.allow_port_map === 'boolean') {
        toolPermissions.allowPortMap = raw.allow_port_map;
      } else if (typeof raw.allowPortMap === 'boolean') {
        toolPermissions.allowPortMap = raw.allowPortMap;
      }
      syncToolPermissionsUi();
    }
    var btnStageRetryNow = document.getElementById('btn-stage-retry-now');
    var btnStageDisconnect = document.getElementById('btn-stage-disconnect');
    var btnStageReconnect = document.getElementById('btn-stage-reconnect');
    var btnStageClose = document.getElementById('btn-stage-close');
    var clipboardItem = document.getElementById('menu-clipboard');
    var clipboardStateEl = document.getElementById('menu-clipboard-state');
    var clipboardEnabled = true;

    function syncClipboardMenuUi() {
      if (clipboardItem) {
        clipboardItem.setAttribute('aria-checked', clipboardEnabled ? 'true' : 'false');
      }
      if (clipboardStateEl) {
        clipboardStateEl.textContent = clipboardEnabled ? '已开启' : '已关闭';
      }
    }

    var currentBitratePreset = 'auto';
    var lastAutoBitrateSentBps = 0;

    var BITRATE_BPS = {
      '150m': 150000000,
      '100m': 100000000,
      '60m': 60000000,
      '30m': 30000000,
      '14m': 14000000,
      '8m': 8000000
    };

    function recommendedAutoBitrateBps(w, h, fps) {
      var wn = Math.max(640, Math.round(Number(w) || 0));
      var hn = Math.max(360, Math.round(Number(h) || 0));
      var fn = Math.max(15, Math.round(Number(fps) || 0));
      var pixelRate = wn * hn * fn;
      if (pixelRate >= 700000000) return 120000000;
      if (pixelRate >= 450000000) return 80000000;
      if (pixelRate >= 250000000) return 50000000;
      if (pixelRate >= 150000000) return 30000000;
      return 14000000;
    }

    function maybeSyncAutoBitrate() {
      if (
        !IS_TAURI ||
        !prefsLoaded ||
        currentBitratePreset !== 'auto' ||
        !realSessionActive ||
        sessionLifecycleState !== 'active' ||
        watchMode ||
        !(streamState.width > 0 && streamState.height > 0)
      ) {
        return;
      }
      var bps = recommendedAutoBitrateBps(
        streamState.width,
        streamState.height,
        streamState.fps
      );
      if (bps === lastAutoBitrateSentBps) return;
      lastAutoBitrateSentBps = bps;
      Bridge.sessionCommand({ type: 'set_bitrate', bps: bps }).catch(function () {
        if (lastAutoBitrateSentBps === bps) {
          lastAutoBitrateSentBps = 0;
        }
      });
    }

    function syncBitrateMenuUi(presetOrBps) {
      if (!qualityEl || presetOrBps == null || presetOrBps === '') return;
      var bitrateOpts = Array.prototype.slice.call(
        qualityEl.querySelectorAll('.sn-submenu__item[data-group="bitrate"]')
      );
      if (!bitrateOpts.length) return;
      var activeOpt = null;
      if (typeof presetOrBps === 'string') {
        var key = presetOrBps.trim().toLowerCase();
        bitrateOpts.forEach(function (opt) {
          if (opt.getAttribute('data-value') === key) {
            activeOpt = opt;
          }
        });
      }
      if (!activeOpt) {
        var bps = Number(presetOrBps);
        if (!isFinite(bps) || bps <= 0) return;
        var closestDiff = Infinity;
        bitrateOpts.forEach(function (opt) {
          var val = opt.getAttribute('data-value');
          if (val === 'auto') return;
          var optBps = BITRATE_BPS[val];
          if (!isFinite(optBps)) return;
          var diff = Math.abs(bps - optBps);
          if (diff < closestDiff) {
            closestDiff = diff;
            activeOpt = opt;
          }
        });
      }
      if (!activeOpt) return;
      var matchedPreset = activeOpt.getAttribute('data-value');
      if (matchedPreset) {
        currentBitratePreset = matchedPreset;
      }
      bitrateOpts.forEach(function (opt) {
        var checked = opt === activeOpt;
        opt.setAttribute('aria-checked', checked ? 'true' : 'false');
        var check = opt.querySelector('.sn-check');
        if (check) check.hidden = !checked;
      });
    }

    function getAllFpsOptions() {
      var list = [];
      if (qualityEl) {
        list = list.concat(
          Array.prototype.slice.call(
            qualityEl.querySelectorAll('.sn-submenu__item[data-group="fps"]')
          )
        );
      }
      if (fpsMoreEl) {
        list = list.concat(
          Array.prototype.slice.call(
            fpsMoreEl.querySelectorAll('.sn-submenu__item[data-group="fps"]')
          )
        );
      }
      return list;
    }

    function syncFpsMenuUi(fps) {
      if (!qualityEl && !fpsMoreEl) return;
      var target = Number(fps);
      if (!isFinite(target) || target <= 0) return;
      var fpsOpts = getAllFpsOptions();
      if (!fpsOpts.length) return;
      var matchedOpt = null;
      var closestOpt = null;
      var closestDiff = Infinity;
      fpsOpts.forEach(function (opt) {
        var v = Number(opt.getAttribute('data-value'));
        if (!isFinite(v)) return;
        if (Math.round(target) === v) {
          matchedOpt = opt;
        }
        var diff = Math.abs(target - v);
        if (diff < closestDiff) {
          closestDiff = diff;
          closestOpt = opt;
        }
      });
      var activeOpt = matchedOpt || closestOpt;
      fpsOpts.forEach(function (opt) {
        var checked = opt === activeOpt;
        opt.setAttribute('aria-checked', checked ? 'true' : 'false');
        var check = opt.querySelector('.sn-check');
        if (check) check.hidden = !checked;
      });
      var inMore = Boolean(fpsMoreEl && activeOpt && fpsMoreEl.contains(activeOpt));
      if (fpsMoreCheckEl) {
        fpsMoreCheckEl.hidden = !inMore;
      }
      if (fpsMoreValEl) {
        if (inMore && activeOpt) {
          fpsMoreValEl.textContent = activeOpt.getAttribute('data-value') + ' 帧';
          fpsMoreValEl.hidden = false;
        } else {
          fpsMoreValEl.textContent = '';
          fpsMoreValEl.hidden = true;
        }
      }
    }

    /* 屏幕 tab 文案以 §6.0 为准（HTML 已内联，保持一致） */
    var screenNameEl = document.getElementById('screen-name');
    if (screenNameEl) {
      screenNameEl.textContent = MOCK.screenName;
      screenNameEl.parentNode.setAttribute('title', MOCK.screenName + ' — 右键切换分辨率');
    }

    var params = new URLSearchParams(window.location.search);

    /* 窗口标题 = 会话设备名（主窗口经 ?device= 传入；缺省取 §6.0 的 yii's MacBook Pro） */
    var deviceParam = params.get('device');
    if (deviceParam) document.title = deviceParam + ' — RabbitControl';

    /* 观看模式变体（§8.3 / U-M7：支持 URL 初始参数与 SessionUpdate 动态同步） */
    var hash = (window.location.hash || '').replace('#', '');
    var watchMode = params.get('mode') === 'watch' || params.get('watch') === '1' || hash === 'watch';
    var watchPill = document.getElementById('watch-pill');
    function setWatchMode(enabled) {
      watchMode = Boolean(enabled);
      if (watchMode) {
        win.setAttribute('data-watch', '');
        if (watchPill) watchPill.hidden = false;
      } else {
        win.removeAttribute('data-watch');
        if (watchPill) watchPill.hidden = true;
      }
      if (watchOnlyMenuBtn) {
        watchOnlyMenuBtn.setAttribute('aria-checked', watchMode ? 'true' : 'false');
        var wc = watchOnlyMenuBtn.querySelector('.sn-check');
        if (wc) wc.hidden = !watchMode;
      }
      if (lockNowBtn) {
        lockNowBtn.setAttribute('aria-disabled', watchMode ? 'true' : 'false');
      }
      if (peripheralsEl) {
        Array.prototype.forEach.call(
          peripheralsEl.querySelectorAll('[data-combo]'),
          function (btn) {
            btn.setAttribute('aria-disabled', watchMode ? 'true' : 'false');
          }
        );
      }
    }
    setWatchMode(watchMode);

    /* ── 计时器 + HUD 首行（同一注入时钟，§6 S1 / §6 S4）──────────── */
    var Bridge = window.RCBridge;
    var IS_TAURI = Boolean(Bridge && Bridge.isTauri);
    var hudRows = hudEl ? Array.prototype.slice.call(hudEl.querySelectorAll('span')) : [];
    var realSessionActive = false;
    var currentConnectionMode = 'auto';
    var hasActiveSessionConnectionMode = false;
    var sessionLifecycleState = 'idle'; /* idle | connecting | active | reconnecting | ended */
    var hasHardwareVideo = false;
    var preferredResolution = null;
    var autoAppliedSavedRes = false;
    var hasDisplayConfig = false;
    var pendingUserResTarget = null;
    var prevDisplayWidth = 0;
    var prevDisplayHeight = 0;
    var seenNegotiated = false;
    var seenAnyConnected = false;

    function normalizeConnectionMode(raw) {
      var s = String(raw || '').trim().toLowerCase();
      if (s === 'p2p_only' || s === 'p2p-only' || s === 'p2p') return 'p2p_only';
      if (s === 'tcp_relay' || s === 'tcp-relay' || s === 'relay') return 'tcp_relay';
      return 'auto';
    }

    function formatConnectionModeLabel(mode) {
      var m = normalizeConnectionMode(mode);
      if (m === 'p2p_only') return '仅 P2P';
      if (m === 'tcp_relay') return 'TCP 中继';
      return '自动';
    }

    function syncConnectionModeUi(mode) {
      currentConnectionMode = normalizeConnectionMode(mode);
      connModeSegs.forEach(function (seg) {
        if (!seg) return;
        Array.prototype.forEach.call(seg.querySelectorAll('[data-conn-mode]'), function (btn) {
          var active = btn.getAttribute('data-conn-mode') === currentConnectionMode;
          btn.classList.toggle('is-active', active);
          btn.setAttribute('aria-checked', active ? 'true' : 'false');
          btn.disabled = false;
        });
      });
    }

    function setHasVideo(active) {
      var on = Boolean(active);
      document.body.classList.toggle('has-video', on);
      stage.classList.toggle('has-video', on);
    }

    function syncStageEndedPanelVariant(variant) {
      endedVariant = variant || 'normal';
      var isTakeoverMode = endedVariant === 'preempted' || endedVariant === 'busy_controlled';
      if (stageEndedModeWrapEl) {
        stageEndedModeWrapEl.hidden = isTakeoverMode;
      }
      if (btnStageReconnect) {
        if (endedVariant === 'preempted') {
          btnStageReconnect.textContent = '重新接管';
        } else if (endedVariant === 'busy_controlled') {
          btnStageReconnect.textContent = '接管设备';
        } else {
          btnStageReconnect.textContent = '重新连接';
        }
      }
      if (btnStageClose) {
        btnStageClose.textContent = isTakeoverMode ? '返回主页' : '关闭窗口';
      }
    }

    function showStageOverlay(stateKind, title, desc, uiError, variant) {
      if (!stageOverlayEl) return;
      var kind = stateKind || 'connecting';
      stageOverlayEl.setAttribute('data-state', kind);
      stageOverlayEl.hidden = false;
      if (stageSpinnerEl) {
        stageSpinnerEl.hidden = !(kind === 'connecting' || kind === 'reconnecting');
      }
      var ui = uiError && ErrorDisplay ? ErrorDisplay.extractUiError(uiError) : null;
      if (stageTitleEl) {
        stageTitleEl.textContent = (ui && ui.title) || title || '';
      }
      if (stageDescEl) {
        var d = (ui && ui.message) || (desc ? String(desc).trim() : '');
        stageDescEl.textContent = d;
        stageDescEl.hidden = !d;
      }
      if (stageUiErrEl) {
        if (kind === 'ended' && ui && ErrorDisplay && (ui.suggestion || ui.detail)) {
          ErrorDisplay.renderInline(stageUiErrEl, ui, {
            variant: 'stage',
            omitTitle: true,
            omitMessage: true
          });
        } else {
          stageUiErrEl.textContent = '';
          stageUiErrEl.hidden = true;
        }
      }
      if (stageReconnectingActionsEl) {
        stageReconnectingActionsEl.hidden = kind !== 'reconnecting';
      }
      if (stageEndedPanelEl) {
        stageEndedPanelEl.hidden = kind !== 'ended';
      }
      if (kind === 'ended') {
        syncStageEndedPanelVariant(variant || 'normal');
        syncConnectionModeUi(currentConnectionMode);
      } else {
        syncStageEndedPanelVariant('normal');
      }
    }

    function hideStageOverlay() {
      if (!stageOverlayEl) return;
      stageOverlayEl.hidden = true;
      if (stageUiErrEl) {
        stageUiErrEl.textContent = '';
        stageUiErrEl.hidden = true;
      }
    }

    function formatTransportBadge(raw) {
      var text = String(raw || '').trim();
      if (!text) return 'UDP LAN';
      if (text === 'TCP Relay' || text === 'Relay') return 'mTLS Relay';
      return text;
    }

    function formatFingerprintAbbr(fp) {
      var clean = String(fp || '').trim();
      if (!clean) return '--';
      if (clean.length <= 14) return clean;
      return clean.slice(0, 8) + '…' + clean.slice(-6);
    }

    function syncLinkSecurityUi() {
      var on = Boolean(linkSecurityState.encryptConnection);
      if (mtlsSwitchEl) mtlsSwitchEl.checked = on;
      if (secTransportModeEl) {
        secTransportModeEl.textContent = formatTransportBadge(linkSecurityState.transport);
      }
      if (secMtlsStatusEl) {
        secMtlsStatusEl.textContent = on
          ? 'mTLS 1.3 双向证书已验证'
          : '未开启端到端 mTLS（中转外层仍受保护）';
        secMtlsStatusEl.classList.toggle('is-off', !on);
      }
      if (secPeerFpEl) {
        secPeerFpEl.textContent = on
          ? '对端证书指纹：' + formatFingerprintAbbr(linkSecurityState.peerFingerprint)
          : '对端证书指纹：未验证';
      }
    }

    function syncTransportUi(transport) {
      if (typeof transport === 'string' && transport) {
        linkSecurityState.transport = transport;
        syncLinkSecurityUi();
      }
    }

    function applyHudVisibility(show, persist) {
      var visible = Boolean(show);
      if (hudEl) {
        hudEl.hidden = !visible;
      }
      if (showHudBtn) {
        showHudBtn.setAttribute('aria-checked', visible ? 'true' : 'false');
        var check = showHudBtn.querySelector('.sn-check');
        if (check) check.hidden = !visible;
      }
      if (persist && IS_TAURI && typeof Bridge.saveStreamPrefs === 'function') {
        Bridge.saveStreamPrefs({ showHud: visible }).catch(function () {});
      }
    }
    var localTicker = startTicker(function (elapsed, text) {
      if (timerEl) timerEl.textContent = text;
      if (hudElapsedEl) hudElapsedEl.textContent = text;
    });

    function stopLocalTicker() {
      if (localTicker) {
        localTicker.stop();
        localTicker = null;
      }
    }

    function formatHudBitrate(kbps) {
      if (!isFinite(kbps) || kbps < 0) return '0.0 Kbps';
      if (kbps >= 1000) return (kbps / 1000).toFixed(1) + ' Mbps';
      return kbps.toFixed(1) + ' Kbps';
    }

    function applyHudSnapshot(snap) {
      if (!snap) return;
      if (snap.elapsed) {
        if (timerEl) timerEl.textContent = snap.elapsed;
        if (hudElapsedEl) hudElapsedEl.textContent = snap.elapsed;
      }
      if (snap.transport != null) {
        linkSecurityState.transport = String(snap.transport);
        syncLinkSecurityUi();
      }
      if (hudRows.length >= 8) {
        if (snap.transport != null) hudRows[1].textContent = String(snap.transport);
        hudRows[2].textContent = (isFinite(snap.fps) ? Math.round(snap.fps) : 0) + ' fps';
        hudRows[3].textContent = formatHudBitrate(snap.bitrate_kbps);
        hudRows[4].textContent =
          snap.rtt_ms != null && isFinite(snap.rtt_ms) ? snap.rtt_ms.toFixed(1) + ' ms' : '-- ms';
        hudRows[5].textContent =
          snap.frame_ms != null && isFinite(snap.frame_ms)
            ? snap.frame_ms.toFixed(1) + ' ms frm.'
            : '-- ms frm.';
        hudRows[6].textContent =
          (isFinite(snap.loss_pct) ? snap.loss_pct.toFixed(1) : '0.0') + '% loss';
        if (
          Number(snap.display_width) > 0 &&
          Number(snap.display_height) > 0
        ) {
          streamState.displayWidth = Number(snap.display_width);
          streamState.displayHeight = Number(snap.display_height);
          streamState.displayHidpi = Boolean(snap.display_hidpi);
        }
        if (snap.resolution) {
          hudRows[7].textContent = formatHudResolution(String(snap.resolution), snap);
        }
      }
    }

    /* ── 流参数与分辨率预设状态（Item #4 / #5 + 高刷甜点/HEVC 引导）── */
    var SVG_NS = 'http://www.w3.org/2000/svg';
    var HIGH_REFRESH_FPS_THRESHOLD = 90;
    var HEVC_HIGH_REFRESH_MAX_PIXEL_RATE = 600000000;
    var AV1_HIGH_REFRESH_MAX_PIXEL_RATE = 500000000;
    var H264_HIGH_REFRESH_MAX_PIXEL_RATE = 280000000;
    var DEFAULT_MOCK_PRESETS = [
      { width: 3024, height: 1964, label: '3024 × 1964', is_native: false, is_hidpi: false },
      { width: 2560, height: 1600, label: '2560 × 1600', is_native: false, is_hidpi: false },
      { width: 1920, height: 1200, label: '1920 × 1200', is_native: false, is_hidpi: false },
      { width: 1512, height: 982, label: '1512 × 982 (HiDPI)', is_native: true, is_hidpi: true },
      { width: 1386, height: 900, label: '1386 × 900', is_native: false, is_hidpi: false },
      { width: 1110, height: 720, label: '1110 × 720', is_native: false, is_hidpi: false },
      { width: 832, height: 540, label: '832 × 540', is_native: false, is_hidpi: false }
    ];
    var streamState = {
      width: IS_TAURI ? 0 : 1512,
      height: IS_TAURI ? 0 : 982,
      displayWidth: 0,
      displayHeight: 0,
      displayHidpi: false,
      fps: 60,
      nativeWidth: IS_TAURI ? 0 : 1512,
      nativeHeight: IS_TAURI ? 0 : 982,
      maxFps: 144,
      codec: IS_TAURI ? '' : 'hevc',
      supportedCodecs: IS_TAURI ? [] : ['hevc', 'h264'],
      clientSupportsHevc: !IS_TAURI,
      clientSupportsAv1: !IS_TAURI,
      advisory: null,
      hasServerPresets: false,
      presets: DEFAULT_MOCK_PRESETS.slice()
    };
    var pendingUserCodecTarget = null;
    var userPinnedCodec = null;

    function normalizeCodec(raw) {
      if (typeof raw !== 'string') return '';
      var s = raw.trim().toLowerCase();
      if (s === 'av1') return 'av1';
      if (s === 'hevc' || s === 'h265') return 'hevc';
      if (s === 'h264' || s === 'avc') return 'h264';
      return '';
    }

    function formatCodecLabel(codec) {
      var c = normalizeCodec(codec);
      if (c === 'av1') return 'AV1';
      if (c === 'hevc') return 'HEVC (H.265)';
      return 'H.264';
    }

    function formatCodecHudTag(codec) {
      var c = normalizeCodec(codec);
      if (c === 'av1') return 'AV1';
      if (c === 'hevc') return 'HEVC';
      if (c === 'h264') return 'H.264';
      return '';
    }

    function effectiveCodec() {
      return normalizeCodec(streamState.codec) || 'h264';
    }

    function hostSupportsHevc() {
      if (normalizeCodec(streamState.codec) === 'hevc') return true;
      return (
        Array.isArray(streamState.supportedCodecs) &&
        streamState.supportedCodecs.some(function (c) {
          return normalizeCodec(c) === 'hevc';
        })
      );
    }

    function canUseHevc() {
      return hostSupportsHevc() && Boolean(streamState.clientSupportsHevc);
    }

    function hostSupportsAv1() {
      if (normalizeCodec(streamState.codec) === 'av1') return true;
      return (
        Array.isArray(streamState.supportedCodecs) &&
        streamState.supportedCodecs.some(function (c) {
          return normalizeCodec(c) === 'av1';
        })
      );
    }

    function canUseAv1() {
      return hostSupportsAv1() && Boolean(streamState.clientSupportsAv1);
    }

    function codecMaxPixelRate(codec) {
      var c = normalizeCodec(codec);
      if (c === 'hevc') return HEVC_HIGH_REFRESH_MAX_PIXEL_RATE;
      if (c === 'av1') return AV1_HIGH_REFRESH_MAX_PIXEL_RATE;
      return H264_HIGH_REFRESH_MAX_PIXEL_RATE;
    }

    function isWithinHighRefreshSweetSpot(w, h, fps, codec) {
      var wn = Number(w) || 0;
      var hn = Number(h) || 0;
      var fn = Number(fps) || 0;
      if (fn < HIGH_REFRESH_FPS_THRESHOLD || wn <= 0 || hn <= 0) return true;
      return wn * hn * fn <= codecMaxPixelRate(codec);
    }

    function selectRecommendedPreset(presets, fps, codec) {
      if (!Array.isArray(presets) || !presets.length) return null;
      var best = null;
      var bestPixels = -1;
      var minPreset = null;
      var minPixels = Infinity;
      presets.forEach(function (p) {
        var pw = Number(p && p.width) || 0;
        var ph = Number(p && p.height) || 0;
        if (pw <= 0 || ph <= 0) return;
        var px = pw * ph;
        var pNative = p.is_native ? 1 : 0;
        var pHidpi = p.is_hidpi ? 1 : 0;
        if (
          !minPreset ||
          px < minPixels ||
          (px === minPixels &&
            (pNative > (minPreset.is_native ? 1 : 0) ||
              (pNative === (minPreset.is_native ? 1 : 0) &&
                pHidpi > (minPreset.is_hidpi ? 1 : 0))))
        ) {
          minPreset = p;
          minPixels = px;
        }
        if (!isWithinHighRefreshSweetSpot(pw, ph, fps, codec)) return;
        var bNative = best && best.is_native ? 1 : 0;
        var bHidpi = best && best.is_hidpi ? 1 : 0;
        if (
          !best ||
          px > bestPixels ||
          (px === bestPixels &&
            (pNative > bNative || (pNative === bNative && pHidpi >= bHidpi)))
        ) {
          best = p;
          bestPixels = px;
        }
      });
      if (best) return { width: Number(best.width), height: Number(best.height) };
      if (minPreset) return { width: Number(minPreset.width), height: Number(minPreset.height) };
      return null;
    }

    function evaluateHighRefreshAdvisoryLocal(w, h, fps, codec) {
      var wn = Number(w) || 0;
      var hn = Number(h) || 0;
      var fn = Number(fps) || 0;
      var c = normalizeCodec(codec) || 'h264';
      if (fn < HIGH_REFRESH_FPS_THRESHOLD || wn <= 0 || hn <= 0) {
        return { level: 'optimal', reason: 'optimal', can_enable_hevc: false };
      }
      var rate = wn * hn * fn;
      var presets = Array.isArray(streamState.presets) ? streamState.presets : [];
      if (c === 'hevc') {
        if (rate <= HEVC_HIGH_REFRESH_MAX_PIXEL_RATE) {
          return { level: 'optimal', reason: 'optimal', can_enable_hevc: false };
        }
        var recHevc = selectRecommendedPreset(presets, fn, 'hevc');
        return {
          level: 'above_sweet_spot',
          reason: 'hevc_over_budget',
          can_enable_hevc: false,
          recommended_width: recHevc ? recHevc.width : null,
          recommended_height: recHevc ? recHevc.height : null
        };
      }
      if (c === 'av1') {
        if (rate <= AV1_HIGH_REFRESH_MAX_PIXEL_RATE) {
          return { level: 'optimal', reason: 'optimal', can_enable_hevc: false };
        }
        var recAv1 = selectRecommendedPreset(presets, fn, 'av1');
        return {
          level: 'above_sweet_spot',
          reason: 'hevc_over_budget',
          can_enable_hevc: false,
          recommended_width: recAv1 ? recAv1.width : null,
          recommended_height: recAv1 ? recAv1.height : null
        };
      }
      if (rate <= H264_HIGH_REFRESH_MAX_PIXEL_RATE) {
        return { level: 'optimal', reason: 'optimal', can_enable_hevc: false };
      }
      if (canUseHevc()) {
        var recUp = selectRecommendedPreset(presets, fn, 'hevc');
        return {
          level: rate <= HEVC_HIGH_REFRESH_MAX_PIXEL_RATE ? 'suggest_hevc' : 'above_sweet_spot',
          reason: 'h264_suggest_hevc',
          can_enable_hevc: true,
          recommended_width: recUp ? recUp.width : null,
          recommended_height: recUp ? recUp.height : null
        };
      }
      var recH264 = selectRecommendedPreset(presets, fn, 'h264');
      return {
        level: 'above_sweet_spot',
        reason: 'h264_no_hevc',
        can_enable_hevc: false,
        recommended_width: recH264 ? recH264.width : null,
        recommended_height: recH264 ? recH264.height : null
      };
    }

    function formatRecommendedTarget(adv) {
      var rw = adv && Number(adv.recommended_width);
      var rh = adv && Number(adv.recommended_height);
      var targetCodec = adv && adv.can_enable_hevc ? 'hevc' : effectiveCodec();
      var nativeInSweetSpot =
        streamState.nativeWidth > 0 &&
        streamState.nativeHeight > 0 &&
        isWithinHighRefreshSweetSpot(
          streamState.nativeWidth,
          streamState.nativeHeight,
          streamState.fps,
          targetCodec
        );
      if (isFinite(rw) && rw > 0 && isFinite(rh) && rh > 0) {
        if (
          streamState.nativeWidth > 0 &&
          Math.abs(rw - streamState.nativeWidth) <= 2 &&
          Math.abs(rh - streamState.nativeHeight) <= 2
        ) {
          return '原生 ' + rw + '×' + rh;
        }
        return nativeInSweetSpot ? rw + '×' + rh + ' 或原生分辨率' : rw + '×' + rh;
      }
      if (nativeInSweetSpot) {
        return '原生 ' + streamState.nativeWidth + '×' + streamState.nativeHeight;
      }
      return '较低分辨率';
    }

    function formatHudResolution(resText, snap) {
      var clean = String(resText || '').trim();
      if (!clean) return '';
      var hasSnapDisplay =
        snap && Number(snap.display_width) > 0 && Number(snap.display_height) > 0;
      var dispW = hasSnapDisplay ? Number(snap.display_width) : streamState.displayWidth;
      var dispH = hasSnapDisplay ? Number(snap.display_height) : streamState.displayHeight;
      var dispHidpi = hasSnapDisplay ? Boolean(snap.display_hidpi) : streamState.displayHidpi;
      var body = clean;
      if (snap && snap.resolution_label && (hasSnapDisplay || streamState.displayWidth === 0)) {
        body = String(snap.resolution_label).trim() || clean;
      } else {
        var m = clean.match(/^(\d+)\s*[x×]\s*(\d+)$/i);
        if (m) {
          var sw = Number(m[1]);
          var sh = Number(m[2]);
          body =
            dispHidpi && dispW > 0 && dispH > 0 && (dispW !== sw || dispH !== sh)
              ? dispW + '×' + dispH + ' HiDPI (' + sw + 'x' + sh + ')'
              : sw + 'x' + sh;
        }
      }
      var tag = formatCodecHudTag(streamState.codec);
      if (!tag) return body;
      return body + ' · ' + tag;
    }

    function syncCodecMenuUi() {
      var cur = effectiveCodec();
      var av1Visible = cur === 'av1' || hostSupportsAv1();
      var av1Allowed = cur === 'av1' || canUseAv1();
      if (codecAv1Btn) {
        var isAv1 = cur === 'av1';
        codecAv1Btn.hidden = !av1Visible;
        codecAv1Btn.setAttribute('aria-checked', isAv1 ? 'true' : 'false');
        codecAv1Btn.setAttribute('aria-disabled', av1Allowed ? 'false' : 'true');
        codecAv1Btn.title = av1Allowed
          ? 'AV1 硬件编解码：高压缩率与屏幕内容锐化，适合办公与弱网/中继'
          : '当前主机或本机解码端不支持 AV1 硬件编解码';
        var av1c = codecAv1Btn.querySelector('.sn-check');
        if (av1c) av1c.hidden = !isAv1;
      }
      var hevcAllowed = !IS_TAURI || !hasDisplayConfig || canUseHevc();
      if (codecHevcBtn) {
        var isHevc = cur === 'hevc';
        codecHevcBtn.setAttribute('aria-checked', isHevc ? 'true' : 'false');
        codecHevcBtn.setAttribute('aria-disabled', hevcAllowed ? 'false' : 'true');
        codecHevcBtn.title = hevcAllowed
          ? 'HEVC (H.265) 硬件编码：高分辨率与 120Hz+ 高刷推荐'
          : '当前主机或本机解码端不支持 HEVC 硬件编解码';
        var hc = codecHevcBtn.querySelector('.sn-check');
        if (hc) hc.hidden = !isHevc;
      }
      if (codecH264Btn) {
        var isH264 = cur === 'h264';
        codecH264Btn.setAttribute('aria-checked', isH264 ? 'true' : 'false');
        var ac = codecH264Btn.querySelector('.sn-check');
        if (ac) ac.hidden = !isH264;
      }
    }

    function syncAdvisoryHints() {
      var msg = '';
      if (!IS_TAURI || hasDisplayConfig) {
        var adv = evaluateHighRefreshAdvisoryLocal(
          streamState.width,
          streamState.height,
          streamState.fps,
          effectiveCodec()
        );
        if (adv && adv.level !== 'optimal') {
          var recText = formatRecommendedTarget(adv);
          if (adv.reason === 'h264_suggest_hevc') {
            if (adv.level === 'suggest_hevc') {
              msg = '当前 H.264 超出高刷甜点，开启 HEVC 即可跑满高刷帧率。';
            } else {
              msg =
                '当前 H.264 在此分辨率高刷下受硬编限制（约 60fps），建议开启 HEVC，满帧推荐 ' +
                recText +
                '。';
            }
          } else if (adv.reason === 'h264_no_hevc') {
            msg =
              '当前 H.264 在此分辨率高刷下受硬编限制，追求满帧建议切至 ' + recText + '。';
          } else if (adv.reason === 'hevc_over_budget') {
            msg =
              '当前分辨率超过高刷满帧甜点，动态画面可能低于目标帧率；满帧推荐 ' + recText + '。';
          }
        }
      }
      [qualityAdvisoryHintEl, screenAdvisoryHintEl, screenResAdvisoryHintEl].forEach(function (
        el
      ) {
        if (!el) return;
        if (msg) {
          el.textContent = msg;
          el.hidden = false;
        } else {
          el.textContent = '';
          el.hidden = true;
        }
      });
    }

    var PRIMARY_RESOLUTION_LIMIT = 4;
    var COMMON_RES_TIERS = [
      [
        { w: 2560, h: 1440 },
        { w: 2560, h: 1600 }
      ],
      [
        { w: 1920, h: 1080 },
        { w: 1920, h: 1200 }
      ],
      [
        { w: 1280, h: 720 },
        { w: 1280, h: 800 }
      ],
      [
        { w: 3840, h: 2160 },
        { w: 3024, h: 1964 }
      ]
    ];

    function getMenuPresets() {
      var list = Array.isArray(streamState.presets) ? streamState.presets.slice() : [];
      if (streamState.width > 0 && streamState.height > 0) {
        var hasActive = list.some(isPresetActive);
        if (!hasActive) {
          var useDisplayMode =
            streamState.displayWidth > 0 &&
            streamState.displayHeight > 0 &&
            streamState.hasServerPresets;
          var curW = useDisplayMode ? streamState.displayWidth : streamState.width;
          var curH = useDisplayMode ? streamState.displayHeight : streamState.height;
          var curHidpi = useDisplayMode ? Boolean(streamState.displayHidpi) : false;
          var matchesNative =
            streamState.nativeWidth > 0 &&
            streamState.nativeHeight > 0 &&
            Math.abs(curW - streamState.nativeWidth) <= 2 &&
            Math.abs(curH - streamState.nativeHeight) <= 2;
          var hasNativeInList = list.some(function (p) {
            return Boolean(p && p.is_native);
          });
          list.unshift({
            width: curW,
            height: curH,
            label: curW + ' × ' + curH + (curHidpi ? ' (HiDPI)' : ''),
            is_native: matchesNative || !hasNativeInList,
            is_hidpi: curHidpi,
            is_current_unlisted: true
          });
        }
      }
      return list;
    }

    function partitionPresetsForMenu(presets, primaryLimit) {
      var list = Array.isArray(presets) ? presets : [];
      var limit = Math.max(1, Number(primaryLimit) || PRIMARY_RESOLUTION_LIMIT);
      if (list.length <= limit) {
        var smallPrimary = list.slice();
        smallPrimary.sort(function (a, b) {
          if (Boolean(a.is_native) !== Boolean(b.is_native)) {
            return a.is_native ? -1 : 1;
          }
          if (Boolean(a.is_current_unlisted) !== Boolean(b.is_current_unlisted)) {
            return a.is_current_unlisted ? -1 : 1;
          }
          var dh = (Number(b.height) || 0) - (Number(a.height) || 0);
          if (dh !== 0) return dh;
          return (Number(b.width) || 0) - (Number(a.width) || 0);
        });
        return { primary: smallPrimary, rest: [] };
      }
      var chosen = new Array(list.length);
      var primary = [];
      function pick(idx) {
        if (primary.length < limit && idx >= 0 && idx < list.length && !chosen[idx]) {
          chosen[idx] = true;
          primary.push(list[idx]);
        }
      }
      var nativeIdx = -1;
      for (var i = 0; i < list.length; i += 1) {
        if (list[i] && list[i].is_native) {
          nativeIdx = i;
          break;
        }
      }
      if (nativeIdx < 0 && streamState.nativeWidth > 0 && streamState.nativeHeight > 0) {
        for (var ni = 0; ni < list.length; ni += 1) {
          var nw = Number(list[ni] && list[ni].width) || 0;
          var nh = Number(list[ni] && list[ni].height) || 0;
          if (
            Math.abs(nw - streamState.nativeWidth) <= 2 &&
            Math.abs(nh - streamState.nativeHeight) <= 2
          ) {
            nativeIdx = ni;
            break;
          }
        }
      }
      if (nativeIdx >= 0) pick(nativeIdx);

      for (var ui = 0; ui < list.length; ui += 1) {
        if (list[ui] && list[ui].is_current_unlisted) {
          pick(ui);
          break;
        }
      }

      var refW =
        (nativeIdx >= 0 && Number(list[nativeIdx].width)) ||
        Number(streamState.nativeWidth) ||
        Number(streamState.width) ||
        16;
      var refH =
        (nativeIdx >= 0 && Number(list[nativeIdx].height)) ||
        Number(streamState.nativeHeight) ||
        Number(streamState.height) ||
        9;
      var refAspect = refW > 0 && refH > 0 ? refW / refH : 16 / 9;

      for (var ti = 0; ti < COMMON_RES_TIERS.length && primary.length < limit; ti += 1) {
        var tier = COMMON_RES_TIERS[ti];
        var bestTierIdx = -1;
        var bestAspectDiff = Infinity;
        for (var ci = 0; ci < tier.length; ci += 1) {
          var cand = tier[ci];
          for (var li = 0; li < list.length; li += 1) {
            if (chosen[li] || !list[li]) continue;
            var pw = Number(list[li].width) || 0;
            var ph = Number(list[li].height) || 0;
            if (Math.abs(pw - cand.w) <= 2 && Math.abs(ph - cand.h) <= 2) {
              var aspectDiff = ph > 0 ? Math.abs(pw / ph - refAspect) : Infinity;
              if (aspectDiff < bestAspectDiff - 0.02) {
                bestAspectDiff = aspectDiff;
                bestTierIdx = li;
              }
              break;
            }
          }
        }
        if (bestTierIdx >= 0) pick(bestTierIdx);
      }

      var rec = selectRecommendedPreset(list, streamState.fps, effectiveCodec());
      if (rec) {
        for (var k = 0; k < list.length; k += 1) {
          if (Number(list[k].width) === rec.width && Number(list[k].height) === rec.height) {
            pick(k);
            break;
          }
        }
      }

      var maxIdx = -1;
      var maxW = -1;
      var maxH = -1;
      for (var m = 0; m < list.length; m += 1) {
        var mw = Number(list[m] && list[m].width) || 0;
        var mh = Number(list[m] && list[m].height) || 0;
        if (mw > maxW || (mw === maxW && mh > maxH)) {
          maxW = mw;
          maxH = mh;
          maxIdx = m;
        }
      }
      if (maxIdx >= 0) pick(maxIdx);

      for (var hIdx = 0; hIdx < list.length && primary.length < limit; hIdx += 1) {
        if (list[hIdx] && list[hIdx].is_hidpi) pick(hIdx);
      }
      for (var fIdx = 0; fIdx < list.length && primary.length < limit; fIdx += 1) {
        pick(fIdx);
      }

      primary.sort(function (a, b) {
        if (Boolean(a.is_native) !== Boolean(b.is_native)) {
          return a.is_native ? -1 : 1;
        }
        if (Boolean(a.is_current_unlisted) !== Boolean(b.is_current_unlisted)) {
          return a.is_current_unlisted ? -1 : 1;
        }
        var dh = (Number(b.height) || 0) - (Number(a.height) || 0);
        if (dh !== 0) return dh;
        return (Number(b.width) || 0) - (Number(a.width) || 0);
      });

      var rest = [];
      for (var rIdx = 0; rIdx < list.length; rIdx += 1) {
        if (!chosen[rIdx]) rest.push(list[rIdx]);
      }
      rest.sort(function (a, b) {
        var dh = (Number(b.height) || 0) - (Number(a.height) || 0);
        if (dh !== 0) return dh;
        return (Number(b.width) || 0) - (Number(a.width) || 0);
      });
      return { primary: primary, rest: rest };
    }

    function createSvgIcon(symbolId, size) {
      var svg = document.createElementNS(SVG_NS, 'svg');
      svg.setAttribute('class', 'sn-ico');
      svg.setAttribute('width', String(size));
      svg.setAttribute('height', String(size));
      svg.setAttribute('aria-hidden', 'true');
      var use = document.createElementNS(SVG_NS, 'use');
      use.setAttribute('href', '#' + symbolId);
      svg.appendChild(use);
      return svg;
    }

    function buildFallbackPresets(baseW, baseH) {
      var bw = Math.round(Number(baseW) || 0);
      var bh = Math.round(Number(baseH) || 0);
      if (!(bw > 0 && bh > 0)) return DEFAULT_MOCK_PRESETS.slice();
      var scales = [1, 0.85, 0.72, 0.55];
      var seen = Object.create(null);
      var list = [];
      scales.forEach(function (scale, idx) {
        var w = idx === 0 ? bw : Math.max(2, Math.round((bw * scale) / 2) * 2);
        var h = idx === 0 ? bh : Math.max(2, Math.round((bh * scale) / 2) * 2);
        if (idx > 0 && (w < 640 || h < 360)) return;
        var key = w + 'x' + h;
        if (seen[key]) return;
        seen[key] = true;
        list.push({
          width: w,
          height: h,
          label: w + ' × ' + h,
          is_native: idx === 0
        });
      });
      return list;
    }

    function formatPresetLabel(preset, w, h) {
      var raw = preset && preset.label ? String(preset.label).trim() : '';
      if (!raw) {
        raw = w + ' × ' + h;
      }
      raw = raw.replace(/^原生\s+/, '').replace(/\s*[（(]\s*原生\s*[)）]\s*$/, '');
      if (preset && preset.is_hidpi && raw.indexOf('(HiDPI)') === -1) {
        raw += ' (HiDPI)';
      }
      return raw || w + ' × ' + h;
    }

    function isPresetActive(preset) {
      if (!preset) return false;
      var w = Number(preset.width) || 0;
      var h = Number(preset.height) || 0;
      if (!(w > 0 && h > 0)) return false;
      if (
        streamState.displayWidth > 0 &&
        streamState.displayHeight > 0 &&
        streamState.hasServerPresets
      ) {
        if (
          Math.abs(streamState.displayWidth - w) > 2 ||
          Math.abs(streamState.displayHeight - h) > 2
        ) {
          return false;
        }
        var presets = Array.isArray(streamState.presets) ? streamState.presets : [];
        var hasOppositeHidpi = presets.some(function (other) {
          if (!other) return false;
          var ow = Number(other.width) || 0;
          var oh = Number(other.height) || 0;
          return (
            Math.abs(ow - w) <= 2 &&
            Math.abs(oh - h) <= 2 &&
            Boolean(other.is_hidpi) !== Boolean(preset.is_hidpi)
          );
        });
        if (hasOppositeHidpi) {
          return Boolean(preset.is_hidpi) === Boolean(streamState.displayHidpi);
        }
        return true;
      }
      if (!(streamState.width > 0 && streamState.height > 0)) return false;
      return Math.abs(streamState.width - w) <= 2 && Math.abs(streamState.height - h) <= 2;
    }

    function findMatchingPreset(presets, target) {
      if (!Array.isArray(presets) || !target) return null;
      var exact = null;
      var near = null;
      presets.forEach(function (p) {
        var pw = Number(p && p.width);
        var ph = Number(p && p.height);
        if (!(pw > 0 && ph > 0)) return;
        if (pw === target.width && ph === target.height && !exact) {
          exact = { width: pw, height: ph };
        } else if (
          !near &&
          Math.abs(pw - target.width) <= 2 &&
          Math.abs(ph - target.height) <= 2
        ) {
          near = { width: pw, height: ph };
        }
      });
      return exact || near;
    }

    function maybeAutoApplySavedResolution() {
      /* 首次连接保持被控端当前原始分辨率，不自动套用历史全局分辨率偏好 */
      autoAppliedSavedRes = true;
    }

    function buildHighRefreshSwitchToast(targetW, targetH, targetFps, prevCodec, actionLabel) {
      var autoUpgradedHevc =
        prevCodec === 'h264' &&
        userPinnedCodec !== 'h264' &&
        canUseHevc() &&
        !isWithinHighRefreshSweetSpot(targetW, targetH, targetFps, 'h264');
      var nextCodec = autoUpgradedHevc ? 'hevc' : prevCodec;
      var adv = evaluateHighRefreshAdvisoryLocal(targetW, targetH, targetFps, nextCodec);
      var recText = formatRecommendedTarget(adv);
      if (autoUpgradedHevc) {
        if (adv.level === 'above_sweet_spot') {
          return {
            autoHevc: true,
            text:
              actionLabel +
              '并已自动开启 HEVC；超过高刷满帧甜点，满帧推荐 ' +
              recText
          };
        }
        return {
          autoHevc: true,
          text: actionLabel + '，已自动开启 HEVC 以保障高刷流畅度'
        };
      }
      if (adv.level === 'above_sweet_spot') {
        if (adv.reason === 'h264_no_hevc') {
          return {
            autoHevc: false,
            text:
              actionLabel +
              '；当前 H.264 受硬编限制（约 60fps），满帧建议选 ' +
              recText
          };
        }
        return {
          autoHevc: false,
          text:
            actionLabel +
            '；超过高刷满帧甜点（实测约 80fps），满帧建议选 ' +
            recText
        };
      }
      return { autoHevc: false, text: '' };
    }

    function selectResolutionPreset(w, h) {
      var targetW = Number(w);
      var targetH = Number(h);
      var targetFps = Number(streamState.fps || 60);
      var prevWidth = streamState.width;
      var prevHeight = streamState.height;
      var prevDisplayWidth = streamState.displayWidth;
      var prevDisplayHeight = streamState.displayHeight;
      var prevDisplayHidpi = streamState.displayHidpi;
      var prevRawCodec = streamState.codec;
      var prevPreferred = preferredResolution;
      var prevCodec = effectiveCodec();
      var feedback = buildHighRefreshSwitchToast(
        targetW,
        targetH,
        targetFps,
        prevCodec,
        '已切换至 ' + targetW + '×' + targetH
      );
      streamState.width = targetW;
      streamState.height = targetH;
      streamState.displayWidth = 0;
      streamState.displayHeight = 0;
      streamState.displayHidpi = false;
      if (feedback.autoHevc) {
        streamState.codec = 'hevc';
        syncCodecMenuUi();
      }
      renderAllResolutionLists();
      syncAdvisoryHints();
      if (hudRows.length >= 8) {
        hudRows[7].textContent = formatHudResolution(targetW + 'x' + targetH);
      }
      preferredResolution = { width: targetW, height: targetH };
      closePopover();
      if (IS_TAURI) {
        if (typeof Bridge.saveStreamPrefs === 'function') {
          Bridge.saveStreamPrefs({
            resolutionWidth: targetW,
            resolutionHeight: targetH
          }).catch(function () {});
        }
        pendingUserResTarget = {
          width: targetW,
          height: targetH,
          suppressConfirmToast: Boolean(feedback.text)
        };
        Bridge.sessionCommand({
          type: 'set_stream_params',
          width: targetW,
          height: targetH,
          fps: targetFps
        }).catch(function (err) {
          pendingUserResTarget = null;
          streamState.width = prevWidth;
          streamState.height = prevHeight;
          streamState.displayWidth = prevDisplayWidth;
          streamState.displayHeight = prevDisplayHeight;
          streamState.displayHidpi = prevDisplayHidpi;
          streamState.codec = prevRawCodec;
          preferredResolution = prevPreferred;
          syncCodecMenuUi();
          renderAllResolutionLists();
          if (hudRows.length >= 8 && prevWidth > 0 && prevHeight > 0) {
            hudRows[7].textContent = formatHudResolution(prevWidth + 'x' + prevHeight);
          }
          toast('切换分辨率失败：' + String(err || '未知错误'));
        });
        toast(feedback.text || '正在切换分辨率至 ' + targetW + '×' + targetH + '…');
      } else {
        toast(feedback.text || '已切换分辨率至 ' + targetW + '×' + targetH);
      }
    }

    function appendResolutionButton(container, preset, isNestedItem, recSweetSpot) {
      var w = Number(preset.width) || 0;
      var h = Number(preset.height) || 0;
      if (!(w > 0 && h > 0)) return;
      var isActive = isPresetActive(preset);

      var btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'sn-submenu__item';
      btn.setAttribute('role', 'menuitemradio');
      btn.setAttribute('aria-checked', isActive ? 'true' : 'false');
      btn.setAttribute('data-res-width', String(w));
      btn.setAttribute('data-res-height', String(h));

      var check = document.createElement('span');
      check.className = 'sn-check';
      check.hidden = !isActive;
      check.appendChild(createSvgIcon('i-check', 14));
      btn.appendChild(check);

      var label = document.createElement('span');
      label.className = 'sn-res-label';
      label.textContent = formatPresetLabel(preset, w, h);
      btn.appendChild(label);

      var badgeText = '';
      var badgeClass = 'sn-res-badge';
      var curFps = Number(streamState.fps) || 0;
      var curCodec = effectiveCodec();
      if (preset.is_native) {
        badgeText = '原生';
      } else if (curFps >= HIGH_REFRESH_FPS_THRESHOLD) {
        if (
          recSweetSpot &&
          recSweetSpot.width === w &&
          recSweetSpot.height === h &&
          isWithinHighRefreshSweetSpot(w, h, curFps, curCodec)
        ) {
          badgeText = '高刷推荐';
        } else if (!isWithinHighRefreshSweetSpot(w, h, curFps, curCodec)) {
          badgeText =
            curCodec === 'h264' &&
            canUseHevc() &&
            isWithinHighRefreshSweetSpot(w, h, curFps, 'hevc')
              ? '建议 HEVC'
              : '高负载';
          badgeClass = 'sn-res-badge sn-res-badge--warn';
        }
      }
      if (badgeText) {
        var badge = document.createElement('span');
        badge.className = badgeClass;
        badge.textContent = badgeText;
        btn.appendChild(badge);
      }

      if (!isNestedItem) {
        btn.addEventListener('pointerenter', function () {
          if (typeof scheduleNestedClose === 'function') scheduleNestedClose();
        });
      }
      btn.addEventListener('click', function (e) {
        e.preventDefault();
        selectResolutionPreset(w, h);
      });

      container.appendChild(btn);
    }

    function renderMoreResolutionList(presets, recSweetSpot) {
      if (!screenMoreResListEl) return;
      while (screenMoreResListEl.firstChild) {
        screenMoreResListEl.removeChild(screenMoreResListEl.firstChild);
      }
      presets.forEach(function (preset) {
        appendResolutionButton(screenMoreResListEl, preset, true, recSweetSpot);
      });
    }

    function renderResolutionList(container) {
      if (!container) return;
      while (container.firstChild) {
        container.removeChild(container.firstChild);
      }
      var presets = getMenuPresets();
      var recSweetSpot = selectRecommendedPreset(presets, streamState.fps, effectiveCodec());
      var split = partitionPresetsForMenu(presets, PRIMARY_RESOLUTION_LIMIT);
      var primary = split.primary;
      var rest = split.rest;
      if (!rest.length) {
        primary.forEach(function (preset) {
          appendResolutionButton(container, preset, false, recSweetSpot);
        });
        return;
      }

      primary.forEach(function (preset) {
        appendResolutionButton(container, preset, false, recSweetSpot);
      });

      var activeRestPreset = null;
      for (var ai = 0; ai < rest.length; ai += 1) {
        if (isPresetActive(rest[ai])) {
          activeRestPreset = rest[ai];
          break;
        }
      }
      var moreActive = Boolean(activeRestPreset);
      var moreBtn = document.createElement('button');
      moreBtn.type = 'button';
      moreBtn.className = 'sn-submenu__item';
      moreBtn.setAttribute('role', 'menuitem');
      moreBtn.setAttribute('aria-haspopup', 'menu');
      moreBtn.setAttribute('aria-expanded', 'false');

      var check = document.createElement('span');
      check.className = 'sn-check';
      check.hidden = !moreActive;
      check.appendChild(createSvgIcon('i-check', 14));
      moreBtn.appendChild(check);

      var label = document.createElement('span');
      label.className = 'sn-res-label';
      label.textContent = '更多';
      moreBtn.appendChild(label);

      if (activeRestPreset) {
        var activeHint = document.createElement('span');
        activeHint.className = 'sn-menu__shortcut';
        activeHint.textContent =
          Number(activeRestPreset.width) + '×' + Number(activeRestPreset.height);
        moreBtn.appendChild(activeHint);
      }

      var chevronWrap = document.createElement('span');
      chevronWrap.className = 'sn-menu__chevron';
      chevronWrap.appendChild(createSvgIcon('i-chevron-right', 14));
      moreBtn.appendChild(chevronWrap);

      var openMore = function () {
        if (typeof cancelNestedClose === 'function') cancelNestedClose();
        renderMoreResolutionList(rest, recSweetSpot);
        if (typeof openNestedMenu === 'function' && screenMoreEl) {
          openNestedMenu(moreBtn, screenMoreEl);
        }
      };
      moreBtn.addEventListener('pointerenter', openMore);
      moreBtn.addEventListener('focus', openMore);
      moreBtn.addEventListener('click', function (e) {
        e.preventDefault();
        openMore();
      });

      container.appendChild(moreBtn);
    }

    function renderAllResolutionLists() {
      renderResolutionList(screenMainResListEl);
      renderResolutionList(screenResListEl);
      if (screenMoreEl && !screenMoreEl.hidden) {
        var presets = getMenuPresets();
        var recSweetSpot = selectRecommendedPreset(presets, streamState.fps, effectiveCodec());
        var split = partitionPresetsForMenu(presets, PRIMARY_RESOLUTION_LIMIT);
        if (split.rest.length) {
          renderMoreResolutionList(split.rest, recSweetSpot);
        } else if (typeof closeNestedMenu === 'function') {
          closeNestedMenu();
        }
      }
      syncAdvisoryHints();
    }

    function handleFitSessionWindow(e) {
      if (e) e.preventDefault();
      closePopover();
      if (IS_TAURI && typeof Bridge.fitSessionWindow === 'function') {
        Bridge.fitSessionWindow()
          .then(function () {
            toast('已适配窗口比例，消除黑边');
          })
          .catch(function (err) {
            toast('适配窗口比例失败：' + String(err || '未知错误'));
          });
        return;
      }
      toast('已适配窗口比例，消除黑边');
    }

    syncCodecMenuUi();
    syncFpsMenuUi(streamState.fps);
    renderAllResolutionLists();

    /* ── S4 HUD 显隐（控制中心 → 更多 → 显示网络状态）─────────────── */
    if (showHudBtn) {
      showHudBtn.addEventListener('click', function (e) {
        e.preventDefault();
        var show = hudEl ? hudEl.hidden : true;
        applyHudVisibility(show, true);
        toast(show ? '已显示网络状态' : '已隐藏网络状态');
        closePopover();
      });
    }

    var prefsLoaded = false;
    var displaysRequested = false;
    var initialSessionPrefsApplied = false;

    function normalizePrivacyPreset(p) {
      if (p === 'custom') return 'custom';
      return PRESET_LABELS[p] ? p : 'preset-1';
    }

    function requestSessionDisplaysOnce() {
      if (displaysRequested) return;
      if (IS_TAURI && typeof Bridge.listSessionDisplays === 'function') {
        displaysRequested = true;
        Bridge.listSessionDisplays().catch(function () {
          displaysRequested = false;
        });
      }
    }

    function applySavedSessionPrefsIfReady() {
      if (
        initialSessionPrefsApplied ||
        !prefsLoaded ||
        !realSessionActive ||
        sessionLifecycleState !== 'active' ||
        watchMode
      ) {
        return;
      }
      initialSessionPrefsApplied = true;
      if (privacyState.mode && privacyState.mode !== 'off') {
        applyPrivacyMode(privacyState.mode, privacyState.preset, null, false, false);
      }
      if (hostAudioState.muted) {
        applyHostSystemMute(true, hostAudioState.restoreOnExit, false, false);
      }
      if (peripheralsState.mouseMode && peripheralsState.mouseMode !== 'smart') {
        applyMouseMode(peripheralsState.mouseMode, false, false);
      }
      if (peripheralsState.sendSystemShortcuts) {
        applySystemShortcuts(true, peripheralsState.shortcutExceptions, false, false);
      }
    }

    if (IS_TAURI && typeof Bridge.getAppPrefs === 'function') {
      Bridge.getAppPrefs()
        .then(function (prefs) {
          if (!prefs || typeof prefs !== 'object') return;
          applyHudVisibility(prefs.showHud !== false, false);
          applyLockOnExit(Boolean(prefs.lockOnExit), false, false);
          if (prefs.bitratePreset || prefs.bitrateBps) {
            syncBitrateMenuUi(prefs.bitratePreset || prefs.bitrateBps);
          } else {
            syncBitrateMenuUi('auto');
          }
          var savedFps = Number(prefs.fps);
          if (isFinite(savedFps) && savedFps > 0 && !seenNegotiated) {
            streamState.fps = savedFps;
            syncFpsMenuUi(savedFps);
          }
          var rw = Number(prefs.resolutionWidth);
          var rh = Number(prefs.resolutionHeight);
          if (isFinite(rw) && rw > 0 && isFinite(rh) && rh > 0) {
            preferredResolution = { width: rw, height: rh };
            maybeAutoApplySavedResolution();
          }
          if (!hasActiveSessionSecurity && typeof prefs.defaultEncryptConnection === 'boolean') {
            linkSecurityState.encryptConnection = prefs.defaultEncryptConnection;
            syncLinkSecurityUi();
          }
          if (typeof prefs.privacyMode === 'string') {
            privacyState.mode = prefs.privacyMode;
          }
          if (typeof prefs.privacyPreset === 'string' && prefs.privacyPreset) {
            privacyState.preset = normalizePrivacyPreset(prefs.privacyPreset);
          }
          if (typeof prefs.hostMuteOnConnect === 'boolean') {
            hostAudioState.muted = prefs.hostMuteOnConnect;
          }
          if (typeof prefs.hostRestoreAudioOnExit === 'boolean') {
            hostAudioState.restoreOnExit = prefs.hostRestoreAudioOnExit;
          }
          if (typeof prefs.sendSystemShortcuts === 'boolean') {
            peripheralsState.sendSystemShortcuts = prefs.sendSystemShortcuts;
          }
          if (Array.isArray(prefs.shortcutExceptions)) {
            peripheralsState.shortcutExceptions = prefs.shortcutExceptions.slice();
          }
          if (typeof prefs.mouseMode === 'string' && prefs.mouseMode) {
            peripheralsState.mouseMode = prefs.mouseMode;
          }
          if (
            !hasActiveSessionConnectionMode &&
            typeof prefs.connectionMode === 'string' &&
            prefs.connectionMode
          ) {
            syncConnectionModeUi(prefs.connectionMode);
          }
          prefsLoaded = true;
          syncPrivacyAndHostAudioUi();
          syncPeripheralsUi();
          applySavedSessionPrefsIfReady();
          maybeSyncAutoBitrate();
        })
        .catch(function () {});
    }
    if (IS_TAURI && typeof Bridge.getPrivacyCustomImage === 'function') {
      Bridge.getPrivacyCustomImage()
        .then(function (dataUrl) {
          if (typeof dataUrl === 'string' && dataUrl.indexOf('data:image/') === 0) {
            privacyState.customDataUrl = dataUrl;
            syncPrivacyModalUi();
          }
        })
        .catch(function () {});
    }
    var hasActiveSessionSecurity = false;
    if (IS_TAURI && typeof Bridge.getSecurityPrefs === 'function') {
      Bridge.getSecurityPrefs()
        .then(function (sec) {
          if (!sec || typeof sec !== 'object') return;
          if (!hasActiveSessionSecurity && typeof sec.defaultEncryptConnection === 'boolean') {
            linkSecurityState.encryptConnection = sec.defaultEncryptConnection;
            syncLinkSecurityUi();
          }
        })
        .catch(function () {});
    }
    if (IS_TAURI && typeof Bridge.getActiveSessionInfo === 'function') {
      var applyActiveSessionMeta = function (info) {
        if (!info || typeof info !== 'object') return;
        if (!info.active) return;
        if (typeof info.connectionMode === 'string' && info.connectionMode) {
          hasActiveSessionConnectionMode = true;
          syncConnectionModeUi(info.connectionMode);
        }
        hasActiveSessionSecurity = true;
        if (typeof info.mtlsActive === 'boolean' && info.connected) {
          linkSecurityState.encryptConnection = info.mtlsActive;
        } else if (typeof info.encryptConnection === 'boolean') {
          linkSecurityState.encryptConnection = info.encryptConnection;
        }
        if (info.peerCertFingerprint) {
          linkSecurityState.peerFingerprint = String(info.peerCertFingerprint);
        }
        if (info.transport) {
          linkSecurityState.transport = info.transport;
        }
        syncLinkSecurityUi();
      };
      Bridge.getActiveSessionInfo()
        .then(applyActiveSessionMeta)
        .catch(function () {});
      if (typeof Bridge.onActiveSessionState === 'function') {
        Bridge.onActiveSessionState(applyActiveSessionMeta);
      }
    }
    syncConnectionModeUi(currentConnectionMode);
    syncLinkSecurityUi();

    /* ════════════════════════════════════════════════════════════
     * 浮层管理（§7.4：点锚点开合、点外部关闭、同时只允许一个）
     * ════════════════════════════════════════════════════════════ */
    var open = null; /* { el, anchor, align } */

    function setArrow(el, anchor) {
      if (!el.classList.contains('sn-security')) return;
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
      var bounds = win.getBoundingClientRect();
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

    function closePopover() {
      if (!open) return;
      open.el.hidden = true;
      if (open.anchor && open.anchor.setAttribute) {
        open.anchor.setAttribute('aria-expanded', 'false');
      }
      closeSubmenu();
      open = null;
    }

    function openPopover(el, anchor, align) {
      if (open && open.el === el) {
        closePopover();
        return;
      }
      closePopover();
      el.hidden = false;
      open = { el: el, anchor: anchor, align: align };
      place(el, anchor, align);
      if (anchor && anchor.setAttribute) {
        anchor.setAttribute('aria-expanded', 'true');
      }
    }

    function onOutsidePointer(e) {
      if (!open) return;
      if (open.el.contains(e.target)) return;
      if (open.anchor && open.anchor.contains(e.target)) return;
      if (activeSubmenuEl && !activeSubmenuEl.hidden && activeSubmenuEl.contains(e.target)) return;
      if (activeNestedEl && !activeNestedEl.hidden && activeNestedEl.contains(e.target)) return;
      closePopover();
    }

    document.addEventListener('pointerdown', onOutsidePointer, true);

    /* ── S2 安全状态气泡 & 防窥隐私幕布 & 被控端静音 & 外设 & 虚拟屏 ── */
    var secPrivacy = document.getElementById('sec-privacy');
    var secPrivacyDesc = document.getElementById('sec-privacy-desc');
    var secMute = document.getElementById('sec-mute');
    var secLock = document.getElementById('sec-lock');
    var secMuteValue = document.getElementById('sec-mute-value');
    var secLockValue = document.getElementById('sec-lock-value');
    var warningPill = document.getElementById('security-warning');

    var privacyState = {
      mode: 'off',
      preset: 'preset-1',
      customDataUrl: '',
      draftPreset: 'preset-1',
      draftCustomDataUrl: ''
    };
    var hostAudioState = {
      muted: false,
      restoreOnExit: true
    };
    var remoteAudioMuted = false;
    var peripheralsState = {
      sendSystemShortcuts: false,
      shortcutExceptions: [],
      mouseMode: 'smart'
    };
    var displaysState = {
      displays: [],
      activeDisplayId: 0
    };

    var SHORTCUT_CATALOG = [
      { id: 'cmd+tab', label: '切换应用程序', key: '⌘Tab' },
      { id: 'cmd+space', label: '聚焦搜索 (Spotlight)', key: '⌘Space' },
      { id: 'cmd+q', label: '退出当前应用', key: '⌘Q' },
      { id: 'cmd+h', label: '隐藏当前窗口', key: '⌘H' },
      { id: 'cmd+m', label: '最小化当前窗口', key: '⌘M' },
      { id: 'shift+cmd+3', label: '全屏截图', key: '⇧⌘3' },
      { id: 'shift+cmd+4', label: '区域截图', key: '⇧⌘4' },
      { id: 'shift+cmd+5', label: '录屏与截屏面板', key: '⇧⌘5' },
      { id: 'alt+cmd+esc', label: '强制退出应用', key: '⌥⌘Esc' },
      { id: 'ctrl+up', label: '调度中心 (Mission Control)', key: '⌃↑' },
      { id: 'ctrl+left', label: '切换左侧桌面空间', key: '⌃←' },
      { id: 'ctrl+right', label: '切换右侧桌面空间', key: '⌃→' }
    ];

    var PRESET_LABELS = {
      'preset-1': '守护深蓝 · 远程隐私保护中',
      'preset-2': '深邃星空 · 远程隐私保护中',
      'preset-3': '静谧森绿 · 远程隐私保护中',
      'preset-4': '极光紫夜 · 远程隐私保护中',
      'preset-5': '极简石墨 · 远程隐私保护中',
      'preset-6': '纯黑防窥 · 远程隐私保护中',
      custom: '自定义隐私屏保'
    };

    var MOUSE_MODE_LABELS = {
      smart: '智能鼠标',
      remote: '使用被控端鼠标',
      local: '使用主控端鼠标'
    };

    function isAnySessionModalOpen() {
      if (privacyModalBackdrop && !privacyModalBackdrop.hidden) return true;
      if (privacyPreviewOverlay && !privacyPreviewOverlay.hidden) return true;
      if (shortcutsModalBackdrop && !shortcutsModalBackdrop.hidden) return true;
      if (remoteUpdateModalBackdrop && !remoteUpdateModalBackdrop.hidden) return true;
      if (ErrorDisplay && typeof ErrorDisplay.isModalOpen === 'function' && ErrorDisplay.isModalOpen()) {
        return true;
      }
      return false;
    }

    /* ── S1 远程升级被控端（A1 + A3：严格仅本人自控可见 + 弹窗显式确认）── */
    function parseSemverParts(raw) {
      var clean = String(raw || '').trim().replace(/^[vV]/, '').split('-')[0].split('+')[0];
      var parts = clean.split('.');
      if (parts.length < 2 || parts.length > 3) return null;
      var nums = [];
      for (var i = 0; i < 3; i++) {
        var seg = parts[i] === undefined ? '0' : parts[i];
        if (!/^\d+$/.test(seg)) return null;
        nums.push(parseInt(seg, 10));
      }
      return nums;
    }

    function isNewerSemver(candidate, current) {
      var a = parseSemverParts(candidate);
      var b = parseSemverParts(current);
      if (!a || !b) return false;
      for (var i = 0; i < 3; i++) {
        if (a[i] !== b[i]) return a[i] > b[i];
      }
      return false;
    }

    function formatUpdateBytes(bytes) {
      var n = Number(bytes || 0);
      if (!isFinite(n) || n <= 0) return '0 B';
      if (n < 1024) return n + ' B';
      if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' KB';
      return (n / (1024 * 1024)).toFixed(1) + ' MB';
    }

    var postRestartVerifyTimer = 0;

    function cancelPostRestartVerifyTimer() {
      if (postRestartVerifyTimer) {
        window.clearTimeout(postRestartVerifyTimer);
        postRestartVerifyTimer = 0;
      }
    }

    function syncRemoteUpdateUi() {
      var hv = remoteUpdateState.hostVersion;
      var rel = remoteUpdateState.latestRelease;
      var targetVer = (rel && rel.version) || remoteUpdateState.targetVersion || '';
      /* 安全红线（A3）：非本人自控会话严禁展示任何升级图标与入口 */
      var isOwnerCapable = Boolean(hv && hv.isOwnerSession === true && hv.updateCapable === true);
      var hasNewer = Boolean(isOwnerCapable && targetVer && isNewerSemver(targetVer, hv.version));
      var visible = isOwnerCapable && (hasNewer || remoteUpdateState.inProgress);

      if (btnRemoteUpdate) {
        btnRemoteUpdate.hidden = !visible;
        if (visible && targetVer) {
          btnRemoteUpdate.title = remoteUpdateState.inProgress
            ? '被控端正在升级至 v' + targetVer
            : '被控端可升级至 v' + targetVer + '（当前 v' + hv.version + '），点击确认升级';
        }
      }
      if (menuRemoteUpdateSep) menuRemoteUpdateSep.hidden = !visible;
      if (btnMenuRemoteUpdate) btnMenuRemoteUpdate.hidden = !visible;
      if (menuRemoteUpdateLabel && targetVer) {
        menuRemoteUpdateLabel.textContent = remoteUpdateState.inProgress
          ? '正在升级被控端…'
          : '升级被控端至 v' + targetVer;
      }
      var awaitingPostRestartHostVersion =
        remoteUpdateState.inProgress && remoteUpdateState.stage === 'restarting' && !hv;
      if (
        !isOwnerCapable &&
        remoteUpdateModalBackdrop &&
        !remoteUpdateModalBackdrop.hidden &&
        !awaitingPostRestartHostVersion
      ) {
        remoteUpdateModalBackdrop.hidden = true;
      }
    }

    function closeRemoteUpdateModal() {
      if (!remoteUpdateModalBackdrop) return;
      if (remoteUpdateState.stage === 'installing') return;
      if (!remoteUpdateState.inProgress) {
        remoteUpdateState.lastError = '';
      }
      remoteUpdateModalBackdrop.hidden = true;
    }

    var remoteUpdateReleaseLookupInFlight = false;

    function setRemoteUpdateNotes(notes) {
      if (!remoteUpdateNotes) return;
      var text = notes ? String(notes).trim() : '';
      if (!text) {
        remoteUpdateNotes.hidden = true;
        remoteUpdateNotes.textContent = '';
        return;
      }
      remoteUpdateNotes.hidden = false;
      if (window.RCMarkdown && typeof window.RCMarkdown.renderTo === 'function') {
        window.RCMarkdown.renderTo(remoteUpdateNotes, text);
      } else {
        remoteUpdateNotes.textContent = text;
      }
    }

    function refreshLatestReleaseForModal() {
      if (remoteUpdateState.latestRelease && remoteUpdateState.latestRelease.version) return;
      if (!IS_TAURI || !Bridge || remoteUpdateReleaseLookupInFlight) return;
      remoteUpdateReleaseLookupInFlight = true;

      function applyRelease(candidate) {
        if (!candidate || !candidate.version) return false;
        remoteUpdateState.latestRelease = candidate;
        if (!remoteUpdateState.targetVersion) {
          remoteUpdateState.targetVersion = String(candidate.version);
        }
        var hvNow = remoteUpdateState.hostVersion;
        if (remoteUpdateVerPill && hvNow && hvNow.version) {
          remoteUpdateVerPill.textContent = 'v' + hvNow.version + ' → v' + candidate.version;
        }
        if (candidate.notes && String(candidate.notes).trim()) {
          setRemoteUpdateNotes(candidate.notes);
        }
        syncRemoteUpdateUi();
        return true;
      }

      var cachedPromise =
        typeof Bridge.getCachedRelease === 'function'
          ? Bridge.getCachedRelease().catch(function () {
              return null;
            })
          : Promise.resolve(null);

      cachedPromise
        .then(function (cached) {
          if (applyRelease(cached)) return;
          if (typeof Bridge.checkForUpdates === 'function') {
            return Bridge.checkForUpdates()
              .then(function (res) {
                if (res && res.release) {
                  applyRelease(res.release);
                }
              })
              .catch(function () {});
          }
        })
        .then(
          function () {
            remoteUpdateReleaseLookupInFlight = false;
          },
          function () {
            remoteUpdateReleaseLookupInFlight = false;
          }
        );
    }

    function openRemoteUpdateModal() {
      if (!remoteUpdateModalBackdrop) return;
      var hv = remoteUpdateState.hostVersion;
      var rel = remoteUpdateState.latestRelease;
      var targetVer = (rel && rel.version) || remoteUpdateState.targetVersion || '';
      if (
        !hv ||
        hv.isOwnerSession !== true ||
        !hv.updateCapable ||
        (!targetVer && !remoteUpdateState.inProgress)
      ) {
        return;
      }
      closePopover();
      if (remoteUpdateVerPill) {
        remoteUpdateVerPill.textContent = targetVer
          ? 'v' + hv.version + ' → v' + targetVer
          : 'v' + hv.version + ' → 最新版';
      }
      if (remoteUpdateArch) {
        remoteUpdateArch.textContent = (hv.os || 'macos') + ' · ' + (hv.arch || '');
      }
      if (remoteUpdateDesc) {
        remoteUpdateDesc.textContent = hv.serviceInstalled
          ? '升级期间被控端将下载并校验官方签名包，安装完成后会自动重启后台服务并无缝恢复当前远控连接。若被控端直连下载失败，将自动由本机中转推送安装包。'
          : '升级期间被控端将下载并校验官方签名包，安装完成后会自动重启并尝试恢复连接（若应用目录无写权限，需先在被控端安装系统级后台服务）。';
      }
      setRemoteUpdateNotes(rel && rel.notes);
      if (!rel) {
        refreshLatestReleaseForModal();
      }
      if (!remoteUpdateState.inProgress) {
        if (remoteUpdateProgress) remoteUpdateProgress.hidden = true;
        if (remoteUpdateError) {
          if (remoteUpdateState.lastError) {
            remoteUpdateError.hidden = false;
            remoteUpdateError.textContent = remoteUpdateState.lastError;
          } else {
            remoteUpdateError.hidden = true;
          }
        }
        if (remoteUpdateConfirmBtn) {
          remoteUpdateConfirmBtn.hidden = false;
          remoteUpdateConfirmBtn.disabled = false;
          remoteUpdateConfirmBtn.textContent = remoteUpdateState.lastError ? '重试升级' : '确认升级';
        }
        if (remoteUpdateCancelBtn) {
          remoteUpdateCancelBtn.disabled = false;
          remoteUpdateCancelBtn.textContent = remoteUpdateState.lastError ? '关闭' : '取消';
        }
      }
      remoteUpdateModalBackdrop.hidden = false;
    }

    function applyRemoteUpdateStatus(data) {
      if (!data || typeof data !== 'object') return;
      var st = String(data.stage || '');
      remoteUpdateState.stage = st;
      if (data.targetVersion) {
        remoteUpdateState.targetVersion = String(data.targetVersion);
      }
      var pct = Math.max(0, Math.min(100, Number(data.progressPct || 0)));

      if (remoteUpdateProgress) remoteUpdateProgress.hidden = false;
      if (remoteUpdateBarFill) remoteUpdateBarFill.style.width = pct + '%';
      if (remoteUpdateStage) {
        remoteUpdateStage.textContent = String(data.message || '正在升级被控端…');
      }
      if (remoteUpdateBytes) {
        if (data.totalBytes && Number(data.totalBytes) > 0) {
          remoteUpdateBytes.textContent =
            formatUpdateBytes(data.downloadedBytes) +
            ' / ' +
            formatUpdateBytes(data.totalBytes) +
            ' (' +
            pct +
            '%)';
        } else if (pct > 0) {
          remoteUpdateBytes.textContent = pct + '%';
        } else {
          remoteUpdateBytes.textContent = '';
        }
      }

      if (st === 'downloading' || st === 'relaying' || st === 'verifying') {
        remoteUpdateState.inProgress = true;
        remoteUpdateState.lastError = '';
        if (remoteUpdateError) remoteUpdateError.hidden = true;
        if (remoteUpdateConfirmBtn) {
          remoteUpdateConfirmBtn.disabled = true;
          remoteUpdateConfirmBtn.textContent = st === 'relaying' ? '中转推送中…' : '升级中…';
        }
        if (remoteUpdateCancelBtn) {
          remoteUpdateCancelBtn.disabled = false;
          remoteUpdateCancelBtn.textContent = '取消升级';
        }
      } else if (st === 'installing' || st === 'restarting') {
        remoteUpdateState.inProgress = true;
        remoteUpdateState.lastError = '';
        if (remoteUpdateError) remoteUpdateError.hidden = true;
        if (remoteUpdateConfirmBtn) {
          remoteUpdateConfirmBtn.disabled = true;
          remoteUpdateConfirmBtn.textContent = st === 'restarting' ? '等待重连…' : '安装中…';
        }
        if (remoteUpdateCancelBtn) {
          remoteUpdateCancelBtn.disabled = st === 'installing';
          remoteUpdateCancelBtn.textContent = st === 'restarting' ? '隐藏窗口' : '安装中…';
        }
        if (st === 'restarting') {
          toast('被控端已完成安装，正在重启并自动重连…');
        }
      } else if (st === 'failed') {
        var errMsg = String(data.error || data.message || '被控端升级失败');
        remoteUpdateState.inProgress = false;
        remoteUpdateState.lastError = errMsg;
        if (remoteUpdateError) {
          remoteUpdateError.hidden = false;
          remoteUpdateError.textContent = errMsg;
        }
        if (remoteUpdateModalBackdrop && remoteUpdateModalBackdrop.hidden) {
          toast('被控端升级失败：' + errMsg);
        }
        if (remoteUpdateConfirmBtn) {
          remoteUpdateConfirmBtn.hidden = false;
          remoteUpdateConfirmBtn.disabled = false;
          remoteUpdateConfirmBtn.textContent = '重试升级';
        }
        if (remoteUpdateCancelBtn) {
          remoteUpdateCancelBtn.disabled = false;
          remoteUpdateCancelBtn.textContent = '关闭';
        }
      }
      syncRemoteUpdateUi();
    }

    if (btnRemoteUpdate) {
      btnRemoteUpdate.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        openRemoteUpdateModal();
      });
    }
    if (btnMenuRemoteUpdate) {
      btnMenuRemoteUpdate.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        openRemoteUpdateModal();
      });
    }
    if (remoteUpdateCloseBtn) {
      remoteUpdateCloseBtn.addEventListener('click', closeRemoteUpdateModal);
    }
    if (remoteUpdateCancelBtn) {
      remoteUpdateCancelBtn.addEventListener('click', function () {
        if (
          remoteUpdateState.inProgress &&
          remoteUpdateState.stage !== 'restarting' &&
          remoteUpdateState.stage !== 'installing' &&
          Bridge &&
          typeof Bridge.cancelRemoteUpdate === 'function'
        ) {
          remoteUpdateCancelBtn.disabled = true;
          Bridge.cancelRemoteUpdate().catch(function () {});
          remoteUpdateState.inProgress = false;
          remoteUpdateState.stage = 'idle';
          syncRemoteUpdateUi();
        }
        closeRemoteUpdateModal();
      });
    }
    if (remoteUpdateConfirmBtn) {
      remoteUpdateConfirmBtn.addEventListener('click', function () {
        var rel = remoteUpdateState.latestRelease;
        var targetVer = (rel && rel.version) || remoteUpdateState.targetVersion || '';
        if (!Bridge || typeof Bridge.triggerRemoteUpdate !== 'function' || !targetVer) {
          return;
        }
        remoteUpdateState.inProgress = true;
        remoteUpdateState.stage = 'downloading';
        remoteUpdateState.targetVersion = String(targetVer);
        remoteUpdateState.lastError = '';
        if (remoteUpdateError) remoteUpdateError.hidden = true;
        if (remoteUpdateProgress) remoteUpdateProgress.hidden = false;
        if (remoteUpdateBarFill) remoteUpdateBarFill.style.width = '0%';
        if (remoteUpdateStage) remoteUpdateStage.textContent = '正在下发升级指令至被控端…';
        if (remoteUpdateBytes) remoteUpdateBytes.textContent = '';
        remoteUpdateConfirmBtn.disabled = true;
        remoteUpdateConfirmBtn.textContent = '升级中…';
        if (remoteUpdateCancelBtn) remoteUpdateCancelBtn.textContent = '取消升级';
        syncRemoteUpdateUi();

        Bridge.triggerRemoteUpdate(targetVer).catch(function (err) {
          applyRemoteUpdateStatus({
            stage: 'failed',
            progressPct: 0,
            message: String(err || '触发远程更新失败'),
            error: String(err || '触发远程更新失败')
          });
        });
      });
    }

    /* 「需关注」判定：仅当 防窥模式=关闭 且 自动锁屏=关 时才显示 */
    function syncSecurityState() {
      if (!secPrivacy || !secMute || !secLock) return;
      var privacyOff = secPrivacy.value === 'off';
      var lockOn = Boolean(secLock.checked);
      var hostMutedOn = Boolean(secMute.checked);

      if (warningPill) warningPill.hidden = !(privacyOff && !lockOn);

      if (secPrivacyDesc) {
        if (secPrivacy.value === 'privacy') {
          secPrivacyDesc.textContent = '被控端屏幕已防护，遮挡屏幕内容';
        } else if (secPrivacy.value === 'black') {
          secPrivacyDesc.textContent = '被控端已黑屏，防止周围窥视';
        } else {
          secPrivacyDesc.textContent = '被控端屏幕内容当前可见';
        }
      }

      if (secMuteValue) secMuteValue.textContent = hostMutedOn ? '已静音' : '已外放';
      if (secLockValue) secLockValue.textContent = lockOn ? '已开启' : '未开启';

      if (soundPlayBtn) {
        var playAudio = !remoteAudioMuted;
        soundPlayBtn.setAttribute('aria-checked', playAudio ? 'true' : 'false');
        var sc = soundPlayBtn.querySelector('.sn-check');
        if (sc) sc.hidden = !playAudio;
      }
      if (autoLockExitBtn) {
        autoLockExitBtn.setAttribute('aria-checked', lockOn ? 'true' : 'false');
        var lc = autoLockExitBtn.querySelector('.sn-check');
        if (lc) lc.hidden = !lockOn;
      }
      if (hostMuteBtn) {
        hostMuteBtn.setAttribute('aria-checked', hostMutedOn ? 'true' : 'false');
        var hmc = hostMuteBtn.querySelector('.sn-check');
        if (hmc) hmc.hidden = !hostMutedOn;
      }
      if (hostRestoreAudioBtn) {
        var restoreOn = Boolean(hostAudioState.restoreOnExit);
        hostRestoreAudioBtn.setAttribute('aria-checked', restoreOn ? 'true' : 'false');
        var hrc = hostRestoreAudioBtn.querySelector('.sn-check');
        if (hrc) hrc.hidden = !restoreOn;
      }
      if (privacyModeValEl) {
        privacyModeValEl.textContent =
          secPrivacy.value === 'privacy'
            ? '隐私屏保'
            : secPrivacy.value === 'black'
              ? '黑屏防窥'
              : '不启用';
      }
      if (privacyModeMenuEl) {
        Array.prototype.forEach.call(
          privacyModeMenuEl.querySelectorAll('[data-privacy-opt]'),
          function (btn) {
            var checked = btn.getAttribute('data-privacy-opt') === secPrivacy.value;
            btn.setAttribute('aria-checked', checked ? 'true' : 'false');
            var ck = btn.querySelector('.sn-check');
            if (ck) ck.hidden = !checked;
          }
        );
      }
    }

    function syncPrivacyAndHostAudioUi() {
      if (secPrivacy) {
        secPrivacy.value =
          privacyState.mode === 'privacy' || privacyState.mode === 'black'
            ? privacyState.mode
            : 'off';
      }
      if (secMute) {
        secMute.checked = Boolean(hostAudioState.muted);
      }
      syncSecurityState();
    }

    function applyPrivacyMode(mode, preset, customDataUrl, persist, showToast) {
      var prevMode = privacyState.mode;
      var prevPreset = privacyState.preset;
      var prevCustom = privacyState.customDataUrl;
      var normMode = mode === 'privacy' || mode === 'black' ? mode : 'off';
      var effPreset = normalizePrivacyPreset(preset || privacyState.preset || 'preset-1');
      privacyState.mode = normMode;
      privacyState.preset = effPreset;
      if (customDataUrl) privacyState.customDataUrl = customDataUrl;
      syncPrivacyAndHostAudioUi();

      if (IS_TAURI && typeof Bridge.setSessionPrivacyMode === 'function') {
        Bridge.setSessionPrivacyMode(
          normMode,
          effPreset,
          effPreset === 'custom' ? privacyState.customDataUrl || null : null,
          persist !== false
        )
          .then(function () {
            if (showToast) {
              toast(
                normMode === 'privacy'
                  ? '已开启被控端隐私屏保'
                  : normMode === 'black'
                    ? '已开启被控端黑屏防窥'
                    : '已关闭被控端防窥模式'
              );
            }
          })
          .catch(function (err) {
            privacyState.mode = prevMode;
            privacyState.preset = prevPreset;
            privacyState.customDataUrl = prevCustom;
            syncPrivacyAndHostAudioUi();
            toast('设置防窥模式失败：' + String(err || '未知错误'));
          });
      } else if (showToast) {
        toast(
          normMode === 'privacy'
            ? '已开启被控端隐私屏保'
            : normMode === 'black'
              ? '已开启被控端黑屏防窥'
              : '已关闭被控端防窥模式'
        );
      }
    }

    function applyHostSystemMute(muted, restoreOnExit, persist, showToast, customSuccessToast) {
      var prevMuted = hostAudioState.muted;
      var prevRestore = hostAudioState.restoreOnExit;
      hostAudioState.muted = Boolean(muted);
      if (typeof restoreOnExit === 'boolean') {
        hostAudioState.restoreOnExit = restoreOnExit;
      }
      syncPrivacyAndHostAudioUi();
      if (IS_TAURI && typeof Bridge.setSessionHostMute === 'function') {
        Bridge.setSessionHostMute(
          hostAudioState.muted,
          hostAudioState.restoreOnExit,
          persist !== false
        )
          .then(function () {
            if (customSuccessToast) {
              toast(customSuccessToast);
            } else if (showToast) {
              toast(hostAudioState.muted ? '已开启被控端静音运行' : '已恢复被控端本机外放');
            }
          })
          .catch(function (err) {
            hostAudioState.muted = prevMuted;
            hostAudioState.restoreOnExit = prevRestore;
            syncPrivacyAndHostAudioUi();
            toast('设置被控端静音失败：' + String(err || '未知错误'));
          });
      } else if (customSuccessToast) {
        toast(customSuccessToast);
      } else if (showToast) {
        toast(hostAudioState.muted ? '已开启被控端静音运行' : '已恢复被控端本机外放');
      }
    }

    function syncPrivacyModalUi() {
      if (!privacyModalBackdrop) return;
      var sel = privacyState.draftPreset || privacyState.preset || 'preset-1';
      var customUrl = privacyState.draftCustomDataUrl || privacyState.customDataUrl || '';
      if (privacyCustomCard) {
        privacyCustomCard.classList.toggle('is-selected', sel === 'custom' && Boolean(customUrl));
      }
      if (privacyCustomImg && privacyCustomEmpty && privacyLastUsedBadge) {
        if (customUrl) {
          privacyCustomImg.src = customUrl;
          privacyCustomImg.hidden = false;
          privacyCustomEmpty.hidden = true;
          privacyLastUsedBadge.hidden = false;
        } else {
          privacyCustomImg.hidden = true;
          privacyCustomEmpty.hidden = false;
          privacyLastUsedBadge.hidden = true;
        }
      }
      if (privacyPresetsGrid) {
        Array.prototype.forEach.call(
          privacyPresetsGrid.querySelectorAll('.sn-privacy-tile'),
          function (tile) {
            tile.classList.toggle('is-selected', tile.getAttribute('data-preset') === sel);
          }
        );
      }
    }

    function openPrivacyModal() {
      closePopover();
      privacyState.draftPreset = privacyState.preset || 'preset-1';
      privacyState.draftCustomDataUrl = privacyState.customDataUrl || '';
      syncPrivacyModalUi();
      if (privacyModalBackdrop) privacyModalBackdrop.hidden = false;
    }

    function closePrivacyModal() {
      if (privacyModalBackdrop) privacyModalBackdrop.hidden = true;
    }

    function openPrivacyPreview() {
      if (!privacyPreviewOverlay || !privacyPreviewSurface) return;
      var sel = normalizePrivacyPreset(privacyState.draftPreset || 'preset-1');
      var customUrl = privacyState.draftCustomDataUrl || privacyState.customDataUrl || '';
      privacyPreviewSurface.className = 'sn-privacy-preview-card';
      if (sel === 'custom' && customUrl) {
        if (privacyPreviewImg) {
          privacyPreviewImg.src = customUrl;
          privacyPreviewImg.hidden = false;
        }
        if (privacyPreviewCaption) privacyPreviewCaption.hidden = true;
      } else {
        if (privacyPreviewImg) privacyPreviewImg.hidden = true;
        var artIdx = sel.replace('preset-', '');
        privacyPreviewSurface.classList.add('sn-privacy-art--' + (artIdx || '1'));
        if (privacyPreviewCaption) {
          privacyPreviewCaption.hidden = false;
          var h3 = privacyPreviewCaption.querySelector('h3');
          if (h3) h3.textContent = PRESET_LABELS[sel] || '远程隐私保护中';
        }
      }
      privacyPreviewOverlay.hidden = false;
    }

    function closePrivacyPreview() {
      if (privacyPreviewOverlay) privacyPreviewOverlay.hidden = true;
    }

    function compressImageFileToDataUrl(file, cb) {
      var reader = new FileReader();
      reader.onload = function () {
        var img = new Image();
        img.onload = function () {
          var maxW = 1280;
          var maxH = 720;
          var scale = Math.min(1, maxW / Math.max(1, img.width), maxH / Math.max(1, img.height));
          var w = Math.max(2, Math.round(img.width * scale));
          var h = Math.max(2, Math.round(img.height * scale));
          var canvas = document.createElement('canvas');
          canvas.width = w;
          canvas.height = h;
          var ctx = canvas.getContext('2d');
          ctx.drawImage(img, 0, 0, w, h);
          var quality = 0.78;
          var out = canvas.toDataURL('image/jpeg', quality);
          // 控制端显示控制单帧上限 256 KiB：压缩 base64 至 <= 220 KiB 确保可靠送达。
          while (out.length > 220000 && quality > 0.25) {
            quality -= 0.1;
            out = canvas.toDataURL('image/jpeg', quality);
          }
          cb(null, out);
        };
        img.onerror = function () {
          cb('无法解析所选图片文件');
        };
        img.src = String(reader.result || '');
      };
      reader.onerror = function () {
        cb('读取图片文件失败');
      };
      reader.readAsDataURL(file);
    }

    function syncPeripheralsUi() {
      if (optSendSysShortcutsBtn) {
        var on = Boolean(peripheralsState.sendSystemShortcuts);
        optSendSysShortcutsBtn.setAttribute('aria-checked', on ? 'true' : 'false');
        var ck = optSendSysShortcutsBtn.querySelector('.sn-check');
        if (ck) ck.hidden = !on;
      }
      var mm = peripheralsState.mouseMode || 'smart';
      if (menuMouseModeValEl) {
        menuMouseModeValEl.textContent = MOUSE_MODE_LABELS[mm] || '智能鼠标';
      }
      if (mouseModeMenuEl) {
        Array.prototype.forEach.call(
          mouseModeMenuEl.querySelectorAll('[data-mouse-mode]'),
          function (btn) {
            var checked = btn.getAttribute('data-mouse-mode') === mm;
            btn.setAttribute('aria-checked', checked ? 'true' : 'false');
            var ck = btn.querySelector('.sn-check');
            if (ck) ck.hidden = !checked;
          }
        );
      }
      stage.classList.toggle('is-remote-cursor', mm === 'remote');
    }

    function applyMouseMode(mode, persist, showToast) {
      var prevMode = peripheralsState.mouseMode;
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
              toast('鼠标模式已切换为：' + (MOUSE_MODE_LABELS[norm] || '智能鼠标'));
            }
          })
          .catch(function (err) {
            peripheralsState.mouseMode = prevMode;
            syncPeripheralsUi();
            toast('切换鼠标模式失败：' + String(err || '未知错误'));
          });
      } else if (showToast) {
        toast('鼠标模式已切换为：' + (MOUSE_MODE_LABELS[norm] || '智能鼠标'));
      }
    }

    function applySystemShortcuts(enabled, exceptions, persist, showToast, customSuccessToast) {
      var prevEnabled = peripheralsState.sendSystemShortcuts;
      var prevExceptions = peripheralsState.shortcutExceptions.slice();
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
      closePopover();
      if (!shortcutsModalBackdrop || !shortcutsListEl) return;
      shortcutsListEl.textContent = '';
      var excSet = Object.create(null);
      peripheralsState.shortcutExceptions.forEach(function (id) {
        excSet[String(id).toLowerCase()] = true;
      });
      SHORTCUT_CATALOG.forEach(function (item) {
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
        shortcutsListEl.appendChild(row);
      });
      shortcutsModalBackdrop.hidden = false;
    }

    function closeShortcutsModal() {
      if (shortcutsModalBackdrop) shortcutsModalBackdrop.hidden = true;
    }

    function renderDisplayTabs() {
      var list = Array.isArray(displaysState.displays) ? displaysState.displays : [];
      var canCycle = list.length > 1;
      if (nextScreenMenuBtn) {
        nextScreenMenuBtn.setAttribute('aria-disabled', canCycle ? 'false' : 'true');
        nextScreenMenuBtn.title = canCycle
          ? '切换下一个屏幕 (⌥⌘N)'
          : '当前仅检测到 1 个显示器（可点击顶部 + 创建虚拟屏）';
      }
      if (!screenTabsEl || !list.length) return;
      screenTabsEl.textContent = '';
      var activeId = displaysState.activeDisplayId || list[0].id;
      list.forEach(function (disp) {
        var isActive = disp.id === activeId;
        var tab = document.createElement('div');
        tab.className = 'sn-screen-tab' + (isActive ? ' is-active' : '');
        tab.setAttribute('data-display-id', String(disp.id));
        tab.title = disp.name + (isActive ? ' — 右键切换分辨率' : ' — 点击切换至该屏');
        tab.appendChild(createSvgIcon('i-monitor', 16));
        var txt = document.createElement('span');
        txt.className = 'sn-screen-tab__text';
        txt.textContent = disp.name;
        tab.appendChild(txt);

        if (disp.is_virtual) {
          var rmBtn = document.createElement('button');
          rmBtn.type = 'button';
          rmBtn.className = 'sn-screen-tab__close';
          rmBtn.title = '移除此虚拟屏';
          rmBtn.setAttribute('aria-label', '移除虚拟屏');
          rmBtn.textContent = '×';
          rmBtn.addEventListener('click', function (ev) {
            ev.stopPropagation();
            if (IS_TAURI && typeof Bridge.removeSessionVirtualDisplay === 'function') {
              Bridge.removeSessionVirtualDisplay(disp.id)
                .then(function () {
                  toast('正在移除虚拟屏…');
                })
                .catch(function (err) {
                  toast('移除虚拟屏失败：' + String(err || '未知错误'));
                });
            }
          });
          tab.appendChild(rmBtn);
        }

        tab.addEventListener('click', function () {
          if (isActive) {
            if (open && open.el === screenResMenuEl) closePopover();
            return;
          }
          if (IS_TAURI && typeof Bridge.switchSessionDisplay === 'function') {
            Bridge.switchSessionDisplay(disp.id)
              .then(function () {
                toast('正在切换至 ' + disp.name + '…');
              })
              .catch(function (err) {
                toast('切换屏幕失败：' + String(err || '未知错误'));
              });
          } else {
            displaysState.activeDisplayId = disp.id;
            renderDisplayTabs();
            toast('已切换至 ' + disp.name);
          }
        });

        tab.addEventListener('contextmenu', function (ev) {
          ev.preventDefault();
          ev.stopPropagation();
          if (isActive && screenResMenuEl) {
            openPopover(screenResMenuEl, tab, 'left');
          }
        });

        screenTabsEl.appendChild(tab);
        if (isActive && screenItem) {
          var lbl = screenItem.querySelector('.sn-menu__label');
          if (lbl) lbl.textContent = disp.name;
        }
      });
    }

    function switchToNextDisplay() {
      var list = Array.isArray(displaysState.displays) ? displaysState.displays : [];
      if (list.length < 2) {
        toast('当前仅检测到 1 个显示器，可点击顶部「+」创建虚拟屏');
        return;
      }
      var curIdx = 0;
      for (var i = 0; i < list.length; i += 1) {
        if (list[i].id === displaysState.activeDisplayId) {
          curIdx = i;
          break;
        }
      }
      var next = list[(curIdx + 1) % list.length];
      if (!next) return;
      if (IS_TAURI && typeof Bridge.switchSessionDisplay === 'function') {
        Bridge.switchSessionDisplay(next.id)
          .then(function () {
            toast('已切换至 ' + next.name);
          })
          .catch(function (err) {
            toast('切换屏幕失败：' + String(err || '未知错误'));
          });
      } else {
        displaysState.activeDisplayId = next.id;
        renderDisplayTabs();
        toast('已切换至 ' + next.name);
      }
    }

    function applyLockOnExit(enabled, persist, showToast) {
      var on = Boolean(enabled);
      if (secLock) secLock.checked = on;
      syncSecurityState();
      if (persist && IS_TAURI && typeof Bridge.saveStreamPrefs === 'function') {
        Bridge.saveStreamPrefs({ lockOnExit: on }).catch(function () {});
      }
      if (showToast) {
        toast(on ? '已开启远程结束后被控端自动锁屏' : '已关闭远程结束后被控端自动锁屏');
      }
    }

    function lockRemoteScreenNow() {
      if (watchMode) {
        toast('观看模式下无法锁定被控端');
        return false;
      }
      if (!IS_TAURI || !realSessionActive) {
        toast('锁屏指令将在远控连接后生效');
        return false;
      }
      Bridge.sessionCommand({ type: 'lock_remote_screen' }).catch(function () {});
      toast('已发送锁屏指令至被控端');
      return true;
    }

    function applyRemoteAudioMuted(muted, showToast) {
      remoteAudioMuted = Boolean(muted);
      syncSecurityState();
      if (IS_TAURI && typeof Bridge.sessionCommand === 'function') {
        Bridge.sessionCommand({
          type: 'set_audio_muted',
          muted: remoteAudioMuted
        }).catch(function () {});
      }
      if (showToast) {
        toast(remoteAudioMuted ? '已暂停播放远端声音' : '已恢复播放远端声音');
      }
    }

    function sendKeyCombo(modCodes, keyCode) {
      if (watchMode) {
        toast('观看模式下无法发送快捷键');
        return false;
      }
      if (!IS_TAURI || !realSessionActive) {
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

    if (secPrivacy && secMute && secLock) {
      secPrivacy.addEventListener('change', function () {
        applyPrivacyMode(secPrivacy.value, privacyState.preset, null, true, true);
      });
      secMute.addEventListener('change', function () {
        applyHostSystemMute(Boolean(secMute.checked), hostAudioState.restoreOnExit, true, true);
      });
      secLock.addEventListener('change', function () {
        applyLockOnExit(Boolean(secLock.checked), true, IS_TAURI);
      });
      syncPrivacyAndHostAudioUi();
      syncPeripheralsUi();
    }

    if (hostMuteBtn) {
      hostMuteBtn.addEventListener('click', function (e) {
        e.preventDefault();
        applyHostSystemMute(!hostAudioState.muted, hostAudioState.restoreOnExit, true, true);
        closePopover();
      });
    }
    if (hostRestoreAudioBtn) {
      hostRestoreAudioBtn.addEventListener('click', function (e) {
        e.preventDefault();
        var nextRestore = !hostAudioState.restoreOnExit;
        applyHostSystemMute(
          hostAudioState.muted,
          nextRestore,
          true,
          false,
          nextRestore ? '已开启：远程结束后恢复被控端声音设置' : '已关闭：远程结束后不再恢复声音设置'
        );
        closePopover();
      });
    }
    if (privacyModeMenuItem && privacyModeMenuEl) {
      var openPrivSub = function () {
        cancelNestedClose();
        openNestedMenu(privacyModeMenuItem, privacyModeMenuEl);
      };
      privacyModeMenuItem.addEventListener('pointerenter', openPrivSub);
      privacyModeMenuItem.addEventListener('focus', openPrivSub);
      privacyModeMenuItem.addEventListener('click', function (e) {
        e.preventDefault();
        openPrivSub();
      });
      privacyModeMenuEl.addEventListener('pointerenter', cancelNestedClose);
      Array.prototype.forEach.call(
        privacyModeMenuEl.querySelectorAll('[data-privacy-opt]'),
        function (btn) {
          btn.addEventListener('click', function (e) {
            e.preventDefault();
            var modeVal = btn.getAttribute('data-privacy-opt') || 'off';
            applyPrivacyMode(modeVal, privacyState.preset, null, true, true);
            closePopover();
          });
        }
      );
    }
    if (openPrivacyModalBtn) {
      openPrivacyModalBtn.addEventListener('click', function (e) {
        e.preventDefault();
        openPrivacyModal();
      });
    }
    if (privacyModalCloseBtn) privacyModalCloseBtn.addEventListener('click', closePrivacyModal);
    if (privacyCancelBtn) privacyCancelBtn.addEventListener('click', closePrivacyModal);
    if (privacyModalBackdrop) {
      privacyModalBackdrop.addEventListener('click', function (e) {
        if (e.target === privacyModalBackdrop) closePrivacyModal();
      });
    }
    if (privacyUploadBtn && privacyFileInput) {
      privacyUploadBtn.addEventListener('click', function () {
        privacyFileInput.value = '';
        privacyFileInput.click();
      });
      privacyFileInput.addEventListener('change', function () {
        var file = privacyFileInput.files && privacyFileInput.files[0];
        if (!file) return;
        compressImageFileToDataUrl(file, function (err, dataUrl) {
          if (err || !dataUrl) {
            toast(err || '处理图片失败');
            return;
          }
          privacyState.draftCustomDataUrl = dataUrl;
          privacyState.draftPreset = 'custom';
          syncPrivacyModalUi();
          if (IS_TAURI && typeof Bridge.savePrivacyCustomImage === 'function') {
            Bridge.savePrivacyCustomImage(dataUrl)
              .then(function (savedUrl) {
                if (savedUrl) {
                  privacyState.customDataUrl = savedUrl;
                  privacyState.draftCustomDataUrl = savedUrl;
                }
                syncPrivacyModalUi();
                toast('自定义屏保图片已保存');
              })
              .catch(function (saveErr) {
                toast('保存自定义图片失败：' + String(saveErr || '未知错误'));
              });
          }
        });
      });
    }
    if (privacyCustomCard) {
      privacyCustomCard.addEventListener('click', function () {
        if (privacyState.draftCustomDataUrl || privacyState.customDataUrl) {
          privacyState.draftPreset = 'custom';
          syncPrivacyModalUi();
        } else if (privacyFileInput) {
          privacyFileInput.value = '';
          privacyFileInput.click();
        }
      });
    }
    if (privacyPresetsGrid) {
      Array.prototype.forEach.call(
        privacyPresetsGrid.querySelectorAll('.sn-privacy-tile'),
        function (tile) {
          tile.addEventListener('click', function () {
            privacyState.draftPreset = tile.getAttribute('data-preset') || 'preset-1';
            syncPrivacyModalUi();
          });
        }
      );
    }
    if (privacyPreviewBtn) privacyPreviewBtn.addEventListener('click', openPrivacyPreview);
    if (privacyPreviewCloseBtn) privacyPreviewCloseBtn.addEventListener('click', closePrivacyPreview);
    if (privacyPreviewOverlay) {
      privacyPreviewOverlay.addEventListener('click', function (e) {
        if (e.target === privacyPreviewOverlay) closePrivacyPreview();
      });
    }
    if (privacyConfirmBtn) {
      privacyConfirmBtn.addEventListener('click', function () {
        var sel = privacyState.draftPreset || 'preset-1';
        var customUrl = privacyState.draftCustomDataUrl || privacyState.customDataUrl || '';
        if (sel === 'custom' && !customUrl) {
          toast('请先选择自定义屏保图片，或选择一个内置预设');
          return;
        }
        closePrivacyModal();
        applyPrivacyMode('privacy', sel, sel === 'custom' ? customUrl : null, true, true);
      });
    }

    if (optSendSysShortcutsBtn) {
      optSendSysShortcutsBtn.addEventListener('click', function (e) {
        e.preventDefault();
        applySystemShortcuts(
          !peripheralsState.sendSystemShortcuts,
          peripheralsState.shortcutExceptions,
          true,
          true
        );
        closePopover();
      });
    }
    if (btnConfigShortcuts) {
      btnConfigShortcuts.addEventListener('click', function (e) {
        e.preventDefault();
        openShortcutsModal();
      });
    }
    if (shortcutsModalCloseBtn) shortcutsModalCloseBtn.addEventListener('click', closeShortcutsModal);
    if (shortcutsCancelBtn) shortcutsCancelBtn.addEventListener('click', closeShortcutsModal);
    if (shortcutsModalBackdrop) {
      shortcutsModalBackdrop.addEventListener('click', function (e) {
        if (e.target === shortcutsModalBackdrop) closeShortcutsModal();
      });
    }
    if (shortcutsResetBtn && shortcutsListEl) {
      shortcutsResetBtn.addEventListener('click', function () {
        Array.prototype.forEach.call(
          shortcutsListEl.querySelectorAll('input[type="checkbox"]'),
          function (cb) {
            cb.checked = false;
          }
        );
      });
    }
    if (shortcutsSaveBtn && shortcutsListEl) {
      shortcutsSaveBtn.addEventListener('click', function () {
        var nextExc = [];
        Array.prototype.forEach.call(
          shortcutsListEl.querySelectorAll('input[type="checkbox"]'),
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
    if (securitySubEl) {
      Array.prototype.forEach.call(
        securitySubEl.querySelectorAll('.sn-submenu__item, .sn-submenu__row'),
        function (mi) {
          if (mi !== privacyModeMenuItem) {
            mi.addEventListener('pointerenter', scheduleNestedClose);
          }
        }
      );
    }
    if (peripheralsEl) {
      Array.prototype.forEach.call(
        peripheralsEl.querySelectorAll('.sn-submenu__item, .sn-submenu__row'),
        function (mi) {
          if (mi !== menuMouseModeItem) {
            mi.addEventListener('pointerenter', scheduleNestedClose);
          }
        }
      );
    }
    if (menuMouseModeItem && mouseModeMenuEl) {
      var openMouseSub = function () {
        cancelNestedClose();
        openNestedMenu(menuMouseModeItem, mouseModeMenuEl);
      };
      menuMouseModeItem.addEventListener('pointerenter', openMouseSub);
      menuMouseModeItem.addEventListener('focus', openMouseSub);
      menuMouseModeItem.addEventListener('click', function (e) {
        e.preventDefault();
        openMouseSub();
      });
      mouseModeMenuEl.addEventListener('pointerenter', cancelNestedClose);
      Array.prototype.forEach.call(
        mouseModeMenuEl.querySelectorAll('[data-mouse-mode]'),
        function (btn) {
          btn.addEventListener('click', function (e) {
            e.preventDefault();
            var mode = btn.getAttribute('data-mouse-mode') || 'smart';
            applyMouseMode(mode, true, true);
            closePopover();
          });
        }
      );
    }

    if (addScreenBtn) {
      addScreenBtn.addEventListener('click', function (e) {
        e.preventDefault();
        if (watchMode) {
          toast('观看模式下无法创建虚拟屏');
          return;
        }
        if (IS_TAURI && typeof Bridge.createSessionVirtualDisplay === 'function') {
          addScreenBtn.disabled = true;
          toast('正在创建虚拟屏…');
          Bridge.createSessionVirtualDisplay(1920, 1080, true)
            .catch(function (err) {
              toast('创建虚拟屏失败：' + String(err || '未知错误'));
            })
            .then(function () {
              window.setTimeout(function () {
                addScreenBtn.disabled = false;
              }, 600);
            });
        } else {
          var nextId = 100 + displaysState.displays.length + 1;
          if (!displaysState.displays.length) {
            displaysState.displays.push({
              id: 1,
              name: MOCK.screenName,
              width: 1512,
              height: 982,
              is_main: true,
              is_virtual: false
            });
          }
          displaysState.displays.push({
            id: nextId,
            name: '虚拟显示屏 ' + displaysState.displays.length,
            width: 1920,
            height: 1080,
            is_main: false,
            is_virtual: true
          });
          displaysState.activeDisplayId = nextId;
          renderDisplayTabs();
          toast('已创建虚拟屏（预览）');
        }
      });
    }

    if (shieldBtn) {
      shieldBtn.addEventListener('click', function (e) {
        e.preventDefault();
        openPopover(securityEl, shieldBtn, 'center');
      });
    }

    /* ── 显示屏选项卡右键分辨率菜单（Item #5）──────────────────── */
    if (screenTabEl && screenResMenuEl) {
      screenTabEl.addEventListener('contextmenu', function (e) {
        e.preventDefault();
        e.stopPropagation();
        openPopover(screenResMenuEl, screenTabEl, 'left');
      });
      screenTabEl.addEventListener('click', function () {
        if (open && open.el === screenResMenuEl) {
          closePopover();
        }
      });
    }

    if (fitWindowBtn) {
      fitWindowBtn.addEventListener('click', handleFitSessionWindow);
    }
    if (tabFitWindowBtn) {
      tabFitWindowBtn.addEventListener('pointerenter', function () {
        if (typeof scheduleNestedClose === 'function') scheduleNestedClose();
      });
      tabFitWindowBtn.addEventListener('click', handleFitSessionWindow);
    }
    if (windowFullscreenBtn) {
      windowFullscreenBtn.addEventListener('click', function (e) {
        e.preventDefault();
        closePopover();
        toggleFullscreen();
      });
    }

    /* ── S3 控制中心菜单 ───────────────────────────────────────── */
    var submenuAnchorItem = null;
    var activeSubmenuEl = null;
    var nestedAnchorItem = null;
    var activeNestedEl = null;
    var nestedCloseTimer = null;

    function cancelNestedClose() {
      if (nestedCloseTimer !== null) {
        window.clearTimeout(nestedCloseTimer);
        nestedCloseTimer = null;
      }
    }

    function closeNestedMenu() {
      cancelNestedClose();
      if (activeNestedEl) {
        activeNestedEl.hidden = true;
        activeNestedEl = null;
      }
      if (screenMoreEl) screenMoreEl.hidden = true;
      if (fpsMoreEl) fpsMoreEl.hidden = true;
      if (privacyModeMenuEl) privacyModeMenuEl.hidden = true;
      if (mouseModeMenuEl) mouseModeMenuEl.hidden = true;
      if (nestedAnchorItem) {
        nestedAnchorItem.classList.remove('is-open');
        nestedAnchorItem.setAttribute('aria-expanded', 'false');
      }
      nestedAnchorItem = null;
    }

    function scheduleNestedClose() {
      if (!activeNestedEl || activeNestedEl.hidden) return;
      cancelNestedClose();
      nestedCloseTimer = window.setTimeout(function () {
        nestedCloseTimer = null;
        closeNestedMenu();
      }, 180);
    }

    if (screenMoreEl) {
      screenMoreEl.addEventListener('pointerenter', cancelNestedClose);
    }
    if (fpsMoreEl) {
      fpsMoreEl.addEventListener('pointerenter', cancelNestedClose);
    }
    if (fpsMoreMenuItem && fpsMoreEl) {
      var openFpsMore = function () {
        cancelNestedClose();
        openNestedMenu(fpsMoreMenuItem, fpsMoreEl);
      };
      fpsMoreMenuItem.addEventListener('pointerenter', openFpsMore);
      fpsMoreMenuItem.addEventListener('focus', openFpsMore);
      fpsMoreMenuItem.addEventListener('click', function (e) {
        e.preventDefault();
        openFpsMore();
      });
    }

    function closeSubmenu() {
      closeNestedMenu();
      if (activeSubmenuEl) {
        activeSubmenuEl.hidden = true;
        activeSubmenuEl = null;
      }
      if (screenEl) screenEl.hidden = true;
      if (qualityEl) qualityEl.hidden = true;
      if (windowEl) windowEl.hidden = true;
      if (soundEl) soundEl.hidden = true;
      if (securitySubEl) securitySubEl.hidden = true;
      if (peripheralsEl) peripheralsEl.hidden = true;
      if (toolsEl) toolsEl.hidden = true;
      if (moreEl) moreEl.hidden = true;
      if (submenuAnchorItem) {
        submenuAnchorItem.classList.remove('is-open');
        submenuAnchorItem.setAttribute('aria-expanded', 'false');
      }
      submenuAnchorItem = null;
    }

    /* 子菜单贴父菜单侧边展开（§4 NativeMenu，支持二/三级菜单） */
    function placeFloatingMenu(item, subEl, parentEl) {
      var hostEl = parentEl || menuEl;
      if (!item || !subEl || !hostEl) return;
      var parentRect = hostEl.getBoundingClientRect();
      var itemRect = item.getBoundingClientRect();
      var bounds = win.getBoundingClientRect();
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
      placeFloatingMenu(item, subEl, menuEl);
    }

    function openNestedMenu(item, targetNested) {
      var nestEl = targetNested || screenMoreEl;
      if (!nestEl || !item) return;
      var parentEl = item.closest('.sn-popover') || activeSubmenuEl || (open && open.el);
      if (nestedAnchorItem === item && activeNestedEl === nestEl && !nestEl.hidden) {
        placeFloatingMenu(item, nestEl, parentEl);
        return;
      }
      closeNestedMenu();
      nestedAnchorItem = item;
      activeNestedEl = nestEl;
      nestEl.hidden = false;
      item.classList.add('is-open');
      item.setAttribute('aria-expanded', 'true');
      placeFloatingMenu(item, nestEl, parentEl);
    }

    function openSubmenu(item, targetSubmenu) {
      var subEl = targetSubmenu || qualityEl;
      if (!subEl) return;
      if (submenuAnchorItem === item && activeSubmenuEl === subEl && !subEl.hidden) {
        placeSubmenu(item, subEl);
        return;
      }
      closeSubmenu();
      submenuAnchorItem = item;
      activeSubmenuEl = subEl;
      subEl.hidden = false;
      item.classList.add('is-open');
      item.setAttribute('aria-expanded', 'true');
      placeSubmenu(item, subEl);
    }

    if (ctrlBtn) {
      ctrlBtn.addEventListener('click', function (e) {
        e.preventDefault();
        openPopover(menuEl, ctrlBtn, 'right');
      });
    }

    if (menuEl) {
      var items = Array.prototype.slice.call(menuEl.querySelectorAll('.sn-menu__item'));
      var submenuMap = {
        screen: screenEl,
        quality: qualityEl,
        window: windowEl,
        sound: soundEl,
        security: securitySubEl,
        peripherals: peripheralsEl,
        tools: toolsEl,
        more: moreEl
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
            clipboardEnabled = !clipboardEnabled;
            syncClipboardMenuUi();
            if (IS_TAURI) {
              Bridge.sessionCommand({
                type: 'set_clipboard_enabled',
                enabled: clipboardEnabled
              }).catch(function () {});
            }
            toast(clipboardEnabled ? '已开启剪贴板同步' : '已关闭剪贴板同步');
            closePopover();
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
            switchToNextDisplay();
          }
        });
      });
    }

    if (soundPlayBtn) {
      soundPlayBtn.addEventListener('click', function (e) {
        e.preventDefault();
        var nextPlay = soundPlayBtn.getAttribute('aria-checked') !== 'true';
        applyRemoteAudioMuted(!nextPlay, true);
        closePopover();
      });
    }

    if (watchOnlyMenuBtn) {
      watchOnlyMenuBtn.addEventListener('click', function (e) {
        e.preventDefault();
        var nextWatch = !watchMode;
        if (IS_TAURI && typeof Bridge.setSessionWatchOnly === 'function') {
          Bridge.setSessionWatchOnly(nextWatch)
            .then(function () {
              setWatchMode(nextWatch);
              toast(nextWatch ? '已开启观看模式（禁止操作）' : '已恢复远程操作控制');
            })
            .catch(function (err) {
              toast('切换观看模式失败：' + String(err || '未知错误'));
            });
        } else {
          setWatchMode(nextWatch);
          toast(nextWatch ? '已开启观看模式（预览）' : '已恢复远程操作控制（预览）');
        }
        closePopover();
      });
    }

    if (lockNowBtn) {
      lockNowBtn.addEventListener('click', function (e) {
        e.preventDefault();
        closePopover();
        lockRemoteScreenNow();
      });
    }

    if (autoLockExitBtn && secLock) {
      autoLockExitBtn.addEventListener('click', function (e) {
        e.preventDefault();
        applyLockOnExit(!Boolean(secLock.checked), true, true);
        closePopover();
      });
    }

    if (mtlsSwitchEl) {
      mtlsSwitchEl.addEventListener('change', function () {
        var enabled = Boolean(mtlsSwitchEl.checked);
        var previewMsg = enabled
          ? '已开启 mTLS 双向加密握手'
          : '已关闭端到端 mTLS 加密（中转外层仍受 mTLS 保护）';
        if (!IS_TAURI || typeof Bridge.setSessionMtlsMode !== 'function') {
          linkSecurityState.encryptConnection = enabled;
          syncLinkSecurityUi();
          toast(previewMsg);
          return;
        }
        mtlsSwitchEl.disabled = true;
        Bridge.setSessionMtlsMode(enabled)
          .then(function () {
            linkSecurityState.encryptConnection = enabled;
            toast(enabled ? '正在重新协商 mTLS 加密连接…' : '正在切换为标准连接（中转外层仍受 mTLS 保护）…');
          })
          .catch(function (err) {
            mtlsSwitchEl.checked = !enabled;
            toast('切换 mTLS 模式失败：' + String(err || '未知错误'));
          })
          .then(function () {
            mtlsSwitchEl.disabled = false;
          });
      });
    }

    if (peripheralsEl) {
      var COMBO_MAP = {
        spotlight: { mods: ['MetaLeft'], key: 'Space', label: 'Spotlight (⌘Space)' },
        'switch-app': { mods: ['MetaLeft'], key: 'Tab', label: '切换应用 (⌘Tab)' },
        'force-quit': { mods: ['AltLeft', 'MetaLeft'], key: 'Escape', label: '强制退出应用 (⌥⌘Esc)' },
        screenshot: { mods: ['ShiftLeft', 'MetaLeft'], key: 'Digit3', label: '截屏 (⇧⌘3)' }
      };
      Array.prototype.forEach.call(
        peripheralsEl.querySelectorAll('[data-combo]'),
        function (btn) {
          btn.addEventListener('click', function (e) {
            e.preventDefault();
            var kind = btn.getAttribute('data-combo');
            closePopover();
            if (kind === 'lock-screen') {
              lockRemoteScreenNow();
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

    if (toolsEl) {
      var toolBtns = Array.prototype.slice.call(toolsEl.querySelectorAll('[data-tool]'));
      toolBtns.forEach(function (btn) {
        btn.addEventListener('click', function (e) {
          e.preventDefault();
          var kind = btn.getAttribute('data-tool');
          if (kind === 'transfer' && toolPermissions.allowFileTransfer === false) {
            toast('被控端已禁止本次远程协助使用文件传输');
            return;
          }
          if (kind === 'terminal' && toolPermissions.allowTerminal === false) {
            toast('远程终端仅限本人账号使用');
            return;
          }
          if (kind === 'portmap' && toolPermissions.allowPortMap === false) {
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

    if (qualityEl || fpsMoreEl) {
      if (qualityEl) {
        Array.prototype.forEach.call(
          qualityEl.querySelectorAll('.sn-submenu__item'),
          function (item) {
            if (item === fpsMoreMenuItem) return;
            item.addEventListener('pointerenter', scheduleNestedClose);
          }
        );
        var qualityBlock = qualityEl.querySelector('.sn-submenu__block');
        if (qualityBlock) {
          qualityBlock.addEventListener('pointerenter', scheduleNestedClose);
        }
      }
      var options = [];
      if (qualityEl) {
        options = options.concat(
          Array.prototype.slice.call(qualityEl.querySelectorAll('.sn-submenu__item[data-group]'))
        );
      }
      if (fpsMoreEl) {
        options = options.concat(
          Array.prototype.slice.call(fpsMoreEl.querySelectorAll('.sn-submenu__item[data-group]'))
        );
      }
      options.forEach(function (opt) {
        opt.addEventListener('click', function () {
          var group = opt.getAttribute('data-group');
          var val = opt.getAttribute('data-value');
          if (!group) return;
          if (opt.getAttribute('aria-disabled') === 'true') {
            if (group === 'codec' && val === 'hevc') {
              toast('当前主机或本机解码端暂不支持 HEVC 硬件编解码');
            } else if (group === 'codec' && val === 'av1') {
              toast('当前主机或本机解码端暂不支持 AV1 硬件编解码');
            }
            return;
          }
          options.forEach(function (other) {
            if (other.getAttribute('data-group') !== group) return;
            var checked = other === opt;
            other.setAttribute('aria-checked', checked ? 'true' : 'false');
            var check = other.querySelector('.sn-check');
            if (check) check.hidden = !checked;
          });
          if (group === 'codec') {
            var targetCodec = normalizeCodec(val) || 'h264';
            if (hasDisplayConfig && normalizeCodec(streamState.codec) === targetCodec) {
              syncCodecMenuUi();
              return;
            }
            var prevRawCodecChoice = streamState.codec;
            var prevPinnedCodec = userPinnedCodec;
            userPinnedCodec = targetCodec;
            streamState.codec = targetCodec;
            syncCodecMenuUi();
            renderAllResolutionLists();
            if (hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
              hudRows[7].textContent = formatHudResolution(
                streamState.width + 'x' + streamState.height
              );
            }
            if (IS_TAURI) {
              pendingUserCodecTarget = targetCodec;
              Bridge.sessionCommand({
                type: 'set_codec',
                codec: targetCodec
              }).catch(function (err) {
                pendingUserCodecTarget = null;
                streamState.codec = prevRawCodecChoice;
                userPinnedCodec = prevPinnedCodec;
                syncCodecMenuUi();
                renderAllResolutionLists();
                if (hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
                  hudRows[7].textContent = formatHudResolution(
                    streamState.width + 'x' + streamState.height
                  );
                }
                toast('切换编码器失败：' + String(err || '未知错误'));
              });
            }
            var advAfterCodec = evaluateHighRefreshAdvisoryLocal(
              streamState.width,
              streamState.height,
              streamState.fps,
              targetCodec
            );
            var codecLabel = formatCodecLabel(targetCodec);
            if (targetCodec === 'h264' && advAfterCodec.level !== 'optimal') {
              toast(
                advAfterCodec.can_enable_hevc
                  ? '已切换至 H.264；当前高分高刷可能受硬编限制，满帧建议开启 HEVC 或切至 ' +
                      formatRecommendedTarget(advAfterCodec)
                  : '已切换至 H.264；当前高分高刷可能受硬编限制，满帧建议切至 ' +
                      formatRecommendedTarget(advAfterCodec)
              );
            } else {
              toast('已切换视频编码器至 ' + codecLabel);
            }
            return;
          }
          if (group === 'fps') {
            var fpsNum = Number(val);
            var prevFpsVal = streamState.fps;
            var prevFpsRawCodec = streamState.codec;
            var prevCodec = effectiveCodec();
            if (isFinite(fpsNum) && fpsNum > 0) {
              streamState.fps = fpsNum;
              syncFpsMenuUi(fpsNum);
            }
            var fpsFeedback = buildHighRefreshSwitchToast(
              streamState.width,
              streamState.height,
              fpsNum,
              prevCodec,
              '已切换目标帧率至 ' + val + ' fps'
            );
            if (fpsFeedback.autoHevc) {
              streamState.codec = 'hevc';
              syncCodecMenuUi();
              if (hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
                hudRows[7].textContent = formatHudResolution(
                  streamState.width + 'x' + streamState.height
                );
              }
            }
            renderAllResolutionLists();
            if (IS_TAURI) {
              if (typeof Bridge.saveStreamPrefs === 'function' && isFinite(fpsNum) && fpsNum > 0) {
                Bridge.saveStreamPrefs({ fps: fpsNum }).catch(function () {});
              }
              Bridge.sessionCommand({
                type: 'set_stream_params',
                width: 0,
                height: 0,
                fps: Number(val)
              }).catch(function (err) {
                streamState.fps = prevFpsVal;
                streamState.codec = prevFpsRawCodec;
                syncFpsMenuUi(prevFpsVal);
                syncCodecMenuUi();
                renderAllResolutionLists();
                if (hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
                  hudRows[7].textContent = formatHudResolution(
                    streamState.width + 'x' + streamState.height
                  );
                }
                toast('切换帧率失败：' + String(err || '未知错误'));
              });
            }
            toast(fpsFeedback.text || '已切换目标帧率至 ' + val + ' fps');
            return;
          }
          if (group === 'bitrate') {
            if (val === 'auto') {
              currentBitratePreset = 'auto';
              var autoBps =
                streamState.width > 0 && streamState.height > 0
                  ? recommendedAutoBitrateBps(
                      streamState.width,
                      streamState.height,
                      streamState.fps
                    )
                  : 30000000;
              if (IS_TAURI) {
                lastAutoBitrateSentBps = autoBps;
                if (typeof Bridge.saveStreamPrefs === 'function') {
                  Bridge.saveStreamPrefs({
                    bitratePreset: 'auto',
                    bitrateBps: autoBps
                  }).catch(function () {});
                }
                Bridge.sessionCommand({ type: 'set_bitrate', bps: autoBps }).catch(function () {
                  if (lastAutoBitrateSentBps === autoBps) {
                    lastAutoBitrateSentBps = 0;
                  }
                });
                toast('已切换码率：自动 (' + Math.round(autoBps / 1000000) + ' Mbps)');
                return;
              }
            } else if (BITRATE_BPS[val]) {
              currentBitratePreset = val;
              lastAutoBitrateSentBps = 0;
              if (IS_TAURI) {
                if (typeof Bridge.saveStreamPrefs === 'function') {
                  Bridge.saveStreamPrefs({
                    bitratePreset: val,
                    bitrateBps: BITRATE_BPS[val]
                  }).catch(function () {});
                }
                Bridge.sessionCommand({ type: 'set_bitrate', bps: BITRATE_BPS[val] }).catch(
                  function () {}
                );
                toast('已切换码率');
                return;
              }
            }
          }
          /* 浏览器预览码率切换：仅改勾选态 + Toast（§6 S3 / T21 U3） */
          toast('画质将在下次连接生效');
        });
      });
    }

    /* ── 三档连接模式切换（控制中心 & 画面失败常驻面板共用，任何状态始终可点）── */
    function switchConnectionMode(rawMode) {
      var nextMode = normalizeConnectionMode(rawMode);
      var modeLabel = formatConnectionModeLabel(nextMode);
      hasActiveSessionConnectionMode = true;
      syncConnectionModeUi(nextMode);
      closePopover();
      if (!IS_TAURI) {
        toast('已切换连接模式：' + modeLabel + '（预览）');
        return;
      }
      if (typeof Bridge.setSessionConnectionMode !== 'function') {
        toast('当前版本不支持切换连接模式');
        return;
      }
      sessionSwitchingPending = false;
      sessionSwitchAttempts = 0;
      cancelSessionSwitchTimer();
      sessionLifecycleState = 'connecting';
      hasHardwareVideo = false;
      setHasVideo(false);
      realSessionActive = false;
      showStageOverlay('connecting', '正在按「' + modeLabel + '」模式连接…', '持久化保存，切换后立即按新模式连接。');
      toast('正在按「' + modeLabel + '」模式连接…');
      Bridge.setSessionConnectionMode(nextMode)
        .then(function (label) {
          if (hudRows.length >= 2 && label) {
            hudRows[1].textContent = String(label);
          }
        })
        .catch(function (err) {
          var errMsg = String(err || '切换连接模式失败');
          sessionLifecycleState = 'ended';
          hasHardwareVideo = false;
          setHasVideo(false);
          realSessionActive = false;
          showStageOverlay('ended', '连接失败', errMsg);
          toast(errMsg);
          if (typeof Bridge.getAppPrefs === 'function') {
            Bridge.getAppPrefs()
              .then(function (prefs) {
                if (
                  sessionLifecycleState === 'ended' &&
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
      sessionSwitchingPending = false;
      sessionSwitchAttempts = 0;
      cancelSessionSwitchTimer();
      pendingDisconnectFlags.preempted = false;
      pendingDisconnectFlags.busyControlled = false;
      var modeLabel = formatConnectionModeLabel(currentConnectionMode);
      sessionLifecycleState = 'connecting';
      hasHardwareVideo = false;
      setHasVideo(false);
      realSessionActive = false;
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
        showStageOverlay('ended', '连接失败', '当前版本暂不支持手动重连');
        return;
      }
      fn(useTakeover).catch(function (err) {
        var errMsg = String(err || '重新连接失败');
        sessionLifecycleState = 'ended';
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

    connModeSegs.forEach(function (seg) {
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

    if (btnStageRetryNow) {
      btnStageRetryNow.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        triggerStageReconnectNow();
      });
    }
    if (btnStageDisconnect) {
      btnStageDisconnect.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        exitSession();
      });
    }
    if (btnStageReconnect) {
      btnStageReconnect.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        triggerStageReconnectNow(
          endedVariant === 'preempted' || endedVariant === 'busy_controlled'
        );
      });
    }
    if (btnStageClose) {
      btnStageClose.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        closeSessionWindow(false);
      });
    }

    /* ── 全屏（§6 S3：使用 Tauri 原生 NSWindow 全屏，保留 sibling CAMetalLayer） ── */
    var nativeFullscreen = false;

    function syncFullscreenLabels() {
      var isFs = Boolean(nativeFullscreen || win.classList.contains('is-fullscreen'));
      var text = isFs ? '退出全屏幕' : '进入全屏幕';
      var labels = document.querySelectorAll('.sn-fullscreen-label');
      Array.prototype.forEach.call(labels, function (el) {
        el.textContent = text;
      });
    }

    function applyNativeFullscreenState(isFs) {
      nativeFullscreen = Boolean(isFs);
      win.classList.toggle('is-fullscreen', nativeFullscreen);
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
      win.classList.add('is-fullscreen');
      syncFullscreenLabels();
    }

    function exitFallback() {
      win.classList.remove('is-fullscreen');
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
      if (win.classList.contains('is-fullscreen')) {
        exitFallback();
      } else {
        enterFallback();
      }
    }

    /* ── 退出远控（§6 S3：断开并销毁 S1 窗口回到主窗口 P1）────────── */
    var sessionSwitchTimer = 0;
    var sessionSwitchingPending = false;
    var sessionSwitchAttempts = 0;
    var SESSION_SWITCH_DELAYS = [1500, 2000, 2500, 3000, 3000, 3000];
    function cancelSessionSwitchTimer() {
      if (sessionSwitchTimer) {
        window.clearTimeout(sessionSwitchTimer);
        sessionSwitchTimer = 0;
      }
    }
    function closeSessionWindow(lockRemote) {
      sessionSwitchingPending = false;
      sessionSwitchAttempts = 0;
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
      closeSessionWindow(Boolean(secLock && secLock.checked));
    }

    /* ── 快捷键（§7.3）────────────────────────────────────────── */
    var swallowEscapeKeyup = false;
    var swallowNextScreenKeyup = false;
    var flushStageWheel = function () {};
    var flushStagePointerMove = function () {};
    var invalidateStageRectCache = function () {};
    document.addEventListener('keydown', function (e) {
      var target = e.target;
      var typing =
        target &&
        (target.tagName === 'INPUT' ||
          target.tagName === 'SELECT' ||
          target.tagName === 'TEXTAREA' ||
          target.isContentEditable);

      if (e.key === 'Escape') {
        if (privacyPreviewOverlay && !privacyPreviewOverlay.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          closePrivacyPreview();
          return;
        }
        if (privacyModalBackdrop && !privacyModalBackdrop.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          closePrivacyModal();
          return;
        }
        if (shortcutsModalBackdrop && !shortcutsModalBackdrop.hidden) {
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
        if (remoteUpdateModalBackdrop && !remoteUpdateModalBackdrop.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          closeRemoteUpdateModal();
          return;
        }
        /* Esc 仅在有打开的菜单/气泡时逐级关闭并吞掉按压与抬起事件；否则透传给被控端 */
        if (activeNestedEl && !activeNestedEl.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          closeNestedMenu();
          return;
        }
        if (activeSubmenuEl && !activeSubmenuEl.hidden) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          closeSubmenu();
          return;
        }
        if (open) {
          e.preventDefault();
          swallowEscapeKeyup = true;
          closePopover();
          return;
        }
      }

      if (typing || isAnySessionModalOpen()) return;

      /* ⌥⌘N：切换下一个屏幕（macOS 上 Option+N 会产出 Dead/˜，必须按物理 e.code 匹配并吞掉对应 keyup） */
      if (
        e.altKey &&
        e.metaKey &&
        !e.ctrlKey &&
        (e.code === 'KeyN' || e.key === 'n' || e.key === 'N')
      ) {
        e.preventDefault();
        swallowNextScreenKeyup = true;
        switchToNextDisplay();
        return;
      }

      /* Tauri 真实控制会话：转发键盘按下（含单键 f/F 与未消费的 Esc） */
      if (Bridge && Bridge.isTauri && realSessionActive && !watchMode && !open) {
        e.preventDefault();
        flushStagePointerMove();
        flushStageWheel();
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

    if (Bridge && Bridge.isTauri) {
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
        if (!realSessionActive || watchMode || open || isAnySessionModalOpen()) return;
        var target = e.target;
        var typing =
          target &&
          (target.tagName === 'INPUT' ||
            target.tagName === 'SELECT' ||
            target.tagName === 'TEXTAREA' ||
            target.isContentEditable);
        if (typing) return;
        e.preventDefault();
        flushStagePointerMove();
        flushStageWheel();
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
      invalidateStageRectCache = function () {
        cachedStageRect.width = 0;
        cachedStageRect.height = 0;
      };
      function getStageRectFast() {
        if (cachedStageRect.width > 0 && cachedStageRect.height > 0) {
          return cachedStageRect;
        }
        var r = stage.getBoundingClientRect();
        if (r.width > 0 && r.height > 0) {
          cachedStageRect.left = r.left;
          cachedStageRect.top = r.top;
          cachedStageRect.width = r.width;
          cachedStageRect.height = r.height;
        }
        return r;
      }
      function updateCachedStageLineHeight() {
        var lh = parseFloat(window.getComputedStyle(stage).lineHeight);
        if (isFinite(lh) && lh > 0) cachedStageLineHeight = lh;
      }
      function reportStageRect() {
        updateCachedStageLineHeight();
        var r = stage.getBoundingClientRect();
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
      window.__rcScheduleStageRectSync = function () {
        if (typeof window.requestAnimationFrame === 'function') {
          window.requestAnimationFrame(reportStageRect);
        } else {
          reportStageRect();
        }
        window.setTimeout(reportStageRect, 120);
        window.setTimeout(reportStageRect, 350);
      };

      /* 订阅 Rust 侧 session://update 事件流（T21 U5 / §6 / U-M7 / U-M8） */
      var CONNECT_PHASE_TEXT = {
        endpoint_creating: '正在初始化连接…',
        resolving_route: '正在协商连接路由…',
        signaling: '正在协商连接路由…',
        probing: '正在探测直连/中继通道…',
        connecting: '正在探测直连/中继通道…',
        awaiting_welcome: '正在验证身份与协商参数…',
        first_frame_pending: '已连接，等待远端画面…'
      };
      var hostScreenLocked = false;
      var hostCaptureSuspended = false;
      var hostScreenStateReceivedWhilePending = false;
      var degradedVideoNotice = false;
      function syncStageHintForHostScreenState() {
        if (!stageOverlayEl) return;
        if (
          sessionSwitchingPending ||
          sessionLifecycleState === 'connecting' ||
          sessionLifecycleState === 'reconnecting' ||
          sessionLifecycleState === 'ended'
        ) {
          return;
        }
        if (sessionLifecycleState !== 'active') return;
        /* 对齐 UU 远程：被控端锁屏期间不遮挡桌面远控画面（允许直接看到锁屏画面并输入密码解锁桌面）；
         * 仅在显示器熄屏恢复采集过渡或降级模式下提示。 */
        if (hostCaptureSuspended) {
          showStageOverlay('notice', '正在唤醒被控端显示器并恢复画面…', '');
          return;
        }
        if (degradedVideoNotice) {
          showStageOverlay('notice', '硬件视频渲染不可用（当前为降级模式）', '');
          return;
        }
        hideStageOverlay();
      }
      function scheduleSessionSwitchRetry() {
        if (sessionSwitchAttempts >= SESSION_SWITCH_DELAYS.length) {
          sessionSwitchingPending = false;
          sessionLifecycleState = 'ended';
          hasHardwareVideo = false;
          setHasVideo(false);
          realSessionActive = false;
          showStageOverlay(
            'ended',
            '自动重连超时',
            '远端桌面切换未完成，可点击重新连接或切换连接模式'
          );
          return;
        }
        var delay = SESSION_SWITCH_DELAYS[sessionSwitchAttempts];
        sessionSwitchAttempts += 1;
        var attemptLabel = sessionSwitchAttempts + '/' + SESSION_SWITCH_DELAYS.length;
        sessionLifecycleState = 'reconnecting';
        showStageOverlay(
          'reconnecting',
          '远端正在切换系统桌面，自动重连中 (' + attemptLabel + ')…',
          ''
        );
        cancelSessionSwitchTimer();
        sessionSwitchTimer = window.setTimeout(function () {
          sessionSwitchTimer = 0;
          if (!sessionSwitchingPending) return;
          if (typeof Bridge.reconnectLastSession !== 'function') {
            scheduleSessionSwitchRetry();
            return;
          }
          Bridge.reconnectLastSession().catch(function () {
            if (sessionSwitchingPending) {
              scheduleSessionSwitchRetry();
            }
          });
        }, delay);
      }
      function isUserDisconnectReason(reason) {
        return reason === '用户主动断开' || reason === '已主动断开远控会话';
      }
      function resetSessionControlsForNewSession(preserveHostScreenState) {
        pendingDisconnectFlags.preempted = false;
        pendingDisconnectFlags.busyControlled = false;
        syncStageEndedPanelVariant('normal');
        remoteAudioMuted = false;
        displaysRequested = false;
        initialSessionPrefsApplied = false;
        toolPermissions = {
          allowFileTransfer: true,
          allowTerminal: true,
          allowPortMap: true
        };
        syncToolPermissionsUi();
        if (!preserveHostScreenState) {
          hostScreenLocked = false;
          hostCaptureSuspended = false;
          hostScreenStateReceivedWhilePending = false;
        }
        degradedVideoNotice = false;
        displaysState = {
          displays: [],
          activeDisplayId: 0
        };
        renderDisplayTabs();
        syncSecurityState();
        clipboardEnabled = true;
        syncClipboardMenuUi();
        seenNegotiated = false;
        hasActiveSessionSecurity = false;
        linkSecurityState.peerFingerprint = '';
        syncLinkSecurityUi();
        autoAppliedSavedRes = false;
        hasDisplayConfig = false;
        pendingUserResTarget = null;
        pendingUserCodecTarget = null;
        prevDisplayWidth = 0;
        prevDisplayHeight = 0;
        lastAutoBitrateSentBps = 0;
        syncConnectionModeUi(currentConnectionMode);
        streamState.width = 0;
        streamState.height = 0;
        streamState.displayWidth = 0;
        streamState.displayHeight = 0;
        streamState.displayHidpi = false;
        streamState.nativeWidth = 0;
        streamState.nativeHeight = 0;
        streamState.codec = '';
        streamState.supportedCodecs = [];
        streamState.clientSupportsHevc = false;
        streamState.clientSupportsAv1 = false;
        streamState.advisory = null;
        streamState.hasServerPresets = false;
        streamState.presets = DEFAULT_MOCK_PRESETS.slice();
        syncCodecMenuUi();
        renderAllResolutionLists();
        remoteUpdateState.hostVersion = null;
        if (!sessionSwitchingPending) {
          cancelPostRestartVerifyTimer();
          remoteUpdateState.inProgress = false;
          remoteUpdateState.stage = 'idle';
          remoteUpdateState.targetVersion = '';
          remoteUpdateState.lastError = '';
          if (remoteUpdateModalBackdrop) remoteUpdateModalBackdrop.hidden = true;
        }
        syncRemoteUpdateUi();
      }

      function applyMediaStreamActive(data) {
        var backendStr = typeof data.backend === 'string' ? data.backend : '';
        hasHardwareVideo = backendStr.indexOf('metal') !== -1;
        setHasVideo(hasHardwareVideo);
        degradedVideoNotice = !hasHardwareVideo && backendStr.indexOf('降级') !== -1;
        syncStageHintForHostScreenState();
        var negW = Number(data.width);
        var negH = Number(data.height);
        var negFps = Number(data.fps);
        if (isFinite(negW) && negW > 0) streamState.width = negW;
        if (isFinite(negH) && negH > 0) streamState.height = negH;
        if (isFinite(negFps) && negFps > 0) {
          streamState.fps = negFps;
          syncFpsMenuUi(negFps);
        }
        if (!streamState.hasServerPresets && streamState.width > 0 && streamState.height > 0) {
          streamState.nativeWidth = streamState.nativeWidth || streamState.width;
          streamState.nativeHeight = streamState.nativeHeight || streamState.height;
          streamState.presets = buildFallbackPresets(streamState.width, streamState.height);
        }
        renderAllResolutionLists();
        if (hudRows.length >= 8 && data.width && data.height) {
          hudRows[7].textContent = formatHudResolution(data.width + 'x' + data.height);
        }
        applySavedSessionPrefsIfReady();
        requestSessionDisplaysOnce();
        reportStageRect();
      }

      function handleSessionUpdate(upd) {
        if (!upd || !upd.kind) return;
        var data = upd.data || {};
        if (upd.kind === 'connecting') {
          if (sessionLifecycleState !== 'connecting') {
            resetSessionControlsForNewSession(false);
          }
          hostScreenLocked = false;
          hostCaptureSuspended = false;
          hostScreenStateReceivedWhilePending = false;
          degradedVideoNotice = false;
          sessionLifecycleState = 'connecting';
          cancelSessionSwitchTimer();
          seenNegotiated = false;
          hasHardwareVideo = false;
          setHasVideo(false);
          stopLocalTicker();
          realSessionActive = true;
          if (typeof data.watch_only === 'boolean') {
            setWatchMode(data.watch_only);
          }
          var phaseText =
            (data.phase && CONNECT_PHASE_TEXT[data.phase]) || '正在协商连接路由…';
          showStageOverlay('connecting', phaseText, '');
          reportStageRect();
          return;
        }
        if (upd.kind === 'reconnecting') {
          stopLocalTicker();
          sessionLifecycleState = 'reconnecting';
          seenNegotiated = false;
          hasHardwareVideo = false;
          setHasVideo(false);
          realSessionActive = false;
          var attempt = Number(data.attempt) || 1;
          var maxAttempts = Number(data.max_attempts || data.maxAttempts) || 8;
          var recReason = data.reason ? String(data.reason) : '';
          showStageOverlay(
            'reconnecting',
            '网络中断，正在自动重连 (' + attempt + '/' + maxAttempts + ')…',
            recReason || '正在等待网络恢复并重新协商路由…'
          );
          return;
        }
        if (upd.kind === 'media_state') {
          if (data.paused === true) {
            hasHardwareVideo = false;
            setHasVideo(false);
          }
          return;
        }
        if (upd.kind === 'media_resumed') {
          hostScreenStateReceivedWhilePending = false;
          sessionLifecycleState = 'active';
          sessionSwitchingPending = false;
          sessionSwitchAttempts = 0;
          cancelSessionSwitchTimer();
          seenNegotiated = true;
          seenAnyConnected = true;
          stopLocalTicker();
          realSessionActive = true;
          applyMediaStreamActive(data);
          return;
        }
        if (upd.kind === 'negotiated') {
          if (sessionLifecycleState === 'ended' || sessionLifecycleState === 'reconnecting') {
            resetSessionControlsForNewSession(hostScreenStateReceivedWhilePending);
          }
          hostScreenStateReceivedWhilePending = false;
          sessionLifecycleState = 'active';
          sessionSwitchingPending = false;
          sessionSwitchAttempts = 0;
          cancelSessionSwitchTimer();
          if (
            remoteUpdateState.inProgress &&
            remoteUpdateState.stage === 'restarting' &&
            !remoteUpdateState.hostVersion
          ) {
            cancelPostRestartVerifyTimer();
            postRestartVerifyTimer = window.setTimeout(function () {
              postRestartVerifyTimer = 0;
              if (
                remoteUpdateState.inProgress &&
                remoteUpdateState.stage === 'restarting' &&
                !remoteUpdateState.hostVersion
              ) {
                remoteUpdateState.inProgress = false;
                remoteUpdateState.stage = 'idle';
                remoteUpdateState.targetVersion = '';
                remoteUpdateState.lastError = '';
                if (remoteUpdateModalBackdrop) remoteUpdateModalBackdrop.hidden = true;
                syncRemoteUpdateUi();
              }
            }, 8000);
          }
          syncRemoteUpdateUi();
          seenNegotiated = true;
          seenAnyConnected = true;
          stopLocalTicker();
          realSessionActive = true;
          if (typeof data.watch_only === 'boolean') {
            setWatchMode(data.watch_only);
          }
          hasActiveSessionSecurity = true;
          if (typeof data.mtls_active === 'boolean') {
            linkSecurityState.encryptConnection = data.mtls_active;
          }
          linkSecurityState.peerFingerprint = data.peer_cert_fingerprint
            ? String(data.peer_cert_fingerprint)
            : '';
          syncTransportUi(data.transport);
          applyMediaStreamActive(data);
          return;
        }
        if (upd.kind === 'privacy_state') {
          if (typeof data.mode === 'string') privacyState.mode = data.mode;
          if (typeof data.preset === 'string' && data.preset) {
            privacyState.preset = normalizePrivacyPreset(data.preset);
          }
          syncPrivacyAndHostAudioUi();
          if (data.supported === false && privacyState.mode === 'off') {
            toast('当前被控端暂不支持物理防窥幕布');
          }
          return;
        }
        if (upd.kind === 'host_mute_state') {
          hostAudioState.muted = Boolean(data.muted);
          syncPrivacyAndHostAudioUi();
          if (data.supported === false) {
            toast('当前被控端音频设备不支持系统静音控制');
          }
          return;
        }
        if (upd.kind === 'mouse_mode_state') {
          if (typeof data.mode === 'string' && data.mode) {
            peripheralsState.mouseMode = data.mode;
            syncPeripheralsUi();
          }
          return;
        }
        if (upd.kind === 'displays_state') {
          if (Array.isArray(data.displays)) {
            displaysState.displays = data.displays.slice();
            displaysState.activeDisplayId = Number(data.active_display_id || 0);
            renderDisplayTabs();
          }
          return;
        }
        if (upd.kind === 'virtual_display_error') {
          toast('虚拟屏操作失败：' + String(data.message || '系统不支持或权限不足'));
          return;
        }
        if (upd.kind === 'host_version') {
          cancelPostRestartVerifyTimer();
          remoteUpdateState.hostVersion = data;
          if (remoteUpdateState.inProgress && remoteUpdateState.stage === 'restarting') {
            if (!data || data.isOwnerSession !== true) {
              remoteUpdateState.inProgress = false;
              remoteUpdateState.stage = 'idle';
              remoteUpdateState.targetVersion = '';
              remoteUpdateState.lastError = '';
              if (remoteUpdateModalBackdrop) remoteUpdateModalBackdrop.hidden = true;
              syncRemoteUpdateUi();
              return;
            }
            if (data.version) {
              var expectedTarget =
                remoteUpdateState.targetVersion ||
                (remoteUpdateState.latestRelease && remoteUpdateState.latestRelease.version) ||
                '';
              if (expectedTarget && !isNewerSemver(expectedTarget, data.version)) {
                remoteUpdateState.inProgress = false;
                remoteUpdateState.stage = 'succeeded';
                remoteUpdateState.lastError = '';
                closeRemoteUpdateModal();
                toast('被控端已成功升级至 v' + data.version);
              } else if (expectedTarget) {
                var staleMsg =
                  '被控端重连后仍为旧版本 v' +
                  data.version +
                  '（目标 v' +
                  expectedTarget +
                  '），升级未生效，可重试';
                applyRemoteUpdateStatus({
                  stage: 'failed',
                  progressPct: 0,
                  message: staleMsg,
                  error: staleMsg
                });
                return;
              } else {
                remoteUpdateState.inProgress = false;
                remoteUpdateState.stage = 'idle';
                remoteUpdateState.lastError = '';
                closeRemoteUpdateModal();
              }
            }
          }
          syncRemoteUpdateUi();
          return;
        }
        if (upd.kind === 'remote_update_status') {
          if (remoteUpdateState.hostVersion && remoteUpdateState.hostVersion.isOwnerSession === true) {
            applyRemoteUpdateStatus(data);
          }
          return;
        }
        if (upd.kind === 'host_screen_state') {
          hostScreenLocked = Boolean(data.locked);
          hostCaptureSuspended = Boolean(data.capture_suspended);
          if (sessionLifecycleState !== 'active') {
            hostScreenStateReceivedWhilePending = true;
          }
          syncStageHintForHostScreenState();
          return;
        }
        if (upd.kind === 'display_config') {
          hostScreenStateReceivedWhilePending = false;
          sessionLifecycleState = 'active';
          stopLocalTicker();
          realSessionActive = true;
          if (!seenNegotiated) {
            setHasVideo(true);
            reportStageRect();
          }
          syncStageHintForHostScreenState();
          var cfgW = Number(data.width);
          var cfgH = Number(data.height);
          var cfgFps = Number(data.fps);
          var natW = Number(data.native_width);
          var natH = Number(data.native_height);
          var dispW = Number(data.display_width);
          var dispH = Number(data.display_height);
          var maxFps = Number(data.max_fps);
          var hasValidCfgDims = isFinite(cfgW) && cfgW > 0 && isFinite(cfgH) && cfgH > 0;
          var dimsChanged =
            hasValidCfgDims &&
            (cfgW !== prevDisplayWidth || cfgH !== prevDisplayHeight);
          if (isFinite(cfgW) && cfgW > 0) {
            streamState.width = cfgW;
            prevDisplayWidth = cfgW;
          }
          if (isFinite(cfgH) && cfgH > 0) {
            streamState.height = cfgH;
            prevDisplayHeight = cfgH;
          }
          if (isFinite(dispW) && dispW > 0 && isFinite(dispH) && dispH > 0) {
            streamState.displayWidth = dispW;
            streamState.displayHeight = dispH;
            streamState.displayHidpi = Boolean(data.display_hidpi);
          } else {
            streamState.displayWidth = 0;
            streamState.displayHeight = 0;
            streamState.displayHidpi = false;
          }
          if (isFinite(cfgFps) && cfgFps > 0) {
            streamState.fps = cfgFps;
            syncFpsMenuUi(cfgFps);
          }
          if (isFinite(natW) && natW > 0) streamState.nativeWidth = natW;
          if (isFinite(natH) && natH > 0) streamState.nativeHeight = natH;
          if (isFinite(maxFps) && maxFps > 0) streamState.maxFps = maxFps;
          var cfgCodec = normalizeCodec(data.codec);
          streamState.codec = cfgCodec;
          streamState.supportedCodecs = Array.isArray(data.supported_codecs)
            ? data.supported_codecs.slice()
            : [];
          if (typeof data.client_supports_hevc === 'boolean') {
            streamState.clientSupportsHevc = data.client_supports_hevc;
          }
          streamState.clientSupportsAv1 =
            typeof data.client_supports_av1 === 'boolean' ? data.client_supports_av1 : false;
          if (data.advisory && typeof data.advisory === 'object') {
            streamState.advisory = data.advisory;
          }
          if (Array.isArray(data.presets) && data.presets.length > 0) {
            streamState.presets = data.presets;
            streamState.hasServerPresets = true;
          } else if (!streamState.hasServerPresets) {
            var fbW = streamState.nativeWidth || streamState.width;
            var fbH = streamState.nativeHeight || streamState.height;
            if (fbW > 0 && fbH > 0) {
              streamState.presets = buildFallbackPresets(fbW, fbH);
            }
          }
          if (hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
            hudRows[7].textContent = formatHudResolution(
              streamState.width + 'x' + streamState.height
            );
          }
          hasDisplayConfig = true;
          syncCodecMenuUi();
          renderAllResolutionLists();
          maybeAutoApplySavedResolution();
          if (pendingUserCodecTarget) {
            var wantedCodec = pendingUserCodecTarget;
            var authoritativeCodec = cfgCodec || 'h264';
            pendingUserCodecTarget = null;
            if (authoritativeCodec !== wantedCodec) {
              toast('被控端保持 ' + formatCodecLabel(authoritativeCodec) + ' 编码');
            }
          }
          if (pendingUserResTarget && hasValidCfgDims) {
            var matchedStreamTarget =
              Math.abs(cfgW - pendingUserResTarget.width) <= 2 &&
              Math.abs(cfgH - pendingUserResTarget.height) <= 2;
            var matchedDisplayTarget =
              streamState.displayWidth > 0 &&
              streamState.displayHeight > 0 &&
              Math.abs(streamState.displayWidth - pendingUserResTarget.width) <= 2 &&
              Math.abs(streamState.displayHeight - pendingUserResTarget.height) <= 2;
            var matchedTarget = matchedStreamTarget || matchedDisplayTarget;
            var suppressConfirm = Boolean(pendingUserResTarget.suppressConfirmToast);
            if (matchedTarget || dimsChanged) {
              pendingUserResTarget = null;
              var confirmedAdv = evaluateHighRefreshAdvisoryLocal(
                cfgW,
                cfgH,
                streamState.fps,
                effectiveCodec()
              );
              if (confirmedAdv.level === 'optimal' && !(matchedTarget && suppressConfirm)) {
                var isHidpiOversampled =
                  streamState.displayWidth > 0 &&
                  streamState.displayHeight > 0 &&
                  (cfgW !== streamState.displayWidth || cfgH !== streamState.displayHeight);
                toast(
                  isHidpiOversampled
                    ? '当前分辨率：' +
                        streamState.displayWidth +
                        '×' +
                        streamState.displayHeight +
                        '（物理输出 ' +
                        cfgW +
                        '×' +
                        cfgH +
                        '）'
                    : '当前分辨率：' + cfgW + '×' + cfgH
                );
              }
            }
          }
          sessionLifecycleState = 'active';
          realSessionActive = true;
          applySavedSessionPrefsIfReady();
          maybeSyncAutoBitrate();
          requestSessionDisplaysOnce();
          return;
        }
        if (upd.kind === 'hud') {
          hostScreenStateReceivedWhilePending = false;
          sessionLifecycleState = 'active';
          stopLocalTicker();
          realSessionActive = true;
          if (!seenNegotiated) {
            /* 窗口迟到打开、仅经 sessionSnapshot 拉到 Hud 时，仍需透出底层 Metal 画面并补报矩形 */
            setHasVideo(true);
            reportStageRect();
          } else if (hasHardwareVideo) {
            setHasVideo(true);
          }
          syncStageHintForHostScreenState();
          if (
            streamState.width === 0 &&
            data.resolution &&
            typeof data.resolution === 'string'
          ) {
            var resMatch = data.resolution.match(/^(\d+)\s*[x×]\s*(\d+)$/i);
            if (resMatch) {
              streamState.width = Number(resMatch[1]);
              streamState.height = Number(resMatch[2]);
              if (!streamState.hasServerPresets && streamState.width > 0 && streamState.height > 0) {
                streamState.nativeWidth = streamState.nativeWidth || streamState.width;
                streamState.nativeHeight = streamState.nativeHeight || streamState.height;
                streamState.presets = buildFallbackPresets(streamState.width, streamState.height);
              }
              renderAllResolutionLists();
            }
          }
          syncTransportUi(data.transport);
          applySavedSessionPrefsIfReady();
          requestSessionDisplaysOnce();
          applyHudSnapshot(data);
          return;
        }
        if (upd.kind === 'session_switching') {
          sessionSwitchingPending = true;
          sessionLifecycleState = 'reconnecting';
          showStageOverlay(
            'reconnecting',
            data.reason || '远端正在切换系统桌面，自动重连中…',
            ''
          );
          return;
        }
        if (upd.kind === 'tool_permissions_updated') {
          applyToolPermissionsData(data);
          return;
        }
        if (upd.kind === 'tool_permission_denied') {
          var deniedUi = (data && (data.ui_error || data.uiError)) || null;
          if (data && data.channel === 1) {
            toolPermissions.allowFileTransfer = false;
            syncToolPermissionsUi();
          } else if (data && data.channel === 2) {
            toolPermissions.allowTerminal = false;
            syncToolPermissionsUi();
          } else if (data && data.channel === 3) {
            toolPermissions.allowPortMap = false;
            syncToolPermissionsUi();
          }
          if (ErrorDisplay && deniedUi) {
            ErrorDisplay.showToast(deniedUi, { toastFn: toast });
          } else {
            var chName = ErrorDisplay ? ErrorDisplay.channelLabel(data && data.channel) : '远程工具';
            toast('被控端已禁止本次远程协助使用' + chName);
          }
          return;
        }
        if (upd.kind === 'disconnected') {
          var discUi = ErrorDisplay ? ErrorDisplay.extractUiError(data) : null;
          var discReason = data && data.reason ? String(data.reason) : '';
          var discPreempted = Boolean(
            (data && data.preempted) ||
              (discUi && discUi.code === 'session.preempted') ||
              discReason.indexOf('已被其他设备接管') !== -1 ||
              discReason.toLowerCase().indexOf('preempted') !== -1
          );
          var discBusy = Boolean(
            !discPreempted &&
              ((data && (data.busy_controlled || data.busyControlled)) ||
                (discUi && discUi.code === 'signal.target_in_session') ||
                discReason.indexOf('target_in_session') !== -1 ||
                discReason.indexOf('HostBusyControlled') !== -1)
          );
          if (discPreempted) {
            sessionSwitchingPending = false;
            sessionSwitchAttempts = 0;
            cancelSessionSwitchTimer();
            stopLocalTicker();
            pendingDisconnectFlags.preempted = true;
            pendingDisconnectFlags.busyControlled = false;
            sessionLifecycleState = 'ended';
            seenNegotiated = false;
            hasHardwareVideo = false;
            hostScreenLocked = false;
            hostCaptureSuspended = false;
            hostScreenStateReceivedWhilePending = false;
            degradedVideoNotice = false;
            setHasVideo(false);
            realSessionActive = false;
            if (endedVariant !== 'preempted') {
              toast('当前远控连接已被其他设备接管');
            }
            showStageOverlay(
              'ended',
              '当前远控连接已被其他设备接管',
              '当前连接已被其他设备接管，如需继续控制可点击「重新接管」。',
              null,
              'preempted'
            );
          } else if (discBusy) {
            sessionSwitchingPending = false;
            sessionSwitchAttempts = 0;
            cancelSessionSwitchTimer();
            stopLocalTicker();
            pendingDisconnectFlags.preempted = false;
            pendingDisconnectFlags.busyControlled = true;
            sessionLifecycleState = 'ended';
            seenNegotiated = false;
            hasHardwareVideo = false;
            setHasVideo(false);
            realSessionActive = false;
            showStageOverlay(
              'ended',
              '接管当前设备',
              '当前设备正在被控中，接管设备后可进行远控。',
              null,
              'busy_controlled'
            );
          }
          return;
        }
        if (upd.kind === 'ended') {
          var endedUi = ErrorDisplay ? ErrorDisplay.extractUiError(data) : null;
          var reason =
            (endedUi && endedUi.message) ||
            (data.reason ? String(data.reason) : '连接已断开');
          var rawReason = data.reason ? String(data.reason) : reason;
          var isPreempted = Boolean(
            pendingDisconnectFlags.preempted ||
              (data && data.preempted) ||
              (endedUi && endedUi.code === 'session.preempted') ||
              (typeof rawReason === 'string' &&
                (rawReason.indexOf('已被其他设备接管') !== -1 ||
                  rawReason.toLowerCase().indexOf('preempted') !== -1))
          );
          var isBusyControlled = Boolean(
            !isPreempted &&
              (pendingDisconnectFlags.busyControlled ||
                (data && (data.busy_controlled || data.busyControlled)) ||
                (endedUi && endedUi.code === 'signal.target_in_session') ||
                (typeof rawReason === 'string' &&
                  (rawReason.indexOf('target_in_session') !== -1 ||
                    rawReason.indexOf('HostBusyControlled') !== -1)))
          );
          pendingDisconnectFlags.preempted = false;
          pendingDisconnectFlags.busyControlled = false;
          var prevEndedSameReason =
            sessionLifecycleState === 'ended' &&
            stageDescEl &&
            stageDescEl.textContent === reason;
          stopLocalTicker();
          sessionLifecycleState = 'ended';
          seenNegotiated = false;
          hasHardwareVideo = false;
          hostScreenLocked = false;
          hostCaptureSuspended = false;
          hostScreenStateReceivedWhilePending = false;
          degradedVideoNotice = false;
          setHasVideo(false);
          realSessionActive = false;
          if (isUserDisconnectReason(rawReason)) {
            sessionSwitchingPending = false;
            sessionSwitchAttempts = 0;
            cancelSessionSwitchTimer();
            closeSessionWindow();
            return;
          }
          if (isPreempted) {
            sessionSwitchingPending = false;
            sessionSwitchAttempts = 0;
            cancelSessionSwitchTimer();
            if (endedVariant !== 'preempted') {
              toast('当前远控连接已被其他设备接管');
            }
            showStageOverlay(
              'ended',
              '当前远控连接已被其他设备接管',
              '当前连接已被其他设备接管，如需继续控制可点击「重新接管」。',
              null,
              'preempted'
            );
            return;
          }
          if (isBusyControlled) {
            sessionSwitchingPending = false;
            sessionSwitchAttempts = 0;
            cancelSessionSwitchTimer();
            showStageOverlay(
              'ended',
              '接管当前设备',
              '当前设备正在被控中，接管设备后可进行远控。',
              null,
              'busy_controlled'
            );
            return;
          }
          if (
            (sessionSwitchingPending ||
              (remoteUpdateState.inProgress && remoteUpdateState.stage === 'restarting') ||
              (typeof rawReason === 'string' && rawReason.indexOf('正在切换系统桌面') !== -1)) &&
            typeof Bridge.reconnectLastSession === 'function'
          ) {
            sessionSwitchingPending = true;
            toast(
              remoteUpdateState.inProgress && remoteUpdateState.stage === 'restarting'
                ? '被控端正在重启升级，自动重连中…'
                : rawReason
            );
            scheduleSessionSwitchRetry();
            return;
          }
          /* 红线：任何连接失败 / 超时 / 重连耗尽 / 对端断开绝不自动关闭窗口，常驻展示失败交互面板 */
          if (!prevEndedSameReason) {
            toast(
              endedUi && ErrorDisplay
                ? ErrorDisplay.formatToastText(endedUi, reason)
                : reason
            );
          }
          showStageOverlay(
            'ended',
            (endedUi && endedUi.title) || (seenAnyConnected ? '远控连接已断开' : '连接失败'),
            reason,
            endedUi
          );
        }
      }

      function fetchInitialSessionSnapshot() {
        if (typeof Bridge.sessionSnapshot !== 'function') return;
        Bridge.sessionSnapshot()
          .then(function (snap) {
            if (!snap || !snap.kind) return;
            /* 若监听已先收到更晚的活跃/终态事件，勿用过期的 connecting 快照回退覆盖 */
            if (snap.kind === 'connecting' && sessionLifecycleState !== 'idle') return;
            handleSessionUpdate(snap);
          })
          .catch(function () {});
      }

      /* Review M8 / #1：先完成事件监听注册，再拉取会话快照（含后端 last_terminal_error 补发），
       * 消除 listen 异步注册与 sessionSnapshot 之间的竞态窗口 */
      var sessionUpdateListenPromise = Bridge.onSessionUpdate(handleSessionUpdate);
      if (sessionUpdateListenPromise && typeof sessionUpdateListenPromise.then === 'function') {
        sessionUpdateListenPromise.then(fetchInitialSessionSnapshot, fetchInitialSessionSnapshot);
      } else {
        fetchInitialSessionSnapshot();
      }
      if (typeof Bridge.onUpdateRestartRequired === 'function') {
        Bridge.onUpdateRestartRequired(function (payload) {
          var ver = payload && payload.latestVersion ? String(payload.latestVersion).trim() : '';
          toast(
            ver
              ? '应用已在后台更新至 v' + ver + '，当前远控结束后重启即可生效'
              : '应用已在后台更新至新版，当前远控结束后重启即可生效'
          );
        });
      }
      if (typeof Bridge.getActiveSessionInfo === 'function') {
        Bridge.getActiveSessionInfo()
          .then(function (info) {
            if (info && info.active && info.toolPermissions) {
              applyToolPermissionsData(info.toolPermissions);
            }
          })
          .catch(function () {});
      }
      if (typeof Bridge.onActiveSessionState === 'function') {
        Bridge.onActiveSessionState(function (info) {
          if (info && info.active && info.toolPermissions) {
            applyToolPermissionsData(info.toolPermissions);
          } else if (info && !info.active) {
            toolPermissions = {
              allowFileTransfer: true,
              allowTerminal: true,
              allowPortMap: true
            };
            syncToolPermissionsUi();
          }
        });
      }
      if (typeof Bridge.getSessionHostVersion === 'function') {
        Bridge.getSessionHostVersion()
          .then(function (hv) {
            if (hv) {
              remoteUpdateState.hostVersion = hv;
              syncRemoteUpdateUi();
            }
          })
          .catch(function () {});
      }
      if (typeof Bridge.getCachedRelease === 'function') {
        Bridge.getCachedRelease()
          .then(function (rel) {
            if (rel && rel.version) {
              remoteUpdateState.latestRelease = rel;
              syncRemoteUpdateUi();
              return;
            }
            if (typeof Bridge.checkForUpdates === 'function') {
              return Bridge.checkForUpdates().then(function (res) {
                if (res && res.release && res.release.version) {
                  remoteUpdateState.latestRelease = res.release;
                  syncRemoteUpdateUi();
                }
              });
            }
          })
          .catch(function () {});
      }

      reportStageRect();
      if (typeof window.ResizeObserver === 'function') {
        var ro = new window.ResizeObserver(reportStageRect);
        ro.observe(stage);
      }

      /* Stage 指针与滚轮输入转发（按实时 watchMode 动态门控，观看模式零注入，T21 U9 / U-M7） */
      var hudWrap = document.getElementById('hud-wrap');
      function isStageInputTarget(target) {
        if (!target) return false;
        if (hudWrap && hudWrap.contains(target)) return false;
        if (stageOverlayEl && !stageOverlayEl.hidden && stageOverlayEl.contains(target)) return false;
        if (open || isAnySessionModalOpen()) return false;
        return true;
      }

      var MOVE_COALESCE_WINDOW_MS = 4;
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
        moveBatch.lastEmitMs = clock.nowMs();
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

      flushStagePointerMove = flushPointerMoveBatch;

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
        var now = clock.nowMs();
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
        wheelBatch.lastEmitMs = clock.nowMs();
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

      flushStageWheel = flushWheelBatch;

      stage.addEventListener('pointermove', function (e) {
        if (!realSessionActive || watchMode || !isStageInputTarget(e.target)) return;
        enqueueStagePointerMove(e);
      });

      stage.addEventListener('pointerdown', function (e) {
        if (e.button === 2) {
          e.preventDefault();
        }
        if (!realSessionActive || watchMode || !isStageInputTarget(e.target)) return;
        flushWheelBatch();
        sendStagePointerMoveNow(e);
        Bridge.sendInputEvent({
          kind: 'mouse_button',
          button: e.button,
          pressed: true
        }).catch(function () {});
      });

      stage.addEventListener('pointerup', function (e) {
        if (!realSessionActive || watchMode || !isStageInputTarget(e.target)) return;
        flushWheelBatch();
        sendStagePointerMoveNow(e);
        Bridge.sendInputEvent({
          kind: 'mouse_button',
          button: e.button,
          pressed: false
        }).catch(function () {});
      });

      function flushAllStageInputBatches() {
        flushPointerMoveBatch();
        flushWheelBatch();
      }
      stage.addEventListener('pointerleave', flushAllStageInputBatches);
      window.addEventListener('blur', flushAllStageInputBatches);

      stage.addEventListener(
        'wheel',
        function (e) {
          if (!realSessionActive || watchMode || !isStageInputTarget(e.target)) return;
          e.preventDefault();
          var dx = Number(e.deltaX) || 0;
          var dy = Number(e.deltaY) || 0;
          if (!dx && !dy) return;
          var mode = e.deltaMode || 0;
          var now = clock.nowMs();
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
      invalidateStageRectCache();
      if (open) place(open.el, open.anchor, open.align);
      if (activeSubmenuEl && !activeSubmenuEl.hidden && submenuAnchorItem) {
        placeSubmenu(submenuAnchorItem, activeSubmenuEl);
      }
      if (activeNestedEl && !activeNestedEl.hidden && nestedAnchorItem) {
        var parentEl = nestedAnchorItem.closest('.sn-popover') || activeSubmenuEl || (open && open.el);
        placeFloatingMenu(nestedAnchorItem, activeNestedEl, parentEl);
      }
    });

    /* ── 独立预览（?preview=s2|s3|s3-quality|s4）─────────────────
     * 浮层默认收起；带参数时自动打开对应浮层，便于 file:// 逐屏验收。
     * 不属于产品交互。 */
    var preview = params.get('preview') || '';
    if (preview === 's2') {
      openPopover(securityEl, shieldBtn, 'center');
    } else if (preview === 's3' || preview === 's3-quality') {
      openPopover(menuEl, ctrlBtn, 'right');
      if (preview === 's3-quality' && qualityItem) openSubmenu(qualityItem, qualityEl);
    } else if (preview === 's4') {
      /* HUD 常驻，无需额外动作 */
    }
  }

  /* ── 启动 ─────────────────────────────────────────────────────── */
  function boot() {
    initTerminal();
    initSession();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', boot);
  } else {
    boot();
  }

  /* 时钟注入点（§8.6.2）：传一个返回毫秒的函数；换钟后计时从新钟的当前时刻起算 */
  window.RCSession = {
    setClock: function (fn) {
      if (typeof fn === 'function') clock.nowMs = fn;
    },
    formatHms: formatHms
  };
})();
