/* session-state.js —— 会话共享状态、DOM 缓存、常量、时钟注入、Toast 与格式化工具 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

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

  /* ── 共享常量 ──────────────────────────────────────────────────── */
  var MOCK = {
    screenName: '显示屏1 (Built-in Retina Display)'
  };

  var SVG_NS = 'http://www.w3.org/2000/svg';
  var HIGH_REFRESH_FPS_THRESHOLD = 90;
  var H264_HIGH_REFRESH_MAX_PIXEL_RATE = 280000000;

  var BITRATE_BPS = {
    '150m': 150000000,
    '100m': 100000000,
    '60m': 60000000,
    '30m': 30000000,
    '14m': 14000000,
    '8m': 8000000,
    '4m': 4000000
  };

  var DEFAULT_MOCK_PRESETS = [
    { width: 3024, height: 1964, label: '3024 × 1964', is_native: false, is_hidpi: false },
    { width: 2560, height: 1600, label: '2560 × 1600', is_native: false, is_hidpi: false },
    { width: 1920, height: 1200, label: '1920 × 1200', is_native: false, is_hidpi: false },
    { width: 1512, height: 982, label: '1512 × 982 (HiDPI)', is_native: true, is_hidpi: true },
    { width: 1386, height: 900, label: '1386 × 900', is_native: false, is_hidpi: false },
    { width: 1110, height: 720, label: '1110 × 720', is_native: false, is_hidpi: false },
    { width: 832, height: 540, label: '832 × 540', is_native: false, is_hidpi: false }
  ];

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

  var SHORTCUT_CATALOG = [
    { id: 'cmd+tab', label: '切换应用程序（含 ⇧⌘Tab）', key: '⌘Tab' },
    { id: 'cmd+space', label: '聚焦搜索 (Spotlight)', key: '⌘Space' },
    { id: 'cmd+`', label: '切换同应用窗口（含 ⇧⌘`）', key: '⌘`' },
    { id: 'cmd+w', label: '关闭当前窗口/标签页', key: '⌘W' },
    { id: 'cmd+q', label: '退出当前应用', key: '⌘Q' },
    { id: 'cmd+h', label: '隐藏当前窗口（含 ⌥⌘H）', key: '⌘H' },
    { id: 'cmd+m', label: '最小化当前窗口', key: '⌘M' },
    { id: 'shift+cmd+3', label: '全屏截图', key: '⇧⌘3' },
    { id: 'shift+cmd+4', label: '区域截图', key: '⇧⌘4' },
    { id: 'shift+cmd+5', label: '录屏与截屏面板', key: '⇧⌘5' },
    { id: 'alt+cmd+esc', label: '强制退出应用', key: '⌥⌘Esc' },
    { id: 'ctrl+up', label: '调度中心 (Mission Control)', key: '⌃↑' },
    { id: 'ctrl+down', label: '应用窗口 (App Exposé)', key: '⌃↓' },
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

  var CODEC_PREF_LABELS = {
    auto: '自动均衡',
    office_clear: '办公清晰',
    ultra_low_latency: '游戏模式'
  };

  var CODEC_PREF_HINTS = {
    auto: '按网络与刷新率自动平衡画质与延迟',
    office_clear: '优先文字清晰度，推荐开启静止画面无损锐化',
    ultra_low_latency: '优先最低硬件延迟与满帧跟手，已自动暂停静止画面无损锐化'
  };

  var SESSION_SWITCH_DELAYS = [1500, 2000, 2500, 3000, 3000, 3000];
  var REMOTE_UPDATE_SWITCH_DELAYS = [
    2000, 3000, 3000, 4000, 4000, 5000, 5000, 5000, 5000, 5000, 5000,
    5000, 5000, 5000, 5000, 5000, 5000, 5000, 5000, 5000, 5000
  ];

  var CONNECT_PHASE_TEXT = {
    endpoint_creating: '正在初始化连接…',
    resolving_route: '正在协商连接路由…',
    signaling: '正在协商连接路由…',
    probing: '正在探测直连/中继通道…',
    connecting: '正在探测直连/中继通道…',
    awaiting_welcome: '正在验证身份与协商参数…',
    first_frame_pending: '已连接，等待远端画面…'
  };

  /* ── 通用纯函数 / 格式化工具 ───────────────────────────────────── */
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

  function normalizeConnectionMode(raw) {
    var s = String(raw || '').trim().toLowerCase();
    if (s === 'p2p_only' || s === 'p2p-only' || s === 'p2p') return 'p2p_only';
    if (s === 'tcp_relay' || s === 'tcp-relay' || s === 'relay') return 'tcp_relay';
    return 'auto';
  }

  function normalizeCodecPref(raw) {
    var s = String(raw || '').trim().toLowerCase();
    if (s === 'office_clear' || s === 'office-clear') return 'office_clear';
    if (s === 'ultra_low_latency' || s === 'ultra-low-latency') return 'ultra_low_latency';
    return 'auto';
  }

  function formatConnectionModeLabel(mode) {
    var m = normalizeConnectionMode(mode);
    if (m === 'p2p_only') return '仅 P2P';
    if (m === 'tcp_relay') return 'TCP 中继';
    return '自动';
  }

  function formatTransportBadge(raw) {
    var text = String(raw || '').trim();
    if (!text) return 'UDP LAN';
    var lower = text.toLowerCase();
    if (
      lower === 'tcp relay' ||
      lower === 'relay' ||
      lower === 'tcp_relay' ||
      lower === 'tcp-relay' ||
      lower === 'mtls relay' ||
      lower === 'mtls_relay' ||
      lower === 'mtls-relay' ||
      lower === 'mtls 中继' ||
      lower === 'tcp 中继' ||
      lower === '中继'
    ) {
      return 'mTLS Relay';
    }
    if (lower === 'tcp p2p' || lower === 'tcp_p2p' || lower === 'tcp-p2p') {
      return 'TCP P2P';
    }
    if (lower === 'udp p2p' || lower === 'udp_p2p' || lower === 'udp-p2p') {
      return 'UDP P2P';
    }
    return text;
  }

  function isDirectTransport(raw) {
    return formatTransportBadge(raw) !== 'mTLS Relay';
  }

  function formatFingerprintAbbr(fp) {
    var clean = String(fp || '').trim();
    if (!clean) return '--';
    if (clean.length <= 14) return clean;
    return clean.slice(0, 8) + '…' + clean.slice(-6);
  }

  function formatHudBitrate(kbps) {
    if (!isFinite(kbps) || kbps < 0) return '0.0 Kbps';
    if (kbps >= 1000) return (kbps / 1000).toFixed(1) + ' Mbps';
    return kbps.toFixed(1) + ' Kbps';
  }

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

  function normalizePrivacyPreset(p) {
    if (p === 'custom') return 'custom';
    return PRESET_LABELS[p] ? p : 'preset-1';
  }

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

  function isAnySessionModalOpen(ctx) {
    var d = ctx.dom;
    var ErrorDisplay = ctx.ErrorDisplay;
    if (d.privacyModalBackdrop && !d.privacyModalBackdrop.hidden) return true;
    if (d.privacyPreviewOverlay && !d.privacyPreviewOverlay.hidden) return true;
    if (d.shortcutsModalBackdrop && !d.shortcutsModalBackdrop.hidden) return true;
    if (d.remoteUpdateModalBackdrop && !d.remoteUpdateModalBackdrop.hidden) return true;
    if (ErrorDisplay && typeof ErrorDisplay.isModalOpen === 'function' && ErrorDisplay.isModalOpen()) {
      return true;
    }
    return false;
  }

  /* ── 创建会话上下文（DOM 缓存 + 初始状态）─────────────────────── */
  function createSessionContext() {
    var win = document.getElementById('session-window');
    var stage = document.getElementById('session-stage');
    if (!win || !stage) return null;

    var Bridge = window.RCBridge;
    var IS_TAURI = Boolean(Bridge && Bridge.isTauri);
    var ErrorDisplay = window.RCErrorDisplay || null;

    var hudEl = document.getElementById('session-hud');
    var stageEndedPanelEl = document.getElementById('stage-ended-panel');

    var dom = {
      win: win,
      stage: stage,
      timerEl: document.getElementById('session-timer'),
      hudElapsedEl: document.getElementById('hud-elapsed'),
      hudEl: hudEl,
      hudWrap: document.getElementById('hud-wrap'),
      hudRows: hudEl ? Array.prototype.slice.call(hudEl.querySelectorAll('span')) : [],
      shieldBtn: document.getElementById('btn-shield'),
      netSignalBtn: document.getElementById('btn-net-signal'),
      netDetailPopoverEl: document.getElementById('net-detail-popover'),
      netDetailSignalEl: document.getElementById('net-detail-signal'),
      netDetailRttEl: document.getElementById('net-detail-rtt'),
      netDetailFrameMsEl: document.getElementById('net-detail-frame-ms'),
      netDetailFpsEl: document.getElementById('net-detail-fps'),
      netDetailBitrateEl: document.getElementById('net-detail-bitrate'),
      netDetailLossEl: document.getElementById('net-detail-loss'),
      netDetailChannelEl: document.getElementById('net-detail-channel'),
      netDetailRemoteIpRowEl: document.getElementById('net-detail-remote-ip-row'),
      netDetailRemoteIpEl: document.getElementById('net-detail-remote-ip'),
      netDetailLocalIpRowEl: document.getElementById('net-detail-local-ip-row'),
      netDetailLocalIpEl: document.getElementById('net-detail-local-ip'),
      netDetailSelfNatEl: document.getElementById('net-detail-self-nat'),
      netDetailPeerNatEl: document.getElementById('net-detail-peer-nat'),
      netDetailDirectDiagEl: document.getElementById('net-detail-direct-diag'),
      netDetailClientVerEl: document.getElementById('net-detail-client-ver'),
      netDetailClientOsEl: document.getElementById('net-detail-client-os'),
      netDetailHwCodecEl: document.getElementById('net-detail-hw-codec'),
      netDetailCodecEl: document.getElementById('net-detail-codec'),
      netDetailCaptureEl: document.getElementById('net-detail-capture'),
      ctrlBtn: document.getElementById('btn-control-center'),
      screenTabEl: document.getElementById('screen-tab'),
      screenTabsEl: document.getElementById('screen-tabs'),
      screenNameEl: document.getElementById('screen-name'),
      addScreenBtn: document.getElementById('btn-add-screen'),
      nextScreenMenuBtn: document.getElementById('menu-next-screen'),
      screenResMenuEl: document.getElementById('screen-res-menu'),
      screenResListEl: document.getElementById('screen-res-list'),
      tabFitWindowBtn: document.getElementById('btn-tab-fit-window'),
      securityEl: document.getElementById('security-popover'),
      menuEl: document.getElementById('control-menu'),
      screenEl: document.getElementById('screen-menu'),
      screenItem: document.getElementById('menu-screen'),
      screenMainResListEl: document.getElementById('screen-main-res-list'),
      screenMoreEl: document.getElementById('screen-more-menu'),
      screenMoreResListEl: document.getElementById('screen-more-res-list'),
      qualityEl: document.getElementById('quality-menu'),
      qualityItem: document.getElementById('menu-quality'),
      fpsOptionsListEl: document.getElementById('fps-options-list'),
      codecPrefSegEl: document.getElementById('codec-pref-seg'),
      codecPrefHintEl: document.getElementById('codec-pref-hint'),
      codecOptionListEl: document.getElementById('codec-option-list'),
      codecAv1Btn: document.getElementById('opt-codec-av1'),
      codecAv1BadgeEl: document.getElementById('badge-codec-av1'),
      codecHevcBtn: document.getElementById('opt-codec-hevc'),
      codecHevcBadgeEl: document.getElementById('badge-codec-hevc'),
      codecH264Btn: document.getElementById('opt-codec-h264'),
      codecH264BadgeEl: document.getElementById('badge-codec-h264'),
      codecReprobeBtn: document.getElementById('btn-codec-reprobe'),
      codecChoiceHintEl: document.getElementById('codec-choice-hint'),
      qualityAdvisoryHintEl: document.getElementById('quality-advisory-hint'),
      screenAdvisoryHintEl: document.getElementById('screen-advisory-hint'),
      screenResAdvisoryHintEl: document.getElementById('screen-res-advisory-hint'),
      windowEl: document.getElementById('window-menu'),
      windowItem: document.getElementById('menu-window'),
      soundEl: document.getElementById('sound-menu'),
      soundItem: document.getElementById('menu-sound'),
      soundPlayBtn: document.getElementById('opt-sound-play'),
      securitySubEl: document.getElementById('security-menu'),
      securityItem: document.getElementById('menu-security'),
      watchOnlyMenuBtn: document.getElementById('opt-watch-only'),
      lockNowBtn: document.getElementById('btn-lock-remote-now'),
      autoLockExitBtn: document.getElementById('opt-auto-lock-exit'),
      hostMuteBtn: document.getElementById('opt-host-mute'),
      hostRestoreAudioBtn: document.getElementById('opt-host-restore-audio'),
      privacyModeMenuItem: document.getElementById('menu-privacy-mode'),
      privacyModeValEl: document.getElementById('menu-privacy-mode-val'),
      privacyModeMenuEl: document.getElementById('privacy-mode-menu'),
      openPrivacyModalBtn: document.getElementById('btn-open-privacy-modal'),
      privacyModalBackdrop: document.getElementById('privacy-modal-backdrop'),
      privacyModalCloseBtn: document.getElementById('btn-privacy-modal-close'),
      privacyUploadBtn: document.getElementById('btn-privacy-upload'),
      privacyFileInput: document.getElementById('privacy-file-input'),
      privacyCustomCard: document.getElementById('privacy-custom-card'),
      privacyCustomImg: document.getElementById('privacy-custom-img'),
      privacyCustomEmpty: document.getElementById('privacy-custom-empty'),
      privacyLastUsedBadge: document.getElementById('privacy-last-used-badge'),
      privacyPresetsGrid: document.getElementById('privacy-presets-grid'),
      privacyPreviewBtn: document.getElementById('btn-privacy-preview'),
      privacyCancelBtn: document.getElementById('btn-privacy-cancel'),
      privacyConfirmBtn: document.getElementById('btn-privacy-confirm'),
      privacyPreviewOverlay: document.getElementById('privacy-preview-overlay'),
      privacyPreviewSurface: document.getElementById('privacy-preview-surface'),
      privacyPreviewImg: document.getElementById('privacy-preview-img'),
      privacyPreviewCaption: document.getElementById('privacy-preview-caption'),
      privacyPreviewCloseBtn: document.getElementById('btn-privacy-preview-close'),
      optSendSysShortcutsBtn: document.getElementById('opt-send-sys-shortcuts'),
      btnConfigShortcuts: document.getElementById('btn-config-shortcuts'),
      menuMouseModeItem: document.getElementById('menu-mouse-mode'),
      menuMouseModeValEl: document.getElementById('menu-mouse-mode-val'),
      mouseModeMenuEl: document.getElementById('mouse-mode-menu'),
      shortcutsModalBackdrop: document.getElementById('shortcuts-modal-backdrop'),
      shortcutsModalCloseBtn: document.getElementById('btn-shortcuts-modal-close'),
      shortcutsListEl: document.getElementById('shortcuts-list'),
      shortcutsResetBtn: document.getElementById('btn-shortcuts-reset'),
      shortcutsCancelBtn: document.getElementById('btn-shortcuts-cancel'),
      shortcutsSaveBtn: document.getElementById('btn-shortcuts-save'),
      secTransportModeEl: document.getElementById('sec-transport-mode'),
      secMtlsStatusEl: document.getElementById('sec-mtls-status'),
      secPeerFpEl: document.getElementById('sec-peer-fp'),
      peripheralsEl: document.getElementById('peripherals-menu'),
      peripheralsItem: document.getElementById('menu-peripherals'),
      fitWindowBtn: document.getElementById('btn-fit-window'),
      windowFullscreenBtn: document.getElementById('btn-window-fullscreen'),
      toolsEl: document.getElementById('tools-menu'),
      toolsItem: document.getElementById('menu-tools'),
      moreEl: document.getElementById('more-menu'),
      moreItem: document.getElementById('menu-more'),
      showHudBtn: document.getElementById('opt-show-hud'),
      stillRefinementBtn: document.getElementById('opt-still-refinement'),
      stillRefinementStatusEl: document.getElementById('still-refinement-status'),
      btnRemoteUpdate: document.getElementById('btn-remote-update'),
      menuRemoteUpdateSep: document.getElementById('menu-remote-update-sep'),
      btnMenuRemoteUpdate: document.getElementById('btn-menu-remote-update'),
      menuRemoteUpdateLabel: document.getElementById('menu-remote-update-label'),
      remoteUpdateModalBackdrop: document.getElementById('remote-update-modal-backdrop'),
      remoteUpdateCloseBtn: document.getElementById('btn-remote-update-close'),
      remoteUpdateVerPill: document.getElementById('remote-update-ver-pill'),
      remoteUpdateArch: document.getElementById('remote-update-arch'),
      remoteUpdateDesc: document.getElementById('remote-update-desc'),
      remoteUpdateNotes: document.getElementById('remote-update-notes'),
      remoteUpdateProgress: document.getElementById('remote-update-progress'),
      remoteUpdateBarFill: document.getElementById('remote-update-bar-fill'),
      remoteUpdateStage: document.getElementById('remote-update-stage'),
      remoteUpdateBytes: document.getElementById('remote-update-bytes'),
      remoteUpdateError: document.getElementById('remote-update-error'),
      remoteUpdateCancelBtn: document.getElementById('btn-remote-update-cancel'),
      remoteUpdateConfirmBtn: document.getElementById('btn-remote-update-confirm'),
      connModeSegs: Array.prototype.slice.call(
        document.querySelectorAll('#conn-mode-seg, #stage-conn-mode-seg')
      ),
      stageOverlayEl: document.getElementById('stage-overlay'),
      stageSpinnerEl: document.getElementById('stage-spinner'),
      stageTitleEl: document.getElementById('stage-title'),
      stageDescEl: document.getElementById('stage-desc'),
      stageUiErrEl: document.getElementById('stage-uierr'),
      stageReconnectingActionsEl: document.getElementById('stage-reconnecting-actions'),
      stageEndedPanelEl: stageEndedPanelEl,
      stageEndedModeWrapEl: stageEndedPanelEl
        ? stageEndedPanelEl.querySelector('.sn-stage__mode-wrap')
        : null,
      btnStageRetryNow: document.getElementById('btn-stage-retry-now'),
      btnStageDisconnect: document.getElementById('btn-stage-disconnect'),
      btnStageReconnect: document.getElementById('btn-stage-reconnect'),
      btnStageClose: document.getElementById('btn-stage-close'),
      clipboardItem: document.getElementById('menu-clipboard'),
      clipboardStateEl: document.getElementById('menu-clipboard-state'),
      watchPill: document.getElementById('watch-pill'),
      secPrivacy: document.getElementById('sec-privacy'),
      secPrivacyDesc: document.getElementById('sec-privacy-desc'),
      secMute: document.getElementById('sec-mute'),
      secLock: document.getElementById('sec-lock'),
      secMuteValue: document.getElementById('sec-mute-value'),
      secLockValue: document.getElementById('sec-lock-value'),
      warningPill: document.getElementById('security-warning'),
      stageLockBanner: document.getElementById('stage-lock-banner'),
      stageLockBannerText: document.getElementById('stage-lock-banner-text'),
      btnStageLockUnlock: document.getElementById('btn-stage-lock-unlock'),
      btnStageLockCancelAuto: document.getElementById('btn-stage-lock-cancel-auto'),
      btnStageLockDismiss: document.getElementById('btn-stage-lock-dismiss'),
      secUnlockPanel: document.getElementById('sec-unlock-panel'),
      secUnlockDesc: document.getElementById('sec-unlock-desc'),
      secUnlockForm: document.getElementById('sec-unlock-form'),
      secUnlockPassword: document.getElementById('sec-unlock-password'),
      secUnlockEye: document.getElementById('sec-unlock-eye'),
      secUnlockPrivacyChk: document.getElementById('sec-unlock-privacy-chk'),
      secUnlockPrivacyText: document.getElementById('sec-unlock-privacy-text'),
      secUnlockRememberChk: document.getElementById('sec-unlock-remember-chk'),
      secUnlockErr: document.getElementById('sec-unlock-err'),
      secUnlockSubmit: document.getElementById('sec-unlock-submit'),
      secUnlockSaved: document.getElementById('sec-unlock-saved')
    };

    /* 屏幕 tab 文案以 §6.0 为准（HTML 已内联，保持一致） */
    if (dom.screenNameEl) {
      dom.screenNameEl.textContent = MOCK.screenName;
      dom.screenNameEl.parentNode.setAttribute('title', MOCK.screenName + ' — 右键切换分辨率');
    }

    var params = new URLSearchParams(window.location.search);

    /* 窗口标题 = 会话设备名（主窗口经 ?device= 传入；缺省取 §6.0 的 yii's MacBook Pro） */
    var deviceParam = params.get('device');
    if (deviceParam) document.title = deviceParam + ' — RabbitControl';

    /* 观看模式变体（§8.3 / U-M7：支持 URL 初始参数与 SessionUpdate 动态同步） */
    var hash = (window.location.hash || '').replace('#', '');
    var initialWatchMode =
      params.get('mode') === 'watch' || params.get('watch') === '1' || hash === 'watch';

    var state = {
      params: params,
      watchMode: initialWatchMode,
      clipboardEnabled: true,
      currentBitratePreset: 'auto',
      lastAutoBitrateSentBps: 0,
      realSessionActive: false,
      currentConnectionMode: 'auto',
      hasActiveSessionConnectionMode: false,
      hasActiveSessionSecurity: false,
      sessionLifecycleState: 'idle', /* idle | connecting | active | reconnecting | ended */
      hasHardwareVideo: false,
      preferredResolution: null,
      autoAppliedSavedRes: false,
      hasDisplayConfig: false,
      hasHudSnapshot: false,
      streamConfigVersion: 0,
      lastAdaptiveNoticeKey: '',
      pendingUserResTarget: null,
      prevDisplayWidth: 0,
      prevDisplayHeight: 0,
      seenNegotiated: false,
      seenAnyConnected: false,
      pendingUserCodecTarget: null,
      userPinnedCodec: null,
      codecChoiceState: null,
      codecReprobePending: false,
      lastCodecChoiceFeedbackKey: '',
      endedVariant: 'normal',
      prefsLoaded: false,
      displaysRequested: false,
      initialSessionPrefsApplied: false,
      remoteAudioMuted: false,
      nativeFullscreen: false,
      sessionSwitchTimer: 0,
      sessionSwitchingPending: false,
      sessionSwitchAttempts: 0,
      hostScreenLocked: false,
      hostCaptureSuspended: false,
      hostNoDisplayOutput: false,
      hostNoDisplayHint: '',
      hostLoginWindow: false,
      hostLockUsername: '',
      supportsDesktopUnlock: false,
      hostLockBannerDismissed: false,
      hostScreenStateReceivedWhilePending: false,
      desktopUnlockState: {
        submitting: false,
        error: '',
        cooldownUntil: 0,
        cooldownTimer: null,
        hasSavedPassword: false,
        savedPrivacyMode: 'off',
        privacyDefaultInit: false,
        enablePrivacyAfter: false,
        remember: false,
        configSeq: 0,
        submitSeq: 0
      },
      degradedVideoNotice: false,
      localTicker: null,
      openPopover: null, /* { el, anchor, align } */
      submenuAnchorItem: null,
      activeSubmenuEl: null,
      nestedAnchorItem: null,
      activeNestedEl: null,
      nestedCloseTimer: null,
      linkSecurityState: {
        encryptConnection: true,
        transport: 'UDP LAN',
        peerFingerprint: ''
      },
      clientAppInfo: {
        loaded: false,
        version: '',
        os: '',
        arch: ''
      },
      netDetailState: {
        connected: false,
        rttMs: null,
        frameMs: null,
        fps: null,
        bitrateKbps: null,
        lossPct: null,
        transport: '',
        mtlsActive: null,
        localIp: '',
        remoteIp: '',
        selfNat: '',
        peerNat: '',
        directDiag: '',
        directDiagTitle: '',
        backend: '',
        captureBackend: '',
        encoderHardware: null
      },
      remoteUpdateState: {
        hostVersion: null,
        latestRelease: null,
        releaseOs: '',
        inProgress: false,
        stage: 'idle',
        targetVersion: '',
        lastError: ''
      },
      pendingDisconnectFlags: {
        preempted: false,
        busyControlled: false
      },
      toolPermissions: {
        allowFileTransfer: true,
        allowTerminal: true,
        allowPortMap: true
      },
      streamState: {
        width: IS_TAURI ? 0 : 1512,
        height: IS_TAURI ? 0 : 982,
        displayWidth: 0,
        displayHeight: 0,
        displayHidpi: false,
        fps: 60,
        nativeWidth: IS_TAURI ? 0 : 1512,
        nativeHeight: IS_TAURI ? 0 : 982,
        maxFps: IS_TAURI ? 0 : 144,
        codec: IS_TAURI ? '' : 'hevc',
        supportedCodecs: IS_TAURI ? [] : ['hevc', 'h264'],
        clientSupportsHevc: !IS_TAURI,
        clientSupportsAv1: !IS_TAURI,
        advisory: null,
        adaptiveReason: null,
        requestedWidth: null,
        requestedHeight: null,
        requestedFps: null,
        hasServerPresets: false,
        presets: IS_TAURI ? [] : DEFAULT_MOCK_PRESETS.slice()
      },
      privacyState: {
        mode: 'off',
        preset: 'preset-1',
        customDataUrl: '',
        draftPreset: 'preset-1',
        draftCustomDataUrl: ''
      },
      hostAudioState: {
        muted: false,
        restoreOnExit: true
      },
      peripheralsState: {
        sendSystemShortcuts: false,
        shortcutExceptions: [],
        mouseMode: 'smart'
      },
      cursorShapeState: {
        visible: true,
        hasCustomShape: false,
        shapeId: 0,
        width: 0,
        height: 0,
        hotspotX: 0,
        hotspotY: 0,
        scalePct: 0,
        rgbaB64: null
      },
      stillRefinementEnabled: true,
      stillRefinementUserOverride: false,
      stillRefinementOpSeq: 0,
      stillRefinementNeedsResync: false,
      peerSupportsStillRefinement: null,
      codecSelectionPref: 'auto',
      codecPrefBusy: false,
      startupAutoApplyRollbacks: null,
      displaysState: {
        displays: [],
        activeDisplayId: 0
      }
    };

    return {
      Bridge: Bridge,
      IS_TAURI: IS_TAURI,
      ErrorDisplay: ErrorDisplay,
      dom: dom,
      state: state,
      fn: {
        flushStageWheel: function () {},
        flushStagePointerMove: function () {},
        invalidateStageRectCache: function () {},
        reportStageRect: function () {}
      }
    };
  }

  ns.clock = clock;
  ns.pad2 = pad2;
  ns.formatHms = formatHms;
  ns.startTicker = startTicker;
  ns.toast = toast;
  ns.MOCK = MOCK;
  ns.SVG_NS = SVG_NS;
  ns.HIGH_REFRESH_FPS_THRESHOLD = HIGH_REFRESH_FPS_THRESHOLD;
  ns.H264_HIGH_REFRESH_MAX_PIXEL_RATE = H264_HIGH_REFRESH_MAX_PIXEL_RATE;
  ns.BITRATE_BPS = BITRATE_BPS;
  ns.DEFAULT_MOCK_PRESETS = DEFAULT_MOCK_PRESETS;
  ns.PRIMARY_RESOLUTION_LIMIT = PRIMARY_RESOLUTION_LIMIT;
  ns.COMMON_RES_TIERS = COMMON_RES_TIERS;
  ns.SHORTCUT_CATALOG = SHORTCUT_CATALOG;
  ns.PRESET_LABELS = PRESET_LABELS;
  ns.MOUSE_MODE_LABELS = MOUSE_MODE_LABELS;
  ns.CODEC_PREF_LABELS = CODEC_PREF_LABELS;
  ns.CODEC_PREF_HINTS = CODEC_PREF_HINTS;
  ns.SESSION_SWITCH_DELAYS = SESSION_SWITCH_DELAYS;
  ns.REMOTE_UPDATE_SWITCH_DELAYS = REMOTE_UPDATE_SWITCH_DELAYS;
  ns.CONNECT_PHASE_TEXT = CONNECT_PHASE_TEXT;
  ns.createSvgIcon = createSvgIcon;
  ns.normalizeConnectionMode = normalizeConnectionMode;
  ns.normalizeCodecPref = normalizeCodecPref;
  ns.formatConnectionModeLabel = formatConnectionModeLabel;
  ns.formatTransportBadge = formatTransportBadge;
  ns.isDirectTransport = isDirectTransport;
  ns.formatFingerprintAbbr = formatFingerprintAbbr;
  ns.formatHudBitrate = formatHudBitrate;
  ns.normalizeCodec = normalizeCodec;
  ns.formatCodecLabel = formatCodecLabel;
  ns.formatCodecHudTag = formatCodecHudTag;
  ns.normalizePrivacyPreset = normalizePrivacyPreset;
  ns.parseSemverParts = parseSemverParts;
  ns.isNewerSemver = isNewerSemver;
  ns.formatUpdateBytes = formatUpdateBytes;
  ns.isAnySessionModalOpen = isAnySessionModalOpen;
  ns.createSessionContext = createSessionContext;
})();
