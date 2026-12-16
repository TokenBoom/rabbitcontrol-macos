/* app-window-picker.js —— 单应用无缝窗口选择器状态机、防竞态代次守卫与事件接线（纯 DOM 渲染见 app-window-picker-render.js） */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});
  var OPENING_TIMEOUT_MS = 8000;
  var CAPABILITIES_TIMEOUT_MS = 3000;

  function multi() {
    return ns._pickerMulti;
  }

  function defaultCapabilities() {
    return multi().defaultCapabilities();
  }

  var pickerState = {
    open: false, loading: false, connecting: false, query: "",
    targetDeviceId: null, targetDeviceKey: "", targetDevice: null,
    sessionId: null, activeDeviceKey: "",
    capabilitiesReceived: false, capabilitiesTimedOut: false, capabilities: defaultCapabilities(),
    apps: [], icons: {}, activeApps: [], desiredApps: [], topology: [],
    audioEnabled: true, muteHost: true, audioMode: "shared_apps_only",
    displayScheme: "physical_screen", displaySchemeAuto: false, displaySchemeRev: 0,
    confirmedDisplayScheme: "physical_screen", confirmedDisplaySchemeAuto: false,
    badges: {}, watchOnly: false,
    hostScreenLocked: false, hostLoginWindow: false, hostLockUsername: "",
    supportsDesktopUnlock: false, canDesktopUnlock: false,
    privacyMode: "off", privacyPreset: "preset-1", privacySupported: true,
    hostSystemMuted: false, hostRestoreAudioOnExit: true, lockOnExit: false,
    transportLabel: "", peerFingerprint: "",
    hostDisplayHidpi: null,
    dismissed1xHintKey: "",
    settingsOpen: false, lastError: "", bannerError: "", bannerKind: "error", bannerTag: "", bannerAction: null
  };

  var pickerGen = 0;
  var refreshSeq = 0;
  var displaySchemeSyncSeq = 0;
  var refreshInFlight = false;
  var focusingApps = {};
  var openingApps = {};
  var openingTimers = {};
  var keepPickerOpenForMultiApp = false;
  var awaitingAppsTimer = null;
  var previousFocusEl = null;
  var lastWireCtx = null;

  function renderIfAvailable(ctx) {
    if (ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") ns._pickerRender.renderPicker(ctx);
  }
  function syncExternalBadges(ctx) {
    if (ns._pickerRender && typeof ns._pickerRender.syncExternalWindowModeBadges === "function") ns._pickerRender.syncExternalWindowModeBadges(ctx);
  }
  function isSafePngBase64(raw) { return multi().isSafePngBase64(raw); }
  function localizeWindowModeError(raw) { return multi().localizeWindowModeError(raw); }
  function normalizeDeviceKey(raw) { return multi().normalizeDeviceKey(raw); }
  function sameDeviceKey(a, b) { return multi().sameDeviceKey(a, b); }
  function computeDeviceKey(ctx, device) { return multi().computeDeviceKeyForPicker(ctx, pickerState, device); }
  function findSessionForPicker(ctx, device) { return multi().findSessionForPicker(ctx, pickerState, device || currentDeviceForPicker(ctx)); }
  function resolveCurrentPickerSid(ctx, device) { return multi().resolvePickerSessionId(ctx, pickerState, device || currentDeviceForPicker(ctx)); }
  function hasReadyConnection(ctx, device) { return multi().hasReadyConnectionForPicker(ctx, pickerState, device || currentDeviceForPicker(ctx)); }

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

  function clearAwaitingAppsTimer() {
    if (awaitingAppsTimer !== null) { window.clearTimeout(awaitingAppsTimer); awaitingAppsTimer = null; }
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
    pickerState.bannerTag = options.tag ? String(options.tag) : "";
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
    pickerState.bannerTag = "";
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
    return multi().isReadOnlyForPicker(ctx, pickerState, currentDeviceForPicker(ctx));
  }

  function bumpPickerEpoch() {
    pickerGen += 1;
    refreshSeq += 1;
    displaySchemeSyncSeq += 1;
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

  function syncPickerOpenToBackend(ctx, open, explicitSid) {
    if (
      ctx &&
      ctx.IS_TAURI &&
      ctx.Bridge &&
      typeof ctx.Bridge.windowModeSetPickerOpen === "function"
    ) {
      var sid =
        explicitSid !== undefined ? explicitSid : resolveCurrentPickerSid(ctx);
      ctx.Bridge.windowModeSetPickerOpen(Boolean(open), sid || null).catch(function () {});
    }
  }

  function restorePreviousFocus() {
    var target = previousFocusEl;
    previousFocusEl = null;
    if (target && typeof target.focus === "function" && document.contains(target) && !target.disabled) {
      try { target.focus(); } catch (err) { /* ignore */ }
    }
  }

  function closePicker(ctx, opts) {
    var options = opts || {};
    var closingSid = multi().parsePositiveSid(pickerState.sessionId);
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
    if (!options.skipBackendSync) syncPickerOpenToBackend(ctx, false, closingSid);
    syncExternalBadges(ctx);
  }

  function closeAppWindowPicker(ctx, opts) {
    if (pickerState.open) {
      closePicker(ctx, opts);
    }
    clearSessionSnapshotFields();
    pickerState.targetDeviceId = null;
    pickerState.targetDeviceKey = "";
    pickerState.targetDevice = null;
    pickerState.sessionId = null;
    syncExternalBadges(ctx);
  }

  function clearSessionSnapshotFields() {
    multi().resetSnapshotFields(pickerState);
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
    var closingSid = multi().parsePositiveSid(pickerState.sessionId);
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
    if (options.clearAllActiveApps) {
      multi().clearAllActiveApps();
    }
    pickerState.lastError = "";
    clearBannerFields();
    renderIfAvailable(ctx);
    if (wasOpen) {
      restorePreviousFocus();
      if (!options.skipBackendSync) syncPickerOpenToBackend(ctx, false, closingSid);
    }
    syncExternalBadges(ctx);
  }

  function eventMeta(obj) {
    return multi().eventMeta(obj);
  }

  function normalizeCaps(raw) {
    return multi().normalizeCaps(raw);
  }

  function matchesEventScope(ctx, evDeviceKey, evSessionId) {
    return multi().matchesEventScope(
      ctx,
      pickerState,
      currentDeviceForPicker(ctx),
      evDeviceKey,
      evSessionId
    );
  }

  function applySnapshot(snap) {
    var result = { openedPendingApp: false, openedAppIds: [] };
    if (!snap || typeof snap !== "object") return result;

    multi().mergeSnapshotFields(pickerState, snap, function (id) {
      if (openingApps[id]) {
        result.openedPendingApp = true;
        result.openedAppIds.push(id);
      }
      clearAppOpening(id);
    });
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

    var sid = resolveCurrentPickerSid(ctx);
    ctx.Bridge.windowModeGetState(sid)
      .then(function (snap) {
        if (gen !== pickerGen || seq !== refreshSeq) return;
        applySnapshot(snap);
        if (snap && Array.isArray(snap.activeApps)) {
          var meta = eventMeta(snap);
          multi().setActiveAppsForSid(meta.sid != null ? meta.sid : sid, snap.activeApps, meta.dk);
        }
        syncExternalBadges(ctx);
        if (
          typeof ctx.Bridge.windowModeListApps === "function" &&
          !(pickerState.capabilitiesReceived && !pickerState.capabilities.supports_window_mode)
        ) {
          return ctx.Bridge.windowModeListApps(resolveCurrentPickerSid(ctx) || sid).catch(function (err) {
            if (gen !== pickerGen || seq !== refreshSeq) return;
            var rawErr =
              typeof err === "string"
                ? err
                : err && typeof err === "object" && typeof err.message === "string"
                  ? err.message
                  : String(err || "");
            var lowerErr = rawErr.toLowerCase();
            var isNoSession =
              lowerErr.indexOf("no active session") !== -1 ||
              lowerErr.indexOf("session closed") !== -1 ||
              lowerErr.indexOf("not connected") !== -1 ||
              rawErr.indexOf("当前无活动远控会话") !== -1;
            if (!isNoSession) return;
            clearAwaitingAppsTimer();
            pickerState.lastError = localizeWindowModeError(rawErr || "当前无活动远控会话");
            pickerState.loading = false;
            if (typeof ctx.Bridge.listActiveSessions === "function") {
              ctx.Bridge.listActiveSessions()
                .then(function (list) {
                  if (gen !== pickerGen || seq !== refreshSeq) return;
                  if (typeof ns.applyActiveSessionsList === "function") {
                    ns.applyActiveSessionsList(ctx, list);
                  }
                })
                .catch(function () {});
            }
          });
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
    pickerState.sessionId = null;
    syncPickerOpenToBackend(ctx, true, null);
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
    var upgradingSid = multi().parsePositiveSid(pickerState.sessionId);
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
      syncPickerOpenToBackend(ctx, false, upgradingSid);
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
    var sid = resolveCurrentPickerSid(ctx);
    ctx.Bridge.windowModeSetAudio(enabled, muteHost, enabled ? "shared_apps_only" : "muted", sid)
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
    var blocked = multi().isDisplaySchemeSwitchBlocked(
      ctx,
      pickerState,
      scheme,
      hasReadyConnection(ctx, currentDeviceForPicker(ctx))
    );
    if (blocked) {
      if (blocked === "unsupported") ns.toast(ctx, multi().VD_UNAVAILABLE_SHORT_ERROR);
      renderIfAvailable(ctx);
      return;
    }
    if (scheme === pickerState.displayScheme && !pickerState.displaySchemeAuto) return;
    if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeSetDisplayScheme !== "function") {
      pickerState.displayScheme = scheme;
      pickerState.displaySchemeAuto = false;
      pickerState.confirmedDisplayScheme = scheme;
      pickerState.confirmedDisplaySchemeAuto = false;
      renderIfAvailable(ctx);
      return;
    }
    var gen = pickerGen;
    var seq = ++displaySchemeSyncSeq;
    var sid = resolveCurrentPickerSid(ctx);
    pickerState.displayScheme = scheme;
    pickerState.displaySchemeAuto = false;
    renderIfAvailable(ctx);
    ctx.Bridge.windowModeSetDisplayScheme(scheme, false, sid)
      .then(function (snap) {
        if (gen !== pickerGen || seq !== displaySchemeSyncSeq) return;
        applySnapshot(snap);
        renderIfAvailable(ctx);
      })
      .catch(function (err) {
        if (gen !== pickerGen || seq !== displaySchemeSyncSeq) return;
        var localized = localizeWindowModeError(err);
        multi().applyDisplaySchemeRollback(
          pickerState,
          scheme,
          err,
          localized,
          currentHintKey(pickerState)
        );
        showBannerMessage(ctx, errPrefix + localized);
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
      displaySchemeSyncSeq += 1;
      multi().applyDisplaySchemeFallback(pickerState, null, "");
      ns.toast(ctx, "已请求将所有窗口移回主屏");
      renderIfAvailable(ctx);
      return;
    }
    var gen = pickerGen;
    var seq = ++displaySchemeSyncSeq;
    ctx.Bridge.windowModeRescueWindows(resolveCurrentPickerSid(ctx))
      .then(function (snap) {
        if (gen !== pickerGen || seq !== displaySchemeSyncSeq) return;
        applySnapshot(snap);
        ns.toast(ctx, "已将虚拟屏窗口移回被控端主物理屏");
        renderIfAvailable(ctx);
      })
      .catch(function (err) {
        if (gen !== pickerGen || seq !== displaySchemeSyncSeq) return;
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
    var sid = resolveCurrentPickerSid(ctx);
    clearAllOpeningApps();
    ctx.Bridge.windowModeCloseAll(sid)
      .then(function (snap) {
        if (gen !== pickerGen) return;
        applySnapshot(snap);
        if (sid) multi().setActiveAppsForSid(sid, [], pickerState.activeDeviceKey);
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
    var sid = resolveCurrentPickerSid(ctx);
    clearBannerError(ctx);
    markAppOpening(ctx, app.app_id);
    /* 传 null 以 Rust 后端 cache.display_scheme 为单一真源，避免策略 2 自动切换事件在途时被旧前端态覆盖 */
    ctx.Bridge.windowModeOpenApp(app.app_id, null, sid)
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
    var sid = resolveCurrentPickerSid(ctx);
    focusingApps[appId] = true;
    ctx.Bridge.windowModeFocusApp(appId, typeof windowId === "number" ? windowId : null, sid)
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
    if (isReadOnly(ctx)) {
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
    var sid = resolveCurrentPickerSid(ctx);
    clearAppOpening(app.app_id);
    ctx.Bridge.windowModeCloseApp(app.app_id, false, sid)
      .then(function (snap) {
        if (gen !== pickerGen) return;
        applySnapshot(snap);
        if (snap && Array.isArray(snap.activeApps) && sid) {
          multi().setActiveAppsForSid(sid, snap.activeApps, pickerState.activeDeviceKey);
        }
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
    var requestedSid = multi().parsePositiveSid(options.sessionId);
    var requestedSess =
      requestedSid && typeof ns.findActiveSessionById === "function"
        ? ns.findActiveSessionById(ctx, requestedSid)
        : null;
    var device =
      targetDevice ||
      (requestedSess ? multi().synthesizeDeviceFromSession(ctx, requestedSess) : null) ||
      (options.useActiveSession ? multi().synthesizeDeviceFromSession(ctx, null) : null) ||
      ns.findDevice(ctx, ctx.state.deviceId);
    if (!device && ctx.state.activeSession && ctx.state.activeSession.active) {
      device = multi().synthesizeDeviceFromSession(ctx, ctx.state.activeSession);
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
    var existingSess =
      requestedSess ||
      (typeof ns.findActiveSessionForDevice === "function"
        ? ns.findActiveSessionForDevice(ctx, device)
        : null);
    if (!device.online && !(existingSess && existingSess.active)) {
      ns.toast(ctx, "设备「" + device.name + "」当前离线");
      return;
    }

    if (!pickerState.open && document.activeElement instanceof HTMLElement) {
      previousFocusEl = document.activeElement;
    }
    var wasOpen = Boolean(pickerState.open);
    var gen = bumpPickerEpoch();
    var nextSid = requestedSid || (existingSess && existingSess.sessionId > 0 ? existingSess.sessionId : null);
    var nextDeviceKey = multi().computeDeviceKeyForPicker(
      ctx,
      { sessionId: nextSid },
      device
    );
    var switchingSession = Boolean(
      (pickerState.sessionId && nextSid && Number(pickerState.sessionId) !== Number(nextSid)) ||
        (pickerState.sessionId && !nextSid) ||
        (!pickerState.sessionId && nextSid) ||
        (pickerState.targetDeviceKey && nextDeviceKey && !sameDeviceKey(pickerState.targetDeviceKey, nextDeviceKey)) ||
        (pickerState.activeDeviceKey && nextDeviceKey && !sameDeviceKey(pickerState.activeDeviceKey, nextDeviceKey))
    );
    if (switchingSession) {
      clearSessionSnapshotFields();
      pickerState.query = "";
    }

    var awaitingSessionSync = Boolean(
      requestedSid && !existingSess && device && device.id === "session-" + requestedSid
    );
    var ready = Boolean(existingSess && existingSess.active && existingSess.connected);
    var boundSid = ready ? nextSid : awaitingSessionSync ? requestedSid : null;
    pickerState.open = true;
    pickerState.sessionId = boundSid;
    pickerState.targetDevice = device;
    pickerState.targetDeviceId = device.id || device.deviceId || null;
    pickerState.targetDeviceKey = nextDeviceKey;
    pickerState.settingsOpen = false;
    if ((!wasOpen || switchingSession) && ns._pickerSecurity) ns._pickerSecurity.resetOnClose();
    if (options.openStylePanel && ns._pickerSecurity) ns._pickerSecurity.state.pendingOpenStylePanel = true;
    if (options.focusPassword && ns._pickerSecurity) ns._pickerSecurity.state.pendingFocusPassword = true;
    clearBannerFields();
    syncPickerOpenToBackend(ctx, true, boundSid);

    if (awaitingSessionSync) {
      pickerState.connecting = true;
      pickerState.loading = true;
      renderIfAvailable(ctx);
      multi().syncSessionForPlaceholder(
        ctx,
        requestedSid,
        function () { return gen === pickerGen && pickerState.open; },
        function () { resetAppWindowPicker(ctx); }
      );
      return;
    }
    if (ready) {
      pickerState.connecting = false;
      if (ns._pickerSecurity) ns._pickerSecurity.loadConfig(ctx);
      refreshStateAndApps(ctx);
      return;
    }
    beginHeadlessConnect(ctx, device, gen);
  }

  function onAppWindowSessionReady(ctx, expectedGen, openedSid) {
    if (!pickerState.open || (expectedGen != null && expectedGen !== pickerGen)) return;
    var parsedSid = multi().parsePositiveSid(openedSid);
    if (parsedSid) {
      pickerState.sessionId = parsedSid;
      syncPickerOpenToBackend(ctx, true, parsedSid);
    }
    if (!hasReadyConnection(ctx, currentDeviceForPicker(ctx))) {
      if (parsedSid && ctx.IS_TAURI && ctx.Bridge && typeof ctx.Bridge.listActiveSessions === "function") {
        ctx.Bridge.listActiveSessions()
          .then(function (list) {
            if (typeof ns.applyActiveSessionsList === "function") ns.applyActiveSessionsList(ctx, list);
          })
          .catch(function () {});
      }
      return;
    }
    pickerState.connecting = false;
    if (ns._pickerSecurity) ns._pickerSecurity.loadConfig(ctx);
    refreshStateAndApps(ctx);
  }

  function onAppWindowSessionFailed(ctx, err, expectedGen) {
    if (!pickerState.open || (expectedGen != null && expectedGen !== pickerGen)) return;
    refreshInFlight = false;
    clearAwaitingAppsTimer();
    clearAllOpeningApps();
    pickerState.connecting = false;
    pickerState.loading = false;
    pickerState.lastError = "连接目标设备失败：" + localizeWindowModeError(err || "请稍后重试");
    renderIfAvailable(ctx);
  }

  function onAppWindowSessionCancelled(ctx, expectedGen) {
    if (!pickerState.open || !pickerState.connecting || (expectedGen != null && expectedGen !== pickerGen)) return;
    closePicker(ctx);
  }

  function handleAppWindowSessionState(ctx) {
    multi().pruneActiveSessions(ctx);
    multi().hydrateActiveAppsForAllSessions(ctx, function () {
      syncExternalBadges(ctx);
    });
    var allActive = Array.isArray(ctx && ctx.state && ctx.state.activeSessions)
      ? ctx.state.activeSessions
      : [];
    if (!pickerState.open) {
      var boundSid = multi().parsePositiveSid(pickerState.sessionId);
      if (
        allActive.length === 0 ||
        (boundSid && (!ns.findActiveSessionById || !ns.findActiveSessionById(ctx, boundSid)))
      ) {
        clearSessionSnapshotFields();
      }
      syncExternalBadges(ctx);
      return;
    }
    var device = currentDeviceForPicker(ctx);
    var targetSess = findSessionForPicker(ctx, device);
    if (!targetSess || !targetSess.active) {
      var launchTarget =
        pickerState.targetDeviceKey || (device && (device.deviceId || device.addr || device.id)) || "";
      var launchingSelf = Boolean(
        launchTarget && typeof ns.isTargetLaunching === "function" && ns.isTargetLaunching(ctx, launchTarget)
      );
      if (pickerState.connecting || launchingSelf) {
        renderIfAvailable(ctx);
        syncExternalBadges(ctx);
        return;
      }
      resetAppWindowPicker(ctx);
      return;
    }
    if (targetSess.sessionId > 0) {
      if (pickerState.targetDevice && pickerState.targetDevice.id === "session-" + targetSess.sessionId) {
        var resolvedDev = multi().synthesizeDeviceFromSession(ctx, targetSess);
        if (resolvedDev) {
          pickerState.targetDevice = resolvedDev;
          pickerState.targetDeviceId = resolvedDev.id || resolvedDev.deviceId || null;
          pickerState.targetDeviceKey = computeDeviceKey(ctx, resolvedDev);
        }
      }
      if (pickerState.sessionId !== targetSess.sessionId) {
        pickerState.sessionId = targetSess.sessionId;
        syncPickerOpenToBackend(ctx, true, targetSess.sessionId);
      }
    }
    syncExternalBadges(ctx);
    if (targetSess.connected) {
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
      var needsInitialLoad =
        pickerState.apps.length === 0 &&
        !pickerState.lastError &&
        !pickerState.hostScreenLocked &&
        !pickerState.hostLoginWindow &&
        awaitingAppsTimer === null &&
        !pickerState.capabilitiesReceived;
      if (pickerState.connecting || needsInitialLoad) {
        pickerState.connecting = false;
        if (ns._pickerSecurity) ns._pickerSecurity.loadConfig(ctx);
        refreshStateAndApps(ctx);
      }
    }
  }

  function getActiveAppWindowCountForDevice(ctx, device) {
    return multi().getActiveAppWindowCountForDevice(ctx, device, pickerState);
  }

  function wireAppWindowPicker(ctx) {
    lastWireCtx = ctx;
    if (ns._pickerRender && typeof ns._pickerRender.ensureContainerListeners === "function") {
      ns._pickerRender.ensureContainerListeners(ctx);
    }
    if (ns._pickerSecurity) ns._pickerSecurity.wireEvents(ctx);
    var Bridge = ctx.Bridge;
    if (!ctx.IS_TAURI || !Bridge) return;

    multi().hydrateActiveAppsForAllSessions(ctx, function () {
      syncExternalBadges(ctx);
    });

    if (typeof Bridge.onWindowModeState === "function") {
      Bridge.onWindowModeState(function (snap) {
        if (!snap || typeof snap !== "object") return;
        var meta = eventMeta(snap);
        if (Array.isArray(snap.activeApps)) {
          if (meta.sid === 0 || meta.sid === null) {
            if (meta.sid === 0) multi().clearAllActiveApps();
          } else {
            multi().setActiveAppsForSid(meta.sid, snap.activeApps, meta.dk);
          }
          syncExternalBadges(ctx);
        }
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

    if (typeof Bridge.onWindowModeActiveApps === "function") {
      Bridge.onWindowModeActiveApps(function (payload) {
        var apps = Array.isArray(payload)
          ? payload
          : payload && Array.isArray(payload.apps)
            ? payload.apps
            : null;
        if (!apps) return;
        var meta = eventMeta(payload);
        if (meta.sid === 0) {
          multi().clearAllActiveApps();
        } else if (meta.sid != null) {
          multi().setActiveAppsForSid(meta.sid, apps, meta.dk);
        }
        syncExternalBadges(ctx);
        if (!matchesEventScope(ctx, meta.dk, meta.sid)) return;
        var res = applySnapshot({ sessionId: meta.sid, deviceKey: meta.dk, activeApps: apps });
        if (maybeAutoCloseAfterOpen(ctx, res)) return;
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
          var errSid = multi().parsePositiveSid(meta.sid);
          if (pickerState.sessionId == null && errSid) {
            pickerState.sessionId = errSid;
          }
          displaySchemeSyncSeq += 1;
          multi().applyDisplaySchemeFallback(pickerState, err, currentHintKey(pickerState));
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
      Bridge.onWindowModeOpenPickerRequest(function (payload) {
        var resolved = multi().resolveTargetFromEventPayload(ctx, payload);
        openAppWindowPicker(ctx, resolved.device, {
          useActiveSession: !resolved.device,
          forceOpen: true,
          sessionId: resolved.sessionId
        });
      });
    }
  }

  ns._picker = {
    state: pickerState, isSafePngBase64: isSafePngBase64, isAppOpen: isAppOpen, isAppOpening: isAppOpening,
    isReadOnly: isReadOnly, isRefreshInFlight: function () { return refreshInFlight; },
    findAppById: findAppById, currentDeviceForPicker: currentDeviceForPicker,
    findSessionForPicker: findSessionForPicker,
    hasReadyConnection: hasReadyConnection, closePicker: closePicker, clearBannerError: clearBannerError,
    handleRefreshClick: handleRefreshClick, handleRetryConnect: handleRetryConnect,
    handleEnterFullDesktop: handleEnterFullDesktop, handleRestartApp: handleRestartApp,
    handleRescueWindows: handleRescueWindows, handleCloseAllApps: handleCloseAllApps,
    handleOpenAppClick: handleOpenAppClick, handleFocusWindowClick: handleFocusWindowClick,
    handleCloseAppClick: handleCloseAppClick, syncAudioConfig: syncAudioConfig,
    syncDisplayScheme: syncDisplayScheme, currentHintKey: currentHintKey,
    showVdUnavailableHint: function (ctx) {
      showBannerMessage(ctx, multi().VD_UNAVAILABLE_HINT_TEXT, { kind: "notice", silentToast: true, tag: "vd_unavailable" });
    },
    dismiss1xHiDpiHint: dismiss1xHiDpiHint, getActiveAppWindowCountForDevice: getActiveAppWindowCountForDevice
  };

  ns.getAppWindowPickerGen = function () { return pickerGen; };
  ns.getAppWindowPickerSessionId = function () { return multi().parsePositiveSid(pickerState.sessionId); };
  ns.isAppWindowPickerOpen = function (expectedGen) { return Boolean(pickerState.open && (expectedGen == null || pickerGen === expectedGen)); };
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
