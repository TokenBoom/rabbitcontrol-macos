/* app-window-picker.js —— 单应用无缝窗口选择器状态机、防竞态代次守卫与事件接线（纯 DOM 渲染见 app-window-picker-render.js） */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});
  var BASE64_SAFE_RE = /^[A-Za-z0-9+/=]+$/;
  var OPENING_TIMEOUT_MS = 8000;
  var CAPABILITIES_TIMEOUT_MS = 3000;

  var ERROR_MAPPINGS = [
    [
      ["window mode is not enabled", "window_mode_disabled", "window mode disabled", "window mode is not allowed"],
      "对端暂未启用单应用模式（可能处于锁屏/登录界面或旧版客户端）"
    ],
    [["watch-only", "watch_only", "read-only"], "当前处于观看只读模式，无法执行此操作，请先切换为完整控制"],
    [
      ["binary updated", "restart required", "binaryupdatedrestartrequired"],
      "客户端已在后台更新，需重启应用后才能打开新的单应用窗口"
    ],
    [["client locked"], "客户端已锁定，请先解锁后再操作"],
    [["no active session", "session closed", "not connected"], "当前无活动远控会话，请点击重新连接"],
    [["timed out", "timeout"], "请求超时，请检查网络连接后重试"],
    [["screen recording", "accessibility", "permission denied"], "被控端缺少系统录屏或辅助功能权限，请先在被控端授权后重试"],
    [["app not found", "bundle not found"], "未在被控端找到该应用，请刷新应用列表"]
  ];

  function defaultCapabilities() {
    return {
      supports_window_mode: false, max_window_streams: 0, supports_unicode_text_input: false,
      supports_app_audio: false, supports_window_notifications: false, supports_window_file_drop: false
    };
  }

  var pickerState = {
    open: false, loading: false, connecting: false, query: "",
    targetDeviceId: null, targetDeviceKey: "", targetDevice: null,
    sessionId: null, activeDeviceKey: "",
    capabilitiesReceived: false, capabilitiesTimedOut: false, capabilities: defaultCapabilities(),
    apps: [], icons: {}, activeApps: [], desiredApps: [], topology: [],
    audioEnabled: true, muteHost: true, audioMode: "shared_apps_only",
    displayScheme: "physical_screen", badges: {}, watchOnly: false,
    hostScreenLocked: false, hostLoginWindow: false, hostLockUsername: "",
    supportsDesktopUnlock: false, canDesktopUnlock: false,
    privacyMode: "off", privacyPreset: "preset-1", privacySupported: true,
    hostSystemMuted: false, hostRestoreAudioOnExit: true, lockOnExit: false,
    transportLabel: "", peerFingerprint: "",
    dismissed1xHintKey: "",
    settingsOpen: false, lastError: "", bannerError: "", bannerKind: "error", bannerAction: null
  };

  var pickerGen = 0;
  var refreshSeq = 0;
  var refreshInFlight = false;
  var focusingApps = {};
  var openingApps = {};
  var openingTimers = {};
  var keepPickerOpenForMultiApp = false;
  var awaitingAppsTimer = null;
  var previousFocusEl = null;
  var lastWireCtx = null;

  function renderIfAvailable(ctx) {
    if (ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") {
      ns._pickerRender.renderPicker(ctx);
    }
  }

  function syncExternalBadges(ctx) {
    if (ns._pickerRender && typeof ns._pickerRender.syncExternalWindowModeBadges === "function") {
      ns._pickerRender.syncExternalWindowModeBadges(ctx);
    }
  }

  function isSafePngBase64(raw) {
    return typeof raw === "string" && raw.length > 0 && BASE64_SAFE_RE.test(raw);
  }

  function extractErrorString(raw) {
    if (!raw) return "";
    if (typeof raw === "string") return raw.trim();
    if (typeof raw === "object") {
      var ui = raw.uiError || raw.ui_error || raw;
      if (typeof ui.message === "string" && ui.message.trim()) return ui.message.trim();
      if (typeof ui.title === "string" && ui.title.trim()) return ui.title.trim();
      if (typeof raw.message === "string" && raw.message.trim()) return raw.message.trim();
    }
    var s = String(raw || "").trim();
    return s && s !== "[object Object]" ? s : "";
  }

  function localizeWindowModeError(raw) {
    var msg = extractErrorString(raw);
    if (!msg) return "操作失败，请稍后重试";
    var lower = msg.toLowerCase();
    if (
      lower.indexOf("virtual display") !== -1 &&
      (lower.indexOf("fail") !== -1 || lower.indexOf("unavailable") !== -1 ||
        lower.indexOf("unsupported") !== -1 || lower.indexOf("error") !== -1 ||
        lower.indexOf("cannot") !== -1)
    ) {
      return "被控端暂不支持或未能创建隔离虚拟屏，已回退为物理屏直采";
    }
    for (var i = 0; i < ERROR_MAPPINGS.length; i += 1) {
      var keys = ERROR_MAPPINGS[i][0];
      for (var j = 0; j < keys.length; j += 1) {
        if (lower.indexOf(keys[j]) !== -1) return ERROR_MAPPINGS[i][1];
      }
    }
    return msg;
  }

  function normalizeDeviceKey(raw) {
    var s = String(raw || "").trim();
    if (!s) return "";
    var digits = s.replace(/[\s-]+/g, "");
    if (/^[1-9]\d{8}$/.test(digits)) return digits;
    return s.toLowerCase();
  }

  function sameDeviceKey(a, b) {
    var na = normalizeDeviceKey(a);
    var nb = normalizeDeviceKey(b);
    return Boolean(na && nb && na === nb);
  }

  function computeDeviceKey(ctx, device) {
    var active = ctx && ctx.state && ctx.state.activeSession;
    if (
      active &&
      active.active &&
      active.deviceKey &&
      (!device || ns.hasActiveSessionForDevice(ctx, device))
    ) {
      return normalizeDeviceKey(active.deviceKey);
    }
    if (device) {
      var lanId =
        device.isLan && String(device.id || "").indexOf("lan:") === 0 ? device.id : "";
      var cand = device.deviceKey || lanId || device.deviceId || device.addr || device.id || "";
      var norm = normalizeDeviceKey(cand);
      if (norm) return norm;
    }
    if (active && active.active) {
      return normalizeDeviceKey(active.deviceKey || active.target || "");
    }
    return "";
  }

  function synthesizeDeviceFromActiveSession(ctx) {
    var active = ctx && ctx.state && ctx.state.activeSession;
    if (!active || !active.active) return null;
    var key = active.deviceKey || active.target || "";
    var mine = key ? ns.findMyDeviceById(ctx, key) : null;
    if (mine) return mine;
    return {
      id: key || "active-session",
      deviceKey: active.deviceKey || "",
      deviceId: ns.parseDeviceIdInput(key) || "",
      addr: active.target || key || "",
      name: active.deviceName || active.target || "远端设备",
      online: true,
      isMine: false,
      isLan: !ns.parseDeviceIdInput(key) && Boolean(active.target),
      isLocal: false,
      allowRemoteControl: true
    };
  }

  function currentDeviceForPicker(ctx) {
    if (pickerState.targetDevice) {
      if (pickerState.targetDevice.isMine && pickerState.targetDevice.id) {
        var latest = ns.findMyDeviceById(ctx, pickerState.targetDevice.id);
        if (latest) return latest;
      }
      return pickerState.targetDevice;
    }
    return ns.findDevice(ctx, ctx.state.deviceId);
  }

  function hasReadyConnection(ctx, device) {
    var active = ctx && ctx.state && ctx.state.activeSession;
    return Boolean(
      active &&
        active.active &&
        active.connected &&
        (!device || ns.hasActiveSessionForDevice(ctx, device))
    );
  }

  function clearAwaitingAppsTimer() {
    if (awaitingAppsTimer !== null) {
      window.clearTimeout(awaitingAppsTimer);
      awaitingAppsTimer = null;
    }
  }

  function clearAppOpening(appId) {
    if (!appId) return;
    if (openingTimers[appId] !== undefined) {
      window.clearTimeout(openingTimers[appId]);
      delete openingTimers[appId];
    }
    delete openingApps[appId];
  }

  function clearAllOpeningApps() {
    Object.keys(openingTimers).forEach(function (id) {
      window.clearTimeout(openingTimers[id]);
    });
    openingTimers = {};
    openingApps = {};
    keepPickerOpenForMultiApp = false;
  }

  function isAppOpening(appId) {
    return Boolean(appId && openingApps[appId] && pickerState.activeApps.indexOf(appId) === -1);
  }

  function isAppOpen(appId) {
    return (
      pickerState.activeApps.indexOf(appId) !== -1 ||
      pickerState.desiredApps.indexOf(appId) !== -1
    );
  }

  function findAppById(appId) {
    if (!appId) return null;
    for (var i = 0; i < pickerState.apps.length; i += 1) {
      if (pickerState.apps[i] && pickerState.apps[i].app_id === appId) {
        return pickerState.apps[i];
      }
    }
    return null;
  }

  function showBannerMessage(ctx, msg, opts) {
    var text = String(msg || "").trim();
    if (!text) return;
    var options = opts || {};
    pickerState.bannerError = text;
    pickerState.bannerKind = options.kind === "notice" ? "notice" : "error";
    pickerState.bannerAction = options.action || null;
    if (!options.silentToast) {
      ns.toast(ctx, text);
    }
    if (
      pickerState.open &&
      ns._pickerRender &&
      typeof ns._pickerRender.renderBannerErrorSlot === "function"
    ) {
      ns._pickerRender.renderBannerErrorSlot(ctx);
    }
  }

  function clearBannerFields() {
    pickerState.bannerError = "";
    pickerState.bannerKind = "error";
    pickerState.bannerAction = null;
  }

  function clearBannerError(ctx) {
    if (!pickerState.bannerError && !pickerState.bannerAction) return;
    clearBannerFields();
    if (pickerState.open && ns._pickerRender && typeof ns._pickerRender.renderBannerErrorSlot === "function") {
      ns._pickerRender.renderBannerErrorSlot(ctx);
    }
  }

  function isReadOnly(ctx) {
    return Boolean(
      pickerState.watchOnly || (ctx && ctx.state && ctx.state.activeSession && ctx.state.activeSession.watchOnly)
    );
  }

  function bumpPickerEpoch() {
    pickerGen += 1;
    refreshSeq += 1;
    refreshInFlight = false;
    focusingApps = {};
    clearAwaitingAppsTimer();
    clearAllOpeningApps();
    return pickerGen;
  }

  function markAppOpening(ctx, appId) {
    if (!appId) return;
    if (Object.keys(openingApps).length > 0 || pickerState.activeApps.length > 0) {
      keepPickerOpenForMultiApp = true;
    }
    var gen = pickerGen;
    clearAppOpening(appId);
    openingApps[appId] = Date.now();
    openingTimers[appId] = window.setTimeout(function () {
      if (gen !== pickerGen) return;
      clearAppOpening(appId);
      var app = findAppById(appId);
      var label = (app && app.name) || appId || "应用";
      showBannerMessage(ctx, "打开「" + label + "」超时，请检查对端屏幕或重试", {
        kind: "notice"
      });
      if (pickerState.open) {
        renderIfAvailable(ctx);
      }
    }, OPENING_TIMEOUT_MS);
    if (pickerState.open) renderIfAvailable(ctx);
  }

  function syncPickerOpenToBackend(ctx, open) {
    if (
      ctx &&
      ctx.IS_TAURI &&
      ctx.Bridge &&
      typeof ctx.Bridge.windowModeSetPickerOpen === "function"
    ) {
      ctx.Bridge.windowModeSetPickerOpen(Boolean(open)).catch(function () {});
    }
  }

  function restorePreviousFocus() {
    var target = previousFocusEl;
    previousFocusEl = null;
    if (
      target &&
      typeof target.focus === "function" &&
      document.contains(target) &&
      !target.disabled
    ) {
      try {
        target.focus();
      } catch (err) {
        /* ignore */
      }
    }
  }

  function closePicker(ctx, opts) {
    var options = opts || {};
    bumpPickerEpoch();
    pickerState.open = false;
    pickerState.connecting = false;
    pickerState.loading = false;
    pickerState.settingsOpen = false;
    if (ns._pickerSecurity) ns._pickerSecurity.resetOnClose();
    clearBannerFields();
    pickerState.icons = {};
    renderIfAvailable(ctx);
    restorePreviousFocus();
    if (!options.skipBackendSync) syncPickerOpenToBackend(ctx, false);
    syncExternalBadges(ctx);
  }

  function closeAppWindowPicker(ctx, opts) {
    pickerState.targetDeviceId = null;
    pickerState.targetDeviceKey = "";
    pickerState.targetDevice = null;
    if (pickerState.open) {
      closePicker(ctx, opts);
      return;
    }
    syncExternalBadges(ctx);
  }

  function clearSessionSnapshotFields() {
    pickerState.capabilitiesReceived = false;
    pickerState.capabilitiesTimedOut = false;
    pickerState.capabilities = defaultCapabilities();
    pickerState.apps = [];
    pickerState.icons = {};
    pickerState.activeApps = [];
    pickerState.desiredApps = [];
    pickerState.topology = [];
    pickerState.badges = {};
    pickerState.watchOnly = false;
    pickerState.sessionId = null;
    pickerState.activeDeviceKey = "";
    pickerState.dismissed1xHintKey = "";
    if (ns._pickerSecurity) ns._pickerSecurity.clearFields(pickerState);
  }

  function currentHintKey(st) {
    var s = st || pickerState;
    return s.sessionId != null ? "sid:" + s.sessionId : "dev:" + (s.targetDeviceKey || "preview");
  }

  function dismiss1xHiDpiHint(ctx) {
    pickerState.dismissed1xHintKey = currentHintKey(pickerState);
    if (pickerState.open) renderIfAvailable(ctx);
  }

  function resetAppWindowPicker(ctx, opts) {
    var options = opts || {};
    var wasOpen = pickerState.open;
    bumpPickerEpoch();
    pickerState.open = false;
    pickerState.loading = false;
    pickerState.connecting = false;
    pickerState.query = "";
    pickerState.targetDeviceId = null;
    pickerState.targetDeviceKey = "";
    pickerState.targetDevice = null;
    pickerState.settingsOpen = false;
    clearSessionSnapshotFields();
    pickerState.lastError = "";
    clearBannerFields();
    renderIfAvailable(ctx);
    if (wasOpen) {
      restorePreviousFocus();
      if (!options.skipBackendSync) syncPickerOpenToBackend(ctx, false);
    }
    syncExternalBadges(ctx);
  }

  function pickBool(obj, snakeKey, camelKey) {
    return Boolean(obj[snakeKey] !== undefined ? obj[snakeKey] : obj[camelKey]);
  }

  function eventMeta(obj) {
    if (!obj || typeof obj !== "object" || Array.isArray(obj)) return { dk: "", sid: null };
    return {
      dk: obj.deviceKey !== undefined ? obj.deviceKey : obj.device_key || "",
      sid: obj.sessionId !== undefined ? obj.sessionId : obj.session_id != null ? obj.session_id : null
    };
  }

  function normalizeCaps(raw) {
    var c = raw && typeof raw === "object" ? raw : {};
    return {
      supports_window_mode: pickBool(c, "supports_window_mode", "supportsWindowMode"),
      max_window_streams: Number(c.max_window_streams !== undefined ? c.max_window_streams : c.maxWindowStreams || 0),
      supports_unicode_text_input: pickBool(c, "supports_unicode_text_input", "supportsUnicodeTextInput"),
      supports_app_audio: pickBool(c, "supports_app_audio", "supportsAppAudio"),
      supports_window_notifications: pickBool(c, "supports_window_notifications", "supportsWindowNotifications"),
      supports_window_file_drop: pickBool(c, "supports_window_file_drop", "supportsWindowFileDrop")
    };
  }

  function matchesEventScope(ctx, evDeviceKey, evSessionId) {
    var active = ctx && ctx.state && ctx.state.activeSession;
    if (pickerState.open) {
      var ready = hasReadyConnection(ctx, currentDeviceForPicker(ctx));
      if (pickerState.connecting && !ready) return false;
      if (evDeviceKey && pickerState.targetDeviceKey) {
        var matchesTarget = sameDeviceKey(evDeviceKey, pickerState.targetDeviceKey);
        var matchesActive = Boolean(
          ready && active && active.deviceKey && sameDeviceKey(evDeviceKey, active.deviceKey)
        );
        if (!matchesTarget && !matchesActive) {
          return false;
        }
      }
      if (evSessionId != null && pickerState.sessionId != null && Number(evSessionId) < Number(pickerState.sessionId)) {
        return false;
      }
      return true;
    }
    if (evDeviceKey && active && active.active) {
      var activeKey = active.deviceKey || active.target || "";
      if (activeKey && !sameDeviceKey(evDeviceKey, activeKey)) return false;
    }
    return true;
  }

  function applySnapshot(snap) {
    var result = { openedPendingApp: false, openedAppIds: [] };
    if (!snap || typeof snap !== "object") return result;

    var snapSid = snap.sessionId !== undefined ? snap.sessionId : snap.session_id;
    if (snapSid != null && snapSid !== "") {
      pickerState.sessionId = Number(snapSid);
    }
    var snapDevKey = snap.deviceKey !== undefined ? snap.deviceKey : snap.device_key;
    if (typeof snapDevKey === "string" && snapDevKey.trim()) {
      pickerState.activeDeviceKey = normalizeDeviceKey(snapDevKey);
    }

    if (typeof snap.capabilitiesReceived === "boolean") {
      pickerState.capabilitiesReceived = snap.capabilitiesReceived;
    } else if (typeof snap.capabilities_received === "boolean") {
      pickerState.capabilitiesReceived = snap.capabilities_received;
    }
    if (pickerState.capabilitiesReceived) {
      pickerState.capabilitiesTimedOut = false;
    }
    if (snap.capabilities) pickerState.capabilities = normalizeCaps(snap.capabilities);
    if (Array.isArray(snap.apps)) {
      pickerState.apps = snap.apps;
      if (pickerState.apps.length > 0) {
        pickerState.capabilitiesTimedOut = false;
      }
    }

    // 增量 state 推送省略 icons；仅当包含非空 icons 映射且选择器处于打开态时才合并，绝不以 {} 覆写已有图标缓存。
    if (pickerState.open && snap.icons && typeof snap.icons === "object") {
      var iconKeys = Object.keys(snap.icons);
      if (iconKeys.length > 0) {
        iconKeys.forEach(function (k) {
          if (isSafePngBase64(snap.icons[k])) {
            pickerState.icons[k] = snap.icons[k];
          }
        });
      }
    }

    if (Array.isArray(snap.activeApps)) {
      pickerState.activeApps = snap.activeApps;
      pickerState.activeApps.forEach(function (id) {
        if (openingApps[id]) {
          result.openedPendingApp = true;
          result.openedAppIds.push(id);
        }
        clearAppOpening(id);
      });
    }
    if (Array.isArray(snap.desiredApps)) pickerState.desiredApps = snap.desiredApps;
    if (Array.isArray(snap.topology)) pickerState.topology = snap.topology;
    if (typeof snap.audioEnabled === "boolean") pickerState.audioEnabled = snap.audioEnabled;
    if (typeof snap.muteHost === "boolean") pickerState.muteHost = snap.muteHost;
    if (typeof snap.audioMode === "string" && snap.audioMode) {
      pickerState.audioMode = snap.audioMode;
    }
    if (typeof snap.displayScheme === "string" && snap.displayScheme) {
      pickerState.displayScheme = snap.displayScheme;
    }
    if (snap.badges && typeof snap.badges === "object") {
      var nextBadges = {};
      Object.keys(snap.badges).forEach(function (k) {
        nextBadges[k] = snap.badges[k];
      });
      pickerState.badges = nextBadges;
    }
    if (typeof snap.watchOnly === "boolean") pickerState.watchOnly = snap.watchOnly;
    var secDelta = ns._pickerSecurity ? ns._pickerSecurity.applySnapshot(pickerState, snap) : null;
    result.justUnlocked = Boolean(secDelta && secDelta.justUnlocked);
    if (pickerState.open && secDelta && secDelta.justLocked && ns._pickerSecurity) {
      ns._pickerSecurity.loadConfig(lastWireCtx);
    }

    if (
      pickerState.apps.length > 0 ||
      (pickerState.capabilitiesReceived && !pickerState.capabilities.supports_window_mode)
    ) {
      clearAwaitingAppsTimer();
      pickerState.loading = false;
    }
    return result;
  }

  function maybeAutoCloseAfterOpen(ctx, snapResult) {
    if (!snapResult || !snapResult.openedPendingApp || !pickerState.open) return false;
    var remainingOpening = Object.keys(openingApps).length;
    if (remainingOpening === 0 && !keepPickerOpenForMultiApp) {
      closePicker(ctx);
      return true;
    }
    if (snapResult.openedAppIds && snapResult.openedAppIds.length > 0) {
      var lastId = snapResult.openedAppIds[snapResult.openedAppIds.length - 1];
      var app = findAppById(lastId);
      ns.toast(ctx, "已打开「" + ((app && app.name) || lastId) + "」独立窗口");
    }
    return false;
  }

  function refreshStateAndApps(ctx) {
    if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeGetState !== "function") {
      pickerState.loading = false;
      renderIfAvailable(ctx);
      return;
    }
    if (refreshInFlight) return;
    var gen = pickerGen;
    refreshSeq += 1;
    var seq = refreshSeq;
    refreshInFlight = true;
    clearAwaitingAppsTimer();
    pickerState.loading = true;
    pickerState.capabilitiesTimedOut = false;
    pickerState.lastError = "";
    clearBannerError(ctx);
    renderIfAvailable(ctx);

    ctx.Bridge.windowModeGetState()
      .then(function (snap) {
        if (gen !== pickerGen || seq !== refreshSeq) return;
        applySnapshot(snap);
        syncExternalBadges(ctx);
        if (
          typeof ctx.Bridge.windowModeListApps === "function" &&
          !(pickerState.capabilitiesReceived && !pickerState.capabilities.supports_window_mode)
        ) {
          return ctx.Bridge.windowModeListApps().catch(function () {});
        }
      })
      .catch(function (err) {
        if (gen !== pickerGen || seq !== refreshSeq) return;
        pickerState.lastError = localizeWindowModeError(err || "获取应用列表失败");
        pickerState.loading = false;
      })
      .then(function () {
        if (seq === refreshSeq) {
          refreshInFlight = false;
        }
        if (gen !== pickerGen || seq !== refreshSeq) return;
        if (
          pickerState.lastError ||
          pickerState.apps.length > 0 ||
          (pickerState.capabilitiesReceived && !pickerState.capabilities.supports_window_mode)
        ) {
          pickerState.loading = false;
          renderIfAvailable(ctx);
          return;
        }
        clearAwaitingAppsTimer();
        awaitingAppsTimer = window.setTimeout(function () {
          if (gen !== pickerGen || seq !== refreshSeq) return;
          awaitingAppsTimer = null;
          pickerState.loading = false;
          var dev = currentDeviceForPicker(ctx);
          if (
            hasReadyConnection(ctx, dev) &&
            !pickerState.capabilitiesReceived &&
            pickerState.apps.length === 0
          ) {
            pickerState.capabilitiesTimedOut = true;
          }
          if (pickerState.open) renderIfAvailable(ctx);
        }, CAPABILITIES_TIMEOUT_MS);
        renderIfAvailable(ctx);
      });
  }

  function beginHeadlessConnect(ctx, device, gen) {
    clearAwaitingAppsTimer();
    clearAllOpeningApps();
    clearSessionSnapshotFields();
    pickerState.connecting = true;
    pickerState.loading = true;
    pickerState.lastError = "";
    renderIfAvailable(ctx);
    ns.openSession(ctx, false, device, { headless: true, openToolKind: "app-windows", pickerGen: gen });
  }

  function handleRetryConnect(ctx) {
    var device = currentDeviceForPicker(ctx);
    if (!device) {
      ns.toast(ctx, "请先选择在线设备后再重试连接");
      return;
    }
    if (!ctx.IS_TAURI) {
      renderIfAvailable(ctx);
      return;
    }
    if (hasReadyConnection(ctx, device)) {
      pickerState.connecting = false;
      pickerState.lastError = "";
      refreshStateAndApps(ctx);
      return;
    }
    var gen = bumpPickerEpoch();
    clearBannerFields();
    syncPickerOpenToBackend(ctx, true);
    beginHeadlessConnect(ctx, device, gen);
  }

  function handleRefreshClick(ctx) {
    var device = currentDeviceForPicker(ctx);
    if (ctx.IS_TAURI && !hasReadyConnection(ctx, device)) {
      handleRetryConnect(ctx);
      return;
    }
    refreshStateAndApps(ctx);
  }

  function handleEnterFullDesktop(ctx, targetDevice) {
    var device = targetDevice || currentDeviceForPicker(ctx);
    // 先仅隐藏前端模态壳，绝不在 openSession({ headless: false }) 升级完成前调用 windowModeSetPickerOpen(false)。
    closePicker(ctx, { skipBackendSync: true });
    var settled = false;
    var finalize = function () {
      if (settled) return;
      if (pickerState.open) {
        settled = true;
        return;
      }
      if (ctx.runtime.activeModal) return;
      settled = true;
      syncPickerOpenToBackend(ctx, false);
    };
    Promise.resolve(
      ns.openSession(ctx, false, device, { headless: false, onFlowSettled: finalize })
    ).then(finalize, finalize);
  }

  function handleRestartApp(ctx) {
    if (ctx.IS_TAURI && ctx.Bridge && typeof ctx.Bridge.restartAppForUpdate === "function") {
      ctx.Bridge.restartAppForUpdate().catch(function (err) {
        showBannerMessage(ctx, "重启失败，请手动重启 RabbitControl：" + localizeWindowModeError(err));
      });
      return;
    }
    ns.toast(ctx, "请手动重启 RabbitControl 以完成更新");
  }

  function syncAudioConfig(ctx, enabled, muteHost, errPrefix) {
    if (pickerState.connecting) return;
    if (muteHost && isReadOnly(ctx)) {
      ns.toast(ctx, "观看模式为只读，无法静音远端应用");
      renderIfAvailable(ctx);
      return;
    }
    if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeSetAudio !== "function") {
      pickerState.audioEnabled = enabled;
      pickerState.muteHost = muteHost;
      renderIfAvailable(ctx);
      return;
    }
    var gen = pickerGen;
    ctx.Bridge.windowModeSetAudio(enabled, muteHost, enabled ? "shared_apps_only" : "muted")
      .then(function (snap) {
        if (gen !== pickerGen) return;
        applySnapshot(snap);
        renderIfAvailable(ctx);
      })
      .catch(function (err) {
        if (gen !== pickerGen) return;
        showBannerMessage(ctx, errPrefix + localizeWindowModeError(err));
        renderIfAvailable(ctx);
      });
  }

  function syncDisplayScheme(ctx, scheme, errPrefix) {
    if (pickerState.connecting) return;
    if (isReadOnly(ctx)) {
      ns.toast(ctx, "观看模式为只读，无法切换采集方案");
      renderIfAvailable(ctx);
      return;
    }
    if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeSetDisplayScheme !== "function") {
      pickerState.displayScheme = scheme;
      renderIfAvailable(ctx);
      return;
    }
    var prevScheme = pickerState.displayScheme;
    var gen = pickerGen;
    pickerState.displayScheme = scheme;
    renderIfAvailable(ctx);
    ctx.Bridge.windowModeSetDisplayScheme(scheme, false)
      .then(function (snap) {
        if (gen !== pickerGen) return;
        applySnapshot(snap);
        renderIfAvailable(ctx);
      })
      .catch(function (err) {
        if (gen !== pickerGen) return;
        pickerState.displayScheme = scheme === "virtual_display" ? "physical_screen" : prevScheme || "physical_screen";
        if (scheme === "virtual_display") {
          pickerState.dismissed1xHintKey = currentHintKey(pickerState);
        }
        showBannerMessage(ctx, errPrefix + localizeWindowModeError(err));
        renderIfAvailable(ctx);
      });
  }

  function handleRescueWindows(ctx) {
    if (pickerState.connecting) return;
    if (isReadOnly(ctx)) {
      ns.toast(ctx, "观看模式为只读，无法执行此操作");
      return;
    }
    if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeRescueWindows !== "function") {
      pickerState.displayScheme = "physical_screen";
      ns.toast(ctx, "已请求将所有窗口移回主屏");
      renderIfAvailable(ctx);
      return;
    }
    var gen = pickerGen;
    ctx.Bridge.windowModeRescueWindows()
      .then(function (snap) {
        if (gen !== pickerGen) return;
        applySnapshot(snap);
        ns.toast(ctx, "已将虚拟屏窗口移回被控端主物理屏");
        renderIfAvailable(ctx);
      })
      .catch(function (err) {
        if (gen !== pickerGen) return;
        showBannerMessage(ctx, "移回主屏失败：" + localizeWindowModeError(err));
      });
  }

  function handleCloseAllApps(ctx) {
    if (pickerState.connecting) return;
    if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeCloseAll !== "function") {
      pickerState.activeApps = [];
      pickerState.desiredApps = [];
      pickerState.topology = [];
      syncExternalBadges(ctx);
      closePicker(ctx);
      return;
    }
    var gen = pickerGen;
    clearAllOpeningApps();
    ctx.Bridge.windowModeCloseAll()
      .then(function (snap) {
        if (gen !== pickerGen) return;
        applySnapshot(snap);
        syncExternalBadges(ctx);
        closePicker(ctx);
      })
      .catch(function (err) {
        if (gen !== pickerGen) return;
        showBannerMessage(ctx, "关闭应用窗口失败：" + localizeWindowModeError(err));
      });
  }

  function startOpenApp(ctx, app) {
    if (!app || !app.app_id) return;
    if (isAppOpening(app.app_id)) return;
    if (typeof ctx.Bridge.windowModeOpenApp !== "function") return;
    var gen = pickerGen;
    clearBannerError(ctx);
    markAppOpening(ctx, app.app_id);
    ctx.Bridge.windowModeOpenApp(app.app_id, pickerState.displayScheme)
      .then(function (snap) {
        if (gen !== pickerGen) return;
        var res = applySnapshot(snap);
        syncExternalBadges(ctx);
        ns.toast(ctx, "正在打开「" + (app.name || app.app_id) + "」独立窗口");
        if (maybeAutoCloseAfterOpen(ctx, res)) return;
        renderIfAvailable(ctx);
      })
      .catch(function (err) {
        if (gen !== pickerGen) return;
        clearAppOpening(app.app_id);
        showBannerMessage(ctx, "打开应用窗口失败：" + localizeWindowModeError(err));
        renderIfAvailable(ctx);
      });
  }

  function handleFocusWindowClick(ctx, appId, windowId) {
    if (!appId) return;
    if (focusingApps[appId]) return;
    var app = findAppById(appId);
    var label = (app && app.name) || appId;
    if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeFocusApp !== "function") {
      ns.toast(ctx, "已前置「" + label + "」独立窗口");
      return;
    }
    var gen = pickerGen;
    focusingApps[appId] = true;
    ctx.Bridge.windowModeFocusApp(appId, typeof windowId === "number" ? windowId : null)
      .then(function (focused) {
        delete focusingApps[appId];
        if (gen !== pickerGen) return;
        if (focused) {
          ns.toast(ctx, "已前置「" + label + "」独立窗口");
          return;
        }
        if (windowId == null && app) {
          startOpenApp(ctx, app);
        }
      })
      .catch(function (err) {
        delete focusingApps[appId];
        if (gen !== pickerGen) return;
        showBannerMessage(ctx, "聚焦应用窗口失败：" + localizeWindowModeError(err));
      });
  }

  function handleOpenAppClick(ctx, app) {
    if (!app || !app.app_id || pickerState.connecting) return;
    if (pickerState.watchOnly || (ctx.state.activeSession && ctx.state.activeSession.watchOnly)) {
      ns.toast(ctx, "观看模式为只读，请先切换为完整控制模式");
      return;
    }
    if (!ctx.IS_TAURI) {
      if (!isAppOpen(app.app_id)) {
        pickerState.activeApps = pickerState.activeApps.concat([app.app_id]);
        pickerState.topology = pickerState.topology.concat([{
          window_id: Math.floor(1000 + Math.random() * 9000), app_id: app.app_id,
          title: app.name || app.app_id, kind: "main", state: "normal", is_overlay_preview: false
        }]);
        syncExternalBadges(ctx);
        renderIfAvailable(ctx);
      }
      ns.toast(ctx, "浏览器预览模式：已打开「" + (app.name || app.app_id) + "」独立窗口");
      return;
    }
    if (isAppOpening(app.app_id)) {
      ns.toast(ctx, "正在打开「" + (app.name || app.app_id) + "」，请稍候…");
      return;
    }
    if (isAppOpen(app.app_id) && typeof ctx.Bridge.windowModeFocusApp === "function") {
      handleFocusWindowClick(ctx, app.app_id, null);
      return;
    }
    startOpenApp(ctx, app);
  }

  function handleCloseAppClick(ctx, app) {
    if (!app || !app.app_id) return;
    if (!ctx.IS_TAURI) {
      pickerState.activeApps = pickerState.activeApps.filter(function (id) { return id !== app.app_id; });
      pickerState.desiredApps = pickerState.desiredApps.filter(function (id) { return id !== app.app_id; });
      pickerState.topology = pickerState.topology.filter(function (w) { return w.app_id !== app.app_id; });
      syncExternalBadges(ctx);
      renderIfAvailable(ctx);
      return;
    }
    if (typeof ctx.Bridge.windowModeCloseApp !== "function") return;
    var gen = pickerGen;
    clearAppOpening(app.app_id);
    ctx.Bridge.windowModeCloseApp(app.app_id, false)
      .then(function (snap) {
        if (gen !== pickerGen) return;
        applySnapshot(snap);
        syncExternalBadges(ctx);
        renderIfAvailable(ctx);
      })
      .catch(function (err) {
        if (gen !== pickerGen) return;
        showBannerMessage(ctx, "关闭应用窗口失败：" + localizeWindowModeError(err));
      });
  }

  function openAppWindowPicker(ctx, targetDevice, opts) {
    var options = opts || {};
    var device =
      targetDevice ||
      (options.useActiveSession ? synthesizeDeviceFromActiveSession(ctx) : null) ||
      currentDeviceForPicker(ctx);
    if (!device && ctx.state.activeSession && ctx.state.activeSession.active) {
      device = synthesizeDeviceFromActiveSession(ctx);
    }
    if (device && !ns.guardRemoteControlTarget(ctx, device, "当前为本机设备，请选择其他在线设备")) {
      return;
    }

    if (!ctx.IS_TAURI) {
      if (pickerState.open && !options.forceOpen) {
        closePicker(ctx);
        return;
      }
      if (!pickerState.open && document.activeElement instanceof HTMLElement) {
        previousFocusEl = document.activeElement;
      }
      pickerGen += 1;
      pickerState.open = true;
      pickerState.targetDevice = device || null;
      pickerState.targetDeviceId = device ? device.id || device.deviceId || null : null;
      pickerState.targetDeviceKey = computeDeviceKey(ctx, device);
      pickerState.capabilitiesReceived = true;
      pickerState.capabilitiesTimedOut = false;
      pickerState.capabilities.supports_window_mode = true;
      pickerState.apps = [
        { app_id: "com.apple.Safari", name: "Safari 浏览器", is_running: true, window_count: 2 },
        { app_id: "com.apple.Terminal", name: "终端", is_running: true, window_count: 1 },
        { app_id: "com.apple.Notes", name: "备忘录", is_running: false, window_count: 0 }
      ];
      renderIfAvailable(ctx);
      return;
    }

    if (!device) {
      ns.toast(ctx, "请先选择在线设备或在「远程协助」连接后再打开应用窗口");
      ns.go(ctx, "p2", "assist");
      return;
    }
    if (device.isMine && !device.allowRemoteControl) {
      ns.toast(ctx, "设备「" + device.name + "」未开启允许远程控制，请先在设备端开启");
      return;
    }
    if (!device.online && !ns.hasActiveSessionForDevice(ctx, device)) {
      ns.toast(ctx, "设备「" + device.name + "」当前离线");
      return;
    }

    if (!pickerState.open && document.activeElement instanceof HTMLElement) {
      previousFocusEl = document.activeElement;
    }
    var wasOpen = Boolean(pickerState.open);
    var gen = bumpPickerEpoch();
    var nextDeviceKey = computeDeviceKey(ctx, device);
    var switchingDevice = Boolean(pickerState.targetDeviceKey && nextDeviceKey && !sameDeviceKey(pickerState.targetDeviceKey, nextDeviceKey));
    if (switchingDevice) clearSessionSnapshotFields();

    pickerState.open = true;
    pickerState.targetDevice = device;
    pickerState.targetDeviceId = device.id || device.deviceId || null;
    pickerState.targetDeviceKey = nextDeviceKey;
    pickerState.settingsOpen = false;
    if ((!wasOpen || switchingDevice) && ns._pickerSecurity) ns._pickerSecurity.resetOnClose();
    clearBannerFields();
    syncPickerOpenToBackend(ctx, true);

    if (hasReadyConnection(ctx, device)) {
      pickerState.connecting = false;
      if (ns._pickerSecurity) ns._pickerSecurity.loadConfig(ctx);
      refreshStateAndApps(ctx);
      return;
    }
    beginHeadlessConnect(ctx, device, gen);
  }

  function onAppWindowSessionReady(ctx, expectedGen) {
    if (!pickerState.open) return;
    if (expectedGen != null && expectedGen !== pickerGen) return;
    var device = currentDeviceForPicker(ctx);
    if (!hasReadyConnection(ctx, device)) {
      return;
    }
    pickerState.connecting = false;
    if (ns._pickerSecurity) ns._pickerSecurity.loadConfig(ctx);
    refreshStateAndApps(ctx);
  }

  function onAppWindowSessionFailed(ctx, err, expectedGen) {
    if (!pickerState.open) return;
    if (expectedGen != null && expectedGen !== pickerGen) return;
    refreshInFlight = false;
    clearAwaitingAppsTimer();
    clearAllOpeningApps();
    pickerState.connecting = false;
    pickerState.loading = false;
    pickerState.lastError = "连接目标设备失败：" + localizeWindowModeError(err || "请稍后重试");
    renderIfAvailable(ctx);
  }

  function onAppWindowSessionCancelled(ctx, expectedGen) {
    if (!pickerState.open || !pickerState.connecting) return;
    if (expectedGen != null && expectedGen !== pickerGen) return;
    closePicker(ctx);
  }

  function handleAppWindowSessionState(ctx, raw) {
    var s = raw && typeof raw === "object" ? raw : {};
    if (!s.active) {
      if (pickerState.open && (pickerState.connecting || ctx.runtime.sessionLaunching)) {
        clearSessionSnapshotFields();
        renderIfAvailable(ctx);
        syncExternalBadges(ctx);
        return;
      }
      resetAppWindowPicker(ctx);
      return;
    }
    syncExternalBadges(ctx);
    if (!pickerState.open) return;
    var device = currentDeviceForPicker(ctx);
    if (s.active && s.connected && (!device || ns.hasActiveSessionForDevice(ctx, device))) {
      var unsupported =
        (pickerState.capabilitiesReceived && !pickerState.capabilities.supports_window_mode) ||
        pickerState.capabilitiesTimedOut;
      if (unsupported || refreshInFlight) {
        if (pickerState.connecting) {
          pickerState.connecting = false;
          renderIfAvailable(ctx);
        }
        return;
      }
      if (pickerState.connecting || (pickerState.apps.length === 0 && !pickerState.lastError)) {
        pickerState.connecting = false;
        refreshStateAndApps(ctx);
      }
    }
  }

  function getActiveAppWindowCountForDevice(ctx, device) {
    var count = pickerState.activeApps.length;
    if (count <= 0) return 0;
    if (!device) return count;
    if (!ctx.IS_TAURI) return count;
    if (ns.hasActiveSessionForDevice(ctx, device)) return count;
    var dk = computeDeviceKey(ctx, device);
    if (pickerState.activeDeviceKey && dk && sameDeviceKey(pickerState.activeDeviceKey, dk)) {
      return count;
    }
    return 0;
  }

  function wireAppWindowPicker(ctx) {
    lastWireCtx = ctx;
    if (ns._pickerRender && typeof ns._pickerRender.ensureContainerListeners === "function") {
      ns._pickerRender.ensureContainerListeners(ctx);
    }
    if (ns._pickerSecurity) ns._pickerSecurity.wireEvents(ctx);
    var Bridge = ctx.Bridge;
    if (!ctx.IS_TAURI || !Bridge) return;

    if (typeof Bridge.onWindowModeState === "function") {
      Bridge.onWindowModeState(function (snap) {
        if (!snap || typeof snap !== "object") return;
        var meta = eventMeta(snap);
        if (!matchesEventScope(ctx, meta.dk, meta.sid)) return;
        var res = applySnapshot(snap);
        syncExternalBadges(ctx);
        if (maybeAutoCloseAfterOpen(ctx, res)) return;
        if (res.justUnlocked && pickerState.open && pickerState.apps.length === 0) {
          refreshStateAndApps(ctx);
        }
        if (pickerState.open) renderIfAvailable(ctx);
      });
    }

    if (typeof Bridge.onWindowModeAppIcons === "function") {
      Bridge.onWindowModeAppIcons(function (payload) {
        if (!pickerState.open) return;
        var list = Array.isArray(payload) ? payload : payload && Array.isArray(payload.icons) ? payload.icons : null;
        if (!list || list.length === 0) return;
        var meta = eventMeta(payload);
        if (!matchesEventScope(ctx, meta.dk, meta.sid)) return;
        var updatedIds = [];
        list.forEach(function (icon) {
          if (icon && icon.app_id && isSafePngBase64(icon.png_base64)) {
            pickerState.icons[icon.app_id] = icon.png_base64;
            updatedIds.push(icon.app_id);
          }
        });
        if (updatedIds.length > 0 && ns._pickerRender && typeof ns._pickerRender.patchAppIconsInPlace === "function") {
          ns._pickerRender.patchAppIconsInPlace(updatedIds);
        }
      });
    }

    if (typeof Bridge.onWindowModeOpenResult === "function") {
      Bridge.onWindowModeOpenResult(function (res) {
        if (!res || typeof res !== "object") return;
        var meta = eventMeta(res);
        if (!matchesEventScope(ctx, meta.dk, meta.sid)) return;
        var appId = res.appId || res.app_id || "";
        var app = findAppById(appId);
        var label = (app && app.name) || appId || "应用";
        var hasWindows = Boolean(res.ok && Array.isArray(res.windows) && res.windows.length > 0);
        if (appId && !hasWindows) clearAppOpening(appId);
        if (!res.ok) {
          showBannerMessage(ctx, "打开「" + label + "」失败：" + localizeWindowModeError(res.error || "远端返回失败"));
        } else if (!hasWindows) {
          showBannerMessage(ctx, "「" + label + "」当前没有可显示的窗口（可能仅在菜单栏运行或未新建窗口）", {
            kind: "notice",
            action: { label: "进入完整桌面查看", kind: "desktop" }
          });
        }
        if (pickerState.open) renderIfAvailable(ctx);
      });
    }

    if (typeof Bridge.onWindowModeError === "function") {
      Bridge.onWindowModeError(function (err) {
        if (!err || typeof err !== "object" || !err.message) return;
        var meta = eventMeta(err);
        if (!matchesEventScope(ctx, meta.dk, meta.sid)) return;
        var restartReq = Boolean(err.restartRequired || err.restart_required);
        var vdFallback = Boolean(err.virtualDisplayFallback || err.virtual_display_fallback);
        var localized = localizeWindowModeError(err.message);
        if (vdFallback) {
          if (pickerState.sessionId == null && meta.sid != null) {
            pickerState.sessionId = Number(meta.sid);
          }
          pickerState.displayScheme = "physical_screen";
          pickerState.dismissed1xHintKey = currentHintKey(pickerState);
          if (localized.indexOf("已回退") === -1) {
            localized = "隔离虚拟屏创建失败（" + localized + "），已回退为物理屏直采";
          }
        }
        showBannerMessage(ctx, localized, {
          kind: vdFallback ? "notice" : "error",
          action: restartReq ? { label: "立即重启", kind: "restart" } : null
        });
        if (vdFallback && pickerState.open) renderIfAvailable(ctx);
      });
    }

    if (typeof Bridge.onWindowModePickerForceClose === "function") {
      Bridge.onWindowModePickerForceClose(function () {
        if (pickerState.open) {
          closePicker(ctx, { skipBackendSync: true });
        }
      });
    }

    if (typeof Bridge.onWindowModeOpenPickerRequest === "function") {
      Bridge.onWindowModeOpenPickerRequest(function () {
        openAppWindowPicker(ctx, null, { useActiveSession: true, forceOpen: true });
      });
    }
  }

  ns._picker = {
    state: pickerState,
    isSafePngBase64: isSafePngBase64,
    isAppOpen: isAppOpen,
    isAppOpening: isAppOpening,
    isReadOnly: isReadOnly,
    isRefreshInFlight: function () { return refreshInFlight; },
    findAppById: findAppById,
    currentDeviceForPicker: currentDeviceForPicker,
    hasReadyConnection: hasReadyConnection,
    closePicker: closePicker,
    clearBannerError: clearBannerError,
    handleRefreshClick: handleRefreshClick,
    handleRetryConnect: handleRetryConnect,
    handleEnterFullDesktop: handleEnterFullDesktop,
    handleRestartApp: handleRestartApp,
    handleRescueWindows: handleRescueWindows,
    handleCloseAllApps: handleCloseAllApps,
    handleOpenAppClick: handleOpenAppClick,
    handleFocusWindowClick: handleFocusWindowClick,
    handleCloseAppClick: handleCloseAppClick,
    syncAudioConfig: syncAudioConfig,
    syncDisplayScheme: syncDisplayScheme,
    currentHintKey: currentHintKey,
    dismiss1xHiDpiHint: dismiss1xHiDpiHint,
    getActiveAppWindowCountForDevice: getActiveAppWindowCountForDevice
  };

  ns.getAppWindowPickerGen = function () { return pickerGen; };
  ns.isAppWindowPickerOpen = function (expectedGen) {
    return Boolean(pickerState.open && (expectedGen == null || pickerGen === expectedGen));
  };
  ns.getActiveAppWindowCountForDevice = getActiveAppWindowCountForDevice;
  ns.openAppWindowPicker = openAppWindowPicker;
  ns.closeAppWindowPicker = closeAppWindowPicker;
  ns.resetAppWindowPicker = resetAppWindowPicker;
  ns.onAppWindowSessionReady = onAppWindowSessionReady;
  ns.onAppWindowSessionFailed = onAppWindowSessionFailed;
  ns.onAppWindowSessionCancelled = onAppWindowSessionCancelled;
  ns.handleAppWindowSessionState = handleAppWindowSessionState;
  ns.wireAppWindowPicker = wireAppWindowPicker;
})();
