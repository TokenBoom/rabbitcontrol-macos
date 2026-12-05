/* app-window-picker.js —— P1 单应用无缝窗口选择器（纯 DOM 实现，零 HTML 注入 / 零内联脚本） */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});
  var BASE64_SAFE_RE = /^[A-Za-z0-9+/=]+$/;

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
    displayScheme: "physical_screen", badges: {}, watchOnly: false, lastError: ""
  };
  var modalDismissWired = false;
  var activePickerCtx = null;
  var awaitingAppsTimer = null;

  function clearAwaitingAppsTimer() {
    if (awaitingAppsTimer !== null) {
      window.clearTimeout(awaitingAppsTimer);
      awaitingAppsTimer = null;
    }
  }

  function closePicker(ctx) {
    clearAwaitingAppsTimer();
    pickerState.open = false;
    pickerState.connecting = false;
    pickerState.loading = false;
    renderPicker(ctx);
  }

  function hasBlockingTopModal() {
    if (document.querySelector(".rc-modal-backdrop")) return true;
    var gate = document.getElementById("gateOverlay");
    return Boolean(gate && !gate.hidden);
  }

  function ensureModalDismissListeners(ctx) {
    activePickerCtx = ctx;
    if (modalDismissWired) return;
    modalDismissWired = true;
    var container = getContainer();
    if (container) {
      container.addEventListener("click", function (e) {
        if (e.target === container && pickerState.open && activePickerCtx) {
          closePicker(activePickerCtx);
        }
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
    if (!snap || typeof snap !== "object") return;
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
    if (Array.isArray(snap.activeApps)) pickerState.activeApps = snap.activeApps;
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
    clearAwaitingAppsTimer();
    pickerState.open = false;
    pickerState.loading = false;
    pickerState.connecting = false;
    pickerState.query = "";
    pickerState.targetDeviceId = null;
    clearSessionSnapshotFields();
    pickerState.lastError = "";
    renderPicker(ctx);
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
        // 已下发 WindowListAppsReq 但远端异步回包尚未到达，短暂保持加载态避免闪现空列表。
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
        ns.toast(ctx, errPrefix + err);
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
        ns.toast(ctx, errPrefix + err);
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
    if (isAppOpen(app.app_id) && typeof ctx.Bridge.windowModeFocusApp === "function") {
      ctx.Bridge.windowModeFocusApp(app.app_id, null)
        .then(function (focused) {
          if (!focused && typeof ctx.Bridge.windowModeOpenApp === "function") {
            return ctx.Bridge.windowModeOpenApp(app.app_id, pickerState.displayScheme);
          }
        })
        .catch(function (err) {
          ns.toast(ctx, "聚焦应用窗口失败：" + err);
        });
      return;
    }
    if (typeof ctx.Bridge.windowModeOpenApp !== "function") return;
    ctx.Bridge.windowModeOpenApp(app.app_id, pickerState.displayScheme)
      .then(function (snap) {
        applySnapshot(snap);
        ns.toast(ctx, "正在打开「" + (app.name || app.app_id) + "」独立窗口");
        renderPicker(ctx);
      })
      .catch(function (err) {
        ns.toast(ctx, "打开应用窗口失败：" + err);
      });
  }

  function handleCloseAppClick(ctx, app) {
    if (!app || !app.app_id || !ctx.IS_TAURI) return;
    if (typeof ctx.Bridge.windowModeCloseApp !== "function") return;
    ctx.Bridge.windowModeCloseApp(app.app_id, false)
      .then(function (snap) {
        applySnapshot(snap);
        renderPicker(ctx);
      })
      .catch(function (err) {
        ns.toast(ctx, "关闭应用窗口失败：" + err);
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
          ctx.Bridge.windowModeCloseAll()
            .then(function (snap) {
              applySnapshot(snap);
              renderPicker(ctx);
            })
            .catch(function (err) {
              ns.toast(ctx, "关闭应用窗口失败：" + err);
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
            ns.toast(ctx, "移回主屏失败：" + err);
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

  function buildAppTile(ctx, app) {
    var open = isAppOpen(app.app_id);
    var tile = ns.el("div", "app-picker__tile" + (open ? " is-open" : ""));
    tile.setAttribute("role", "button");
    tile.setAttribute("tabindex", "0");
    tile.title = (app.name || app.app_id) + " (" + app.app_id + ")";

    var iconBox = ns.el("div", "app-picker__icon-box");
    var iconB64 = pickerState.icons[app.app_id];
    if (isSafePngBase64(iconB64)) {
      var img = document.createElement("img");
      img.className = "app-picker__icon-img";
      img.alt = app.name || app.app_id;
      img.src = "data:image/png;base64," + iconB64;
      iconBox.appendChild(img);
    } else {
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
    tile.appendChild(iconBox);
    tile.appendChild(ns.el("div", "app-picker__name", app.name || app.app_id));

    var meta = ns.el("div", "app-picker__meta");
    if (open) {
      meta.appendChild(ns.el("span", "app-picker__dot"));
      meta.appendChild(document.createTextNode("已打开"));
    } else if (app.is_running) {
      meta.appendChild(ns.el("span", "app-picker__dot"));
      var winCnt = Number(app.window_count || 0);
      meta.appendChild(document.createTextNode(winCnt > 0 ? winCnt + " 个窗口" : "运行中"));
    } else {
      meta.appendChild(document.createTextNode("点击启动"));
    }
    tile.appendChild(meta);

    if (open) {
      var closeBtn = makeBtn("app-picker__tile-close", "×", function (e) {
        e.stopPropagation();
        handleCloseAppClick(ctx, app);
      });
      closeBtn.setAttribute("aria-label", "关闭 " + (app.name || app.app_id));
      tile.appendChild(closeBtn);
    }

    tile.addEventListener("click", function () {
      handleOpenAppClick(ctx, app);
    });
    tile.addEventListener("keydown", function (e) {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        handleOpenAppClick(ctx, app);
      }
    });
    return tile;
  }

  function renderAppGridOnly(ctx) {
    var container = getContainer();
    if (!container || !pickerState.open) return;
    var existingBody = container.querySelector(".app-picker__body");
    if (!existingBody) {
      renderPicker(ctx);
      return;
    }
    clearNode(existingBody);
    fillPickerBody(ctx, existingBody);
  }

  function fillPickerBody(ctx, bodyEl) {
    var device = currentDeviceForPicker(ctx);
    if (pickerState.connecting && !hasReadyConnection(ctx, device)) {
      bodyEl.appendChild(
        ns.el("div", "app-picker__status", "正在连接并获取远端应用列表…")
      );
      return;
    }
    if (pickerState.lastError) {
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
      bodyEl.appendChild(ns.el("div", "app-picker__status", "正在获取远端应用列表…"));
      return;
    }

    var q = pickerState.query.trim().toLowerCase();
    var filtered = pickerState.apps.filter(function (app) {
      if (!q) return true;
      var name = String(app.name || "").toLowerCase();
      var id = String(app.app_id || "").toLowerCase();
      return name.indexOf(q) !== -1 || id.indexOf(q) !== -1;
    });
    if (filtered.length === 0) {
      bodyEl.appendChild(
        ns.el(
          "div",
          "app-picker__status",
          q ? "未找到匹配「" + pickerState.query.trim() + "」的应用" : "暂无可拉取的应用，点击「刷新列表」重试"
        )
      );
      return;
    }

    var grid = ns.el("div", "app-picker__grid");
    for (var i = 0; i < filtered.length; i += 1) {
      grid.appendChild(buildAppTile(ctx, filtered[i]));
    }
    bodyEl.appendChild(grid);
  }

  function renderPicker(ctx) {
    var container = getContainer();
    if (!container) return;
    ensureModalDismissListeners(ctx);
    if (!pickerState.open) {
      container.hidden = true;
      clearNode(container);
      return;
    }
    container.hidden = false;

    var device = currentDeviceForPicker(ctx);
    var dialog = container.querySelector(".app-picker__dialog");
    var headSlot = dialog && dialog.querySelector(".app-picker__head-slot");
    var togglesEl = dialog && dialog.querySelector(".app-picker__toggles");
    var bodyEl = dialog && dialog.querySelector(".app-picker__body");
    var searchInput = dialog && dialog.querySelector(".app-picker__search");

    // 首次展开构建持久模态壳；后续增量局部刷新 header/toggles/body，绝不销毁搜索框焦点与 IME 拼写状态。
    if (!dialog || !headSlot || !togglesEl || !bodyEl || !searchInput) {
      clearNode(container);
      dialog = ns.el("div", "app-picker__dialog");
      headSlot = ns.el("div", "app-picker__head-slot");
      headSlot.appendChild(buildHeader(ctx, device));
      dialog.appendChild(headSlot);
      dialog.appendChild(buildControlsBar(ctx));
      bodyEl = ns.el("div", "app-picker__body");
      fillPickerBody(ctx, bodyEl);
      dialog.appendChild(bodyEl);
      container.appendChild(dialog);
      return;
    }

    clearNode(headSlot);
    headSlot.appendChild(buildHeader(ctx, device));
    if (document.activeElement !== searchInput && searchInput.value !== pickerState.query) {
      searchInput.value = pickerState.query;
    }
    clearNode(togglesEl);
    fillToggles(ctx, togglesEl);
    clearNode(bodyEl);
    fillPickerBody(ctx, bodyEl);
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

    if (hasReadyConnection(ctx, device)) {
      pickerState.connecting = false;
      refreshStateAndApps(ctx);
      return;
    }
    clearAwaitingAppsTimer();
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
        // 切换目标设备或重建会话期间旧会话断开产生的瞬态 !s.active，保留弹窗等待新会话就绪。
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
    ensureModalDismissListeners(ctx);
    var Bridge = ctx.Bridge;
    if (!ctx.IS_TAURI || !Bridge) return;
    if (typeof Bridge.onWindowModeState === "function") {
      Bridge.onWindowModeState(function (snap) {
        applySnapshot(snap);
        if (pickerState.open) renderPicker(ctx);
      });
    }
    if (typeof Bridge.onWindowModeAppIcons === "function") {
      Bridge.onWindowModeAppIcons(function (icons) {
        if (!Array.isArray(icons)) return;
        icons.forEach(function (icon) {
          if (icon && icon.app_id && isSafePngBase64(icon.png_base64)) {
            pickerState.icons[icon.app_id] = icon.png_base64;
          }
        });
        if (pickerState.open) renderAppGridOnly(ctx);
      });
    }
    if (typeof Bridge.onWindowModeOpenResult === "function") {
      Bridge.onWindowModeOpenResult(function (res) {
        if (res && !res.ok && res.error) ns.toast(ctx, "打开应用失败：" + res.error);
      });
    }
    if (typeof Bridge.onWindowModeError === "function") {
      Bridge.onWindowModeError(function (err) {
        if (err && err.message) ns.toast(ctx, String(err.message));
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
