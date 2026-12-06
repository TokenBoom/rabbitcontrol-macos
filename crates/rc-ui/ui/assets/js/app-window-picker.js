/* app-window-picker.js —— P1 单应用无缝窗口选择器（纯 DOM 实现，零 HTML 注入 / 零内联脚本） */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});
  var BASE64_SAFE_RE = /^[A-Za-z0-9+/=]+$/;
  var OPENING_TIMEOUT_MS = 8000;

  function defaultCapabilities() {
    return {
      supports_window_mode: false,
      max_window_streams: 0,
      supports_unicode_text_input: false,
      supports_app_audio: false,
      supports_window_notifications: false,
      supports_window_file_drop: false
    };
  }

  var pickerState = {
    open: false, loading: false, connecting: false, query: "", targetDeviceId: null,
    capabilitiesReceived: false, capabilities: defaultCapabilities(),
    apps: [], icons: {}, activeApps: [], desiredApps: [],
    audioEnabled: true, muteHost: true, audioMode: "shared_apps_only",
    displayScheme: "physical_screen", badges: {}, watchOnly: false,
    lastError: "", bannerError: ""
  };
  var openingApps = {};
  var openingTimers = {};
  var renderedGridQuery = null;
  var containerWired = false;
  var activePickerCtx = null;
  var awaitingAppsTimer = null;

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
  }

  function isAppOpening(appId) {
    return Boolean(appId && openingApps[appId] && pickerState.activeApps.indexOf(appId) === -1);
  }

  function markAppOpening(ctx, appId) {
    if (!appId) return;
    clearAppOpening(appId);
    openingApps[appId] = Date.now();
    openingTimers[appId] = window.setTimeout(function () {
      clearAppOpening(appId);
      if (pickerState.open && activePickerCtx) {
        renderPicker(activePickerCtx);
      }
    }, OPENING_TIMEOUT_MS);
    if (pickerState.open) renderPicker(ctx);
  }

  function showBannerError(ctx, msg) {
    var text = String(msg || "").trim();
    if (!text) return;
    pickerState.bannerError = text;
    ns.toast(ctx, text);
    if (pickerState.open) renderBannerErrorSlot();
  }

  function clearBannerError() {
    if (!pickerState.bannerError) return;
    pickerState.bannerError = "";
    renderBannerErrorSlot();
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

  function closePicker(ctx) {
    clearAwaitingAppsTimer();
    clearAllOpeningApps();
    pickerState.open = false;
    pickerState.connecting = false;
    pickerState.loading = false;
    pickerState.bannerError = "";
    renderedGridQuery = null;
    renderPicker(ctx);
    syncPickerOpenToBackend(ctx, false);
  }

  function hasBlockingTopModal() {
    if (document.querySelector(".rc-modal-backdrop")) return true;
    var gate = document.getElementById("gateOverlay");
    return Boolean(gate && !gate.hidden);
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

  function ensureContainerListeners(ctx) {
    activePickerCtx = ctx;
    if (containerWired) return;
    containerWired = true;
    var container = getContainer();
    if (container) {
      container.addEventListener("click", function (e) {
        if (!pickerState.open || !activePickerCtx) return;
        if (e.target === container) {
          closePicker(activePickerCtx);
          return;
        }
        var target = e.target;
        if (!target || typeof target.closest !== "function") return;
        if (target.closest(".app-picker__error-close")) {
          clearBannerError();
          return;
        }
        var closeBtn = target.closest(".app-picker__tile-close");
        if (closeBtn) {
          e.stopPropagation();
          var closeApp = findAppById(closeBtn.getAttribute("data-app-id"));
          if (closeApp) handleCloseAppClick(activePickerCtx, closeApp);
          return;
        }
        var tile = target.closest(".app-picker__tile");
        if (tile) {
          var openApp = findAppById(tile.getAttribute("data-app-id"));
          if (openApp) handleOpenAppClick(activePickerCtx, openApp);
        }
      });
      container.addEventListener("keydown", function (e) {
        if (!pickerState.open || !activePickerCtx) return;
        if (e.key !== "Enter" && e.key !== " ") return;
        var target = e.target;
        if (!target || typeof target.closest !== "function") return;
        if (target.closest(".app-picker__tile-close")) return;
        var tile = target.closest(".app-picker__tile");
        if (!tile) return;
        e.preventDefault();
        var app = findAppById(tile.getAttribute("data-app-id"));
        if (app) handleOpenAppClick(activePickerCtx, app);
      });
    }
    document.addEventListener("keydown", function (e) {
      if (e.key !== "Escape" || !pickerState.open || !activePickerCtx) return;
      if (hasBlockingTopModal()) return;
      e.preventDefault();
      closePicker(activePickerCtx);
    });
  }

  function getContainer() {
    return document.getElementById("p1AppPicker");
  }

  function clearNode(node) {
    while (node && node.firstChild) node.removeChild(node.firstChild);
  }

  function isSafePngBase64(raw) {
    return typeof raw === "string" && raw.length > 0 && BASE64_SAFE_RE.test(raw);
  }

  function makeBtn(cls, label, onClick) {
    var btn = ns.el("button", cls, label);
    btn.type = "button";
    btn.addEventListener("click", onClick);
    return btn;
  }

  function makeCheckToggle(labelText, checked, onChange) {
    var label = ns.el("label", "app-picker__check");
    var box = document.createElement("input");
    box.type = "checkbox";
    box.checked = Boolean(checked);
    box.addEventListener("change", function () {
      onChange(Boolean(box.checked));
    });
    label.appendChild(box);
    label.appendChild(document.createTextNode(labelText));
    return label;
  }

  function pickBool(obj, snakeKey, camelKey) {
    return Boolean(obj[snakeKey] !== undefined ? obj[snakeKey] : obj[camelKey]);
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

  function applySnapshot(snap) {
    if (!snap || typeof snap !== "object") return false;
    var openedPendingApp = false;
    if (typeof snap.capabilitiesReceived === "boolean") {
      pickerState.capabilitiesReceived = snap.capabilitiesReceived;
    } else if (typeof snap.capabilities_received === "boolean") {
      pickerState.capabilitiesReceived = snap.capabilities_received;
    }
    if (snap.capabilities) pickerState.capabilities = normalizeCaps(snap.capabilities);
    if (Array.isArray(snap.apps)) pickerState.apps = snap.apps;
    if (snap.icons && typeof snap.icons === "object") {
      var nextIcons = {};
      Object.keys(snap.icons).forEach(function (k) {
        if (isSafePngBase64(snap.icons[k])) nextIcons[k] = snap.icons[k];
      });
      pickerState.icons = nextIcons;
    }
    if (Array.isArray(snap.activeApps)) {
      pickerState.activeApps = snap.activeApps;
      pickerState.activeApps.forEach(function (id) {
        if (openingApps[id]) {
          openedPendingApp = true;
        }
        clearAppOpening(id);
      });
    }
    if (Array.isArray(snap.desiredApps)) pickerState.desiredApps = snap.desiredApps;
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
    if (
      pickerState.apps.length > 0 ||
      (pickerState.capabilitiesReceived && !pickerState.capabilities.supports_window_mode)
    ) {
      clearAwaitingAppsTimer();
      pickerState.loading = false;
    }
    return openedPendingApp;
  }

  function clearSessionSnapshotFields() {
    pickerState.capabilitiesReceived = false;
    pickerState.capabilities = defaultCapabilities();
    pickerState.apps = [];
    pickerState.icons = {};
    pickerState.activeApps = [];
    pickerState.desiredApps = [];
    pickerState.badges = {};
    pickerState.watchOnly = false;
  }

  function resetAppWindowPicker(ctx) {
    var wasOpen = pickerState.open;
    clearAwaitingAppsTimer();
    clearAllOpeningApps();
    pickerState.open = false;
    pickerState.loading = false;
    pickerState.connecting = false;
    pickerState.query = "";
    pickerState.targetDeviceId = null;
    clearSessionSnapshotFields();
    pickerState.lastError = "";
    pickerState.bannerError = "";
    renderedGridQuery = null;
    renderPicker(ctx);
    if (wasOpen) {
      syncPickerOpenToBackend(ctx, false);
    }
  }

  function isAppOpen(appId) {
    return (
      pickerState.activeApps.indexOf(appId) !== -1 ||
      pickerState.desiredApps.indexOf(appId) !== -1
    );
  }

  function currentDeviceForPicker(ctx) {
    return ns.findDevice(ctx, ctx.state.deviceId);
  }

  function hasReadyConnection(ctx, device) {
    var active = ctx.state.activeSession;
    return Boolean(
      active &&
        active.active &&
        active.connected &&
        (!device || ns.hasActiveSessionForDevice(ctx, device))
    );
  }

  function refreshStateAndApps(ctx) {
    if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeGetState !== "function") {
      pickerState.loading = false;
      renderPicker(ctx);
      return;
    }
    clearAwaitingAppsTimer();
    pickerState.loading = true;
    pickerState.lastError = "";
    pickerState.bannerError = "";
    renderPicker(ctx);
    ctx.Bridge.windowModeGetState()
      .then(function (snap) {
        applySnapshot(snap);
        if (typeof ctx.Bridge.windowModeListApps === "function") {
          return ctx.Bridge.windowModeListApps().catch(function () {});
        }
      })
      .catch(function (err) {
        pickerState.lastError = String(err || "获取应用列表失败");
        pickerState.loading = false;
      })
      .then(function () {
        if (
          pickerState.lastError ||
          pickerState.apps.length > 0 ||
          (pickerState.capabilitiesReceived && !pickerState.capabilities.supports_window_mode)
        ) {
          pickerState.loading = false;
          renderPicker(ctx);
          return;
        }
        clearAwaitingAppsTimer();
        awaitingAppsTimer = window.setTimeout(function () {
          awaitingAppsTimer = null;
          if (pickerState.loading) {
            pickerState.loading = false;
            if (pickerState.open) renderPicker(ctx);
          }
        }, 2500);
        renderPicker(ctx);
      });
  }

  function syncAudioConfig(ctx, enabled, muteHost, errPrefix) {
    if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeSetAudio !== "function") {
      pickerState.audioEnabled = enabled;
      pickerState.muteHost = muteHost;
      renderPicker(ctx);
      return;
    }
    ctx.Bridge.windowModeSetAudio(enabled, muteHost, enabled ? "shared_apps_only" : "muted")
      .then(function (snap) { applySnapshot(snap); renderPicker(ctx); })
      .catch(function (err) {
        showBannerError(ctx, errPrefix + err);
        renderPicker(ctx);
      });
  }

  function syncDisplayScheme(ctx, scheme, errPrefix) {
    if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeSetDisplayScheme !== "function") {
      pickerState.displayScheme = scheme;
      renderPicker(ctx);
      return;
    }
    ctx.Bridge.windowModeSetDisplayScheme(scheme, false)
      .then(function (snap) { applySnapshot(snap); renderPicker(ctx); })
      .catch(function (err) {
        showBannerError(ctx, errPrefix + err);
        renderPicker(ctx);
      });
  }

  function startOpenApp(ctx, app) {
    if (typeof ctx.Bridge.windowModeOpenApp !== "function") return;
    clearBannerError();
    markAppOpening(ctx, app.app_id);
    ctx.Bridge.windowModeOpenApp(app.app_id, pickerState.displayScheme)
      .then(function (snap) {
        var openedPending = applySnapshot(snap);
        ns.toast(ctx, "正在打开「" + (app.name || app.app_id) + "」独立窗口");
        if (openedPending && pickerState.open) {
          closePicker(ctx);
          return;
        }
        renderPicker(ctx);
      })
      .catch(function (err) {
        clearAppOpening(app.app_id);
        showBannerError(ctx, "打开应用窗口失败：" + err);
        renderPicker(ctx);
      });
  }

  function handleOpenAppClick(ctx, app) {
    if (!app || !app.app_id) return;
    if (pickerState.watchOnly || (ctx.state.activeSession && ctx.state.activeSession.watchOnly)) {
      ns.toast(ctx, "观看模式为只读，请先切换为完整控制模式");
      return;
    }
    if (!ctx.IS_TAURI) {
      ns.toast(ctx, "浏览器预览模式：将打开「" + (app.name || app.app_id) + "」独立窗口");
      return;
    }
    if (isAppOpening(app.app_id)) {
      ns.toast(ctx, "正在打开「" + (app.name || app.app_id) + "」，请稍候…");
      return;
    }
    if (isAppOpen(app.app_id) && typeof ctx.Bridge.windowModeFocusApp === "function") {
      ctx.Bridge.windowModeFocusApp(app.app_id, null)
        .then(function (focused) {
          if (focused) {
            ns.toast(ctx, "已前置「" + (app.name || app.app_id) + "」独立窗口");
            return;
          }
          startOpenApp(ctx, app);
        })
        .catch(function (err) {
          showBannerError(ctx, "聚焦应用窗口失败：" + err);
        });
      return;
    }
    startOpenApp(ctx, app);
  }

  function handleCloseAppClick(ctx, app) {
    if (!app || !app.app_id || !ctx.IS_TAURI) return;
    if (typeof ctx.Bridge.windowModeCloseApp !== "function") return;
    clearAppOpening(app.app_id);
    ctx.Bridge.windowModeCloseApp(app.app_id, false)
      .then(function (snap) {
        applySnapshot(snap);
        renderPicker(ctx);
      })
      .catch(function (err) {
        showBannerError(ctx, "关闭应用窗口失败：" + err);
      });
  }

  function buildHeader(ctx, device) {
    var head = ns.el("div", "app-picker__head");
    var titleWrap = ns.el("div", "app-picker__title-wrap");
    titleWrap.appendChild(ns.el("h3", "app-picker__title", "应用窗口"));
    var devLabel =
      (device && device.name) || (ctx.state.activeSession && ctx.state.activeSession.deviceName) || "";
    if (devLabel) titleWrap.appendChild(ns.el("span", "app-picker__pill", devLabel));
    if (pickerState.activeApps.length > 0) {
      titleWrap.appendChild(
        ns.el("span", "app-picker__pill", "已开 " + pickerState.activeApps.length + " 个独立窗口")
      );
    } else if (
      hasReadyConnection(ctx, device) &&
      pickerState.capabilitiesReceived &&
      !pickerState.capabilities.supports_window_mode
    ) {
      titleWrap.appendChild(
        ns.el("span", "app-picker__pill app-picker__pill--warn", "对端暂不支持单应用模式")
      );
    }
    head.appendChild(titleWrap);

    var actions = ns.el("div", "app-picker__head-actions");
    var btnRefresh = makeBtn("rc-btn rc-btn--secondary", "刷新列表", function () {
      refreshStateAndApps(ctx);
    });
    btnRefresh.disabled = pickerState.connecting;
    actions.appendChild(btnRefresh);

    actions.appendChild(
      makeBtn("rc-btn rc-btn--primary", "进入完整桌面", function () {
        ns.openSession(ctx, false, device, { headless: false });
      })
    );

    if (pickerState.activeApps.length > 0 || pickerState.desiredApps.length > 0) {
      actions.appendChild(
        makeBtn("rc-btn rc-btn--secondary", "关闭全部窗口", function () {
          if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeCloseAll !== "function") return;
          clearAllOpeningApps();
          ctx.Bridge.windowModeCloseAll()
            .then(function (snap) {
              applySnapshot(snap);
              closePicker(ctx);
            })
            .catch(function (err) {
              showBannerError(ctx, "关闭应用窗口失败：" + err);
            });
        })
      );
    }

    var closeBtn = makeBtn("rc-btn rc-btn--ghost", "关闭", function () {
      closePicker(ctx);
    });
    closeBtn.setAttribute("aria-label", "关闭应用窗口选择器");
    actions.appendChild(closeBtn);
    head.appendChild(actions);
    return head;
  }

  function fillToggles(ctx, toggles) {
    toggles.appendChild(
      makeCheckToggle("单应用音频", pickerState.audioEnabled, function (v) {
        syncAudioConfig(ctx, v, pickerState.muteHost, "更新音频设置失败：");
      })
    );
    toggles.appendChild(
      makeCheckToggle("静音宿主应用", pickerState.muteHost, function (v) {
        syncAudioConfig(ctx, pickerState.audioEnabled, v, "更新静音宿主设置失败：");
      })
    );

    var schemeGroup = ns.el("div", "app-picker__scheme-group");
    schemeGroup.setAttribute("role", "group");
    schemeGroup.setAttribute("aria-label", "窗口采集显示方案");
    var isVirtual = pickerState.displayScheme === "virtual_display";
    schemeGroup.appendChild(
      makeBtn(
        "app-picker__scheme-btn" + (!isVirtual ? " is-active" : ""),
        "物理屏直采",
        function () {
          syncDisplayScheme(ctx, "physical_screen", "切换物理屏直采失败：");
        }
      )
    );
    schemeGroup.appendChild(
      makeBtn(
        "app-picker__scheme-btn" + (isVirtual ? " is-active" : ""),
        "虚拟屏隔离",
        function () {
          syncDisplayScheme(ctx, "virtual_display", "切换虚拟屏隔离失败：");
        }
      )
    );
    toggles.appendChild(schemeGroup);

    toggles.appendChild(
      makeBtn("rc-btn rc-btn--secondary", "一键移回主屏", function () {
        if (!ctx.IS_TAURI || typeof ctx.Bridge.windowModeRescueWindows !== "function") {
          ns.toast(ctx, "已请求将所有窗口移回主屏");
          return;
        }
        ctx.Bridge.windowModeRescueWindows()
          .then(function (snap) {
            applySnapshot(snap);
            ns.toast(ctx, "已将虚拟屏窗口移回被控端主物理屏");
            renderPicker(ctx);
          })
          .catch(function (err) {
            showBannerError(ctx, "移回主屏失败：" + err);
          });
      })
    );
  }

  function buildControlsBar(ctx) {
    var bar = ns.el("div", "app-picker__controls");

    var searchWrap = ns.el("div", "app-picker__search-wrap");
    var searchInput = document.createElement("input");
    searchInput.type = "search";
    searchInput.className = "app-picker__search";
    searchInput.placeholder = "搜索应用名称或 Bundle ID…";
    searchInput.setAttribute("aria-label", "搜索远端应用");
    searchInput.value = pickerState.query;
    searchInput.addEventListener("input", function () {
      pickerState.query = searchInput.value || "";
      renderAppGridOnly(ctx);
    });
    searchWrap.appendChild(searchInput);
    bar.appendChild(searchWrap);

    var toggles = ns.el("div", "app-picker__toggles");
    fillToggles(ctx, toggles);
    bar.appendChild(toggles);
    return bar;
  }

  function renderBannerErrorSlot() {
    var container = getContainer();
    if (!container) return;
    var slot = container.querySelector(".app-picker__error-slot");
    if (!slot) return;
    clearNode(slot);
    if (!pickerState.bannerError) {
      slot.hidden = true;
      return;
    }
    slot.hidden = false;
    var banner = ns.el("div", "app-picker__error-banner");
    banner.setAttribute("role", "alert");
    banner.appendChild(ns.el("span", "app-picker__error-text", pickerState.bannerError));
    var closeBtn = ns.el("button", "app-picker__error-close", "×");
    closeBtn.type = "button";
    closeBtn.setAttribute("aria-label", "关闭错误提示");
    banner.appendChild(closeBtn);
    slot.appendChild(banner);
  }

  function fillIconBox(iconBox, app) {
    clearNode(iconBox);
    var iconB64 = pickerState.icons[app.app_id];
    if (isSafePngBase64(iconB64)) {
      var img = document.createElement("img");
      img.className = "app-picker__icon-img";
      img.alt = app.name || app.app_id;
      img.src = "data:image/png;base64," + iconB64;
      iconBox.setAttribute("data-icon-len", String(iconB64.length));
      iconBox.appendChild(img);
    } else {
      iconBox.removeAttribute("data-icon-len");
      var ch = String(app.name || app.app_id || "?").trim().charAt(0).toUpperCase() || "?";
      iconBox.appendChild(ns.el("span", "app-picker__icon-fallback", ch));
    }

    var badgeText =
      pickerState.badges[app.app_id] !== undefined
        ? pickerState.badges[app.app_id]
        : app.badge_label;
    if (badgeText && String(badgeText).trim()) {
      iconBox.appendChild(ns.el("span", "app-picker__badge", String(badgeText).trim()));
    }
  }

  function fillTileMeta(meta, app, open, opening) {
    clearNode(meta);
    if (opening) {
      meta.appendChild(ns.el("span", "app-picker__dot app-picker__dot--opening"));
      meta.appendChild(document.createTextNode("正在打开…"));
    } else if (open) {
      meta.appendChild(ns.el("span", "app-picker__dot"));
      meta.appendChild(document.createTextNode("已打开"));
    } else if (app.is_running) {
      meta.appendChild(ns.el("span", "app-picker__dot"));
      var winCnt = Number(app.window_count || 0);
      meta.appendChild(document.createTextNode(winCnt > 0 ? winCnt + " 个窗口" : "运行中"));
    } else {
      meta.appendChild(document.createTextNode("点击启动"));
    }
  }

  function buildTileCloseBtn(app) {
    var closeBtn = ns.el("button", "app-picker__tile-close", "×");
    closeBtn.type = "button";
    closeBtn.setAttribute("data-app-id", app.app_id);
    closeBtn.setAttribute("aria-label", "关闭 " + (app.name || app.app_id));
    return closeBtn;
  }

  function buildAppTile(app) {
    var open = isAppOpen(app.app_id);
    var opening = isAppOpening(app.app_id);
    var cls = "app-picker__tile" + (open ? " is-open" : "") + (opening ? " is-opening" : "");
    var tile = ns.el("div", cls);
    tile.setAttribute("role", "button");
    tile.setAttribute("tabindex", "0");
    tile.setAttribute("data-app-id", app.app_id);
    tile.title = (app.name || app.app_id) + " (" + app.app_id + ")";

    var iconBox = ns.el("div", "app-picker__icon-box");
    fillIconBox(iconBox, app);
    tile.appendChild(iconBox);
    tile.appendChild(ns.el("div", "app-picker__name", app.name || app.app_id));

    var meta = ns.el("div", "app-picker__meta");
    fillTileMeta(meta, app, open, opening);
    tile.appendChild(meta);

    if (open) {
      tile.appendChild(buildTileCloseBtn(app));
    }
    return tile;
  }

  function patchTileInPlace(tile, app) {
    var open = isAppOpen(app.app_id);
    var opening = isAppOpening(app.app_id);
    tile.classList.toggle("is-open", open);
    tile.classList.toggle("is-opening", opening);
    tile.title = (app.name || app.app_id) + " (" + app.app_id + ")";

    var iconBox = tile.querySelector(".app-picker__icon-box");
    if (iconBox) {
      var iconB64 = pickerState.icons[app.app_id];
      var expectedLen = isSafePngBase64(iconB64) ? String(iconB64.length) : null;
      var curLen = iconBox.getAttribute("data-icon-len");
      var badgeText =
        pickerState.badges[app.app_id] !== undefined
          ? pickerState.badges[app.app_id]
          : app.badge_label;
      var nextBadge = badgeText && String(badgeText).trim() ? String(badgeText).trim() : "";
      var curBadgeEl = iconBox.querySelector(".app-picker__badge");
      var curBadge = curBadgeEl ? curBadgeEl.textContent : "";
      if (expectedLen !== curLen || nextBadge !== curBadge) {
        fillIconBox(iconBox, app);
      }
    }

    var nameEl = tile.querySelector(".app-picker__name");
    var nextName = app.name || app.app_id;
    if (nameEl && nameEl.textContent !== nextName) {
      nameEl.textContent = nextName;
    }

    var metaEl = tile.querySelector(".app-picker__meta");
    if (metaEl) {
      fillTileMeta(metaEl, app, open, opening);
    }

    var existingClose = tile.querySelector(".app-picker__tile-close");
    if (open && !existingClose) {
      tile.appendChild(buildTileCloseBtn(app));
    } else if (!open && existingClose) {
      tile.removeChild(existingClose);
    }
  }

  function patchAppIconsInPlace(iconAppIds) {
    if (!pickerState.open || !Array.isArray(iconAppIds) || iconAppIds.length === 0) return;
    var container = getContainer();
    if (!container) return;
    var grid = container.querySelector(".app-picker__grid");
    if (!grid) return;
    var wantSet = {};
    iconAppIds.forEach(function (id) {
      if (id) wantSet[id] = true;
    });
    var tiles = grid.querySelectorAll(".app-picker__tile");
    for (var i = 0; i < tiles.length; i += 1) {
      var id = tiles[i].getAttribute("data-app-id");
      if (!id || !wantSet[id]) continue;
      var app = findAppById(id);
      var iconBox = tiles[i].querySelector(".app-picker__icon-box");
      if (app && iconBox) {
        fillIconBox(iconBox, app);
      }
    }
  }

  function getFilteredApps() {
    var q = pickerState.query.trim().toLowerCase();
    return pickerState.apps.filter(function (app) {
      if (!q) return true;
      var name = String(app.name || "").toLowerCase();
      var id = String(app.app_id || "").toLowerCase();
      return name.indexOf(q) !== -1 || id.indexOf(q) !== -1;
    });
  }

  function shouldShowGrid(ctx) {
    var device = currentDeviceForPicker(ctx);
    if (pickerState.connecting && !hasReadyConnection(ctx, device)) return false;
    if (pickerState.lastError) return false;
    if (
      ctx.IS_TAURI &&
      hasReadyConnection(ctx, device) &&
      pickerState.capabilitiesReceived &&
      !pickerState.capabilities.supports_window_mode &&
      pickerState.apps.length === 0
    ) {
      return false;
    }
    if (
      (ctx.IS_TAURI &&
        hasReadyConnection(ctx, device) &&
        !pickerState.capabilitiesReceived &&
        pickerState.apps.length === 0) ||
      (pickerState.loading && pickerState.apps.length === 0)
    ) {
      return false;
    }
    return getFilteredApps().length > 0;
  }

  function tryPatchBodyInPlace(ctx, bodyEl) {
    if (!shouldShowGrid(ctx)) return false;
    if (renderedGridQuery !== pickerState.query) return false;
    var grid = bodyEl.querySelector(".app-picker__grid");
    if (!grid) return false;
    var filtered = getFilteredApps();
    var tiles = grid.querySelectorAll(".app-picker__tile");
    if (tiles.length !== filtered.length) return false;
    for (var i = 0; i < filtered.length; i += 1) {
      if (tiles[i].getAttribute("data-app-id") !== filtered[i].app_id) return false;
    }
    for (var j = 0; j < filtered.length; j += 1) {
      patchTileInPlace(tiles[j], filtered[j]);
    }
    return true;
  }

  function renderAppGridOnly(ctx) {
    var container = getContainer();
    if (!container || !pickerState.open) return;
    var existingBody = container.querySelector(".app-picker__body");
    if (!existingBody) {
      renderPicker(ctx);
      return;
    }
    if (tryPatchBodyInPlace(ctx, existingBody)) return;
    clearNode(existingBody);
    fillPickerBody(ctx, existingBody);
  }

  function fillPickerBody(ctx, bodyEl) {
    var device = currentDeviceForPicker(ctx);
    if (pickerState.connecting && !hasReadyConnection(ctx, device)) {
      renderedGridQuery = null;
      bodyEl.appendChild(
        ns.el("div", "app-picker__status", "正在连接并获取远端应用列表…")
      );
      return;
    }
    if (pickerState.lastError) {
      renderedGridQuery = null;
      bodyEl.appendChild(ns.el("div", "app-picker__status", pickerState.lastError));
      return;
    }
    if (
      ctx.IS_TAURI &&
      hasReadyConnection(ctx, device) &&
      pickerState.capabilitiesReceived &&
      !pickerState.capabilities.supports_window_mode &&
      pickerState.apps.length === 0
    ) {
      renderedGridQuery = null;
      bodyEl.appendChild(
        ns.el(
          "div",
          "app-picker__status",
          "对端暂不支持单应用模式（可能处于锁屏/登录界面或旧版客户端），请点击上方「进入完整桌面」。"
        )
      );
      return;
    }
    if (
      (ctx.IS_TAURI &&
        hasReadyConnection(ctx, device) &&
        !pickerState.capabilitiesReceived &&
        pickerState.apps.length === 0) ||
      (pickerState.loading && pickerState.apps.length === 0)
    ) {
      renderedGridQuery = null;
      bodyEl.appendChild(ns.el("div", "app-picker__status", "正在获取远端应用列表…"));
      return;
    }

    var q = pickerState.query.trim();
    var filtered = getFilteredApps();
    if (filtered.length === 0) {
      renderedGridQuery = null;
      bodyEl.appendChild(
        ns.el(
          "div",
          "app-picker__status",
          q ? "未找到匹配「" + q + "」的应用" : "暂无可拉取的应用，点击「刷新列表」重试"
        )
      );
      return;
    }

    var grid = ns.el("div", "app-picker__grid");
    for (var i = 0; i < filtered.length; i += 1) {
      grid.appendChild(buildAppTile(filtered[i]));
    }
    renderedGridQuery = pickerState.query;
    bodyEl.appendChild(grid);
  }

  function renderPicker(ctx) {
    var container = getContainer();
    if (!container) return;
    ensureContainerListeners(ctx);
    if (!pickerState.open) {
      container.hidden = true;
      renderedGridQuery = null;
      clearNode(container);
      return;
    }
    container.hidden = false;

    var device = currentDeviceForPicker(ctx);
    var dialog = container.querySelector(".app-picker__dialog");
    var headSlot = dialog && dialog.querySelector(".app-picker__head-slot");
    var togglesEl = dialog && dialog.querySelector(".app-picker__toggles");
    var errorSlot = dialog && dialog.querySelector(".app-picker__error-slot");
    var bodyEl = dialog && dialog.querySelector(".app-picker__body");
    var searchInput = dialog && dialog.querySelector(".app-picker__search");

    // 首次展开构建持久模态壳；后续增量原地更新 header/toggles/error/tiles，绝不销毁正在点击的磁贴或搜索框焦点。
    if (!dialog || !headSlot || !togglesEl || !errorSlot || !bodyEl || !searchInput) {
      clearNode(container);
      dialog = ns.el("div", "app-picker__dialog");
      headSlot = ns.el("div", "app-picker__head-slot");
      headSlot.appendChild(buildHeader(ctx, device));
      dialog.appendChild(headSlot);
      dialog.appendChild(buildControlsBar(ctx));
      errorSlot = ns.el("div", "app-picker__error-slot");
      errorSlot.hidden = true;
      dialog.appendChild(errorSlot);
      bodyEl = ns.el("div", "app-picker__body");
      fillPickerBody(ctx, bodyEl);
      dialog.appendChild(bodyEl);
      container.appendChild(dialog);
      renderBannerErrorSlot();
      return;
    }

    clearNode(headSlot);
    headSlot.appendChild(buildHeader(ctx, device));
    if (document.activeElement !== searchInput && searchInput.value !== pickerState.query) {
      searchInput.value = pickerState.query;
    }
    clearNode(togglesEl);
    fillToggles(ctx, togglesEl);
    renderBannerErrorSlot();
    if (!tryPatchBodyInPlace(ctx, bodyEl)) {
      clearNode(bodyEl);
      fillPickerBody(ctx, bodyEl);
    }
  }

  function openAppWindowPicker(ctx, targetDevice) {
    var device = targetDevice || currentDeviceForPicker(ctx);
    if (!ns.guardRemoteControlTarget(ctx, device, "当前为本机设备，请选择其他在线设备")) return;
    if (!ctx.IS_TAURI) {
      pickerState.open = !pickerState.open;
      pickerState.capabilitiesReceived = true;
      pickerState.capabilities.supports_window_mode = true;
      pickerState.apps = [
        { app_id: "com.apple.Safari", name: "Safari 浏览器", is_running: true, window_count: 2 },
        { app_id: "com.apple.Terminal", name: "终端", is_running: true, window_count: 1 },
        { app_id: "com.apple.Notes", name: "备忘录", is_running: false, window_count: 0 }
      ];
      renderPicker(ctx);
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
    pickerState.open = true;
    pickerState.targetDeviceId = device.id || device.deviceId || null;
    pickerState.bannerError = "";
    syncPickerOpenToBackend(ctx, true);

    if (hasReadyConnection(ctx, device)) {
      pickerState.connecting = false;
      refreshStateAndApps(ctx);
      return;
    }
    clearAwaitingAppsTimer();
    clearAllOpeningApps();
    clearSessionSnapshotFields();
    pickerState.connecting = true;
    pickerState.loading = true;
    pickerState.lastError = "";
    renderPicker(ctx);
    ns.openSession(ctx, false, device, { headless: true, openToolKind: "app-windows" });
  }

  function onAppWindowSessionReady(ctx) {
    if (!pickerState.open) return;
    pickerState.connecting = false;
    refreshStateAndApps(ctx);
  }

  function onAppWindowSessionFailed(ctx, err) {
    if (!pickerState.open) return;
    clearAwaitingAppsTimer();
    clearAllOpeningApps();
    pickerState.connecting = false;
    pickerState.loading = false;
    pickerState.lastError = "连接目标设备失败：" + String(err || "请稍后重试");
    renderPicker(ctx);
  }

  function onAppWindowSessionCancelled(ctx) {
    if (!pickerState.open || !pickerState.connecting) return;
    closePicker(ctx);
  }

  function handleAppWindowSessionState(ctx, raw) {
    var s = raw && typeof raw === "object" ? raw : {};
    if (!s.active) {
      if (pickerState.open && (pickerState.connecting || ctx.runtime.sessionLaunching)) {
        clearSessionSnapshotFields();
        renderPicker(ctx);
        return;
      }
      resetAppWindowPicker(ctx);
      return;
    }
    if (!pickerState.open) return;
    var device = currentDeviceForPicker(ctx);
    if (s.active && s.connected && (!device || ns.hasActiveSessionForDevice(ctx, device))) {
      if (pickerState.connecting || pickerState.apps.length === 0) {
        pickerState.connecting = false;
        refreshStateAndApps(ctx);
      }
    }
  }

  function wireAppWindowPicker(ctx) {
    ensureContainerListeners(ctx);
    var Bridge = ctx.Bridge;
    if (!ctx.IS_TAURI || !Bridge) return;
    if (typeof Bridge.onWindowModeState === "function") {
      Bridge.onWindowModeState(function (snap) {
        var openedPending = applySnapshot(snap);
        if (openedPending && pickerState.open) {
          closePicker(ctx);
          return;
        }
        if (pickerState.open) renderPicker(ctx);
      });
    }
    if (typeof Bridge.onWindowModeAppIcons === "function") {
      Bridge.onWindowModeAppIcons(function (icons) {
        if (!Array.isArray(icons)) return;
        var updatedIds = [];
        icons.forEach(function (icon) {
          if (icon && icon.app_id && isSafePngBase64(icon.png_base64)) {
            pickerState.icons[icon.app_id] = icon.png_base64;
            updatedIds.push(icon.app_id);
          }
        });
        // 仅原地替换对应磁贴的图标容器，绝不重建网格吞掉用户点击。
        if (pickerState.open && updatedIds.length > 0) {
          patchAppIconsInPlace(updatedIds);
        }
      });
    }
    if (typeof Bridge.onWindowModeOpenResult === "function") {
      Bridge.onWindowModeOpenResult(function (res) {
        if (!res || typeof res !== "object") return;
        var appId = res.appId || res.app_id || "";
        var hasWindows = Boolean(res.ok && Array.isArray(res.windows) && res.windows.length > 0);
        if (appId && !hasWindows) {
          clearAppOpening(appId);
        }
        if (!res.ok) {
          var app = findAppById(appId);
          var label = (app && app.name) || appId || "应用";
          showBannerError(ctx, "打开「" + label + "」失败：" + (res.error || "远端返回失败"));
        }
        if (pickerState.open) renderPicker(ctx);
      });
    }
    if (typeof Bridge.onWindowModeError === "function") {
      Bridge.onWindowModeError(function (err) {
        if (err && err.message) {
          showBannerError(ctx, String(err.message));
        }
      });
    }
  }

  ns.openAppWindowPicker = openAppWindowPicker;
  ns.resetAppWindowPicker = resetAppWindowPicker;
  ns.onAppWindowSessionReady = onAppWindowSessionReady;
  ns.onAppWindowSessionFailed = onAppWindowSessionFailed;
  ns.onAppWindowSessionCancelled = onAppWindowSessionCancelled;
  ns.handleAppWindowSessionState = handleAppWindowSessionState;
  ns.wireAppWindowPicker = wireAppWindowPicker;
})();
