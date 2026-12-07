/* app-window-picker-render.js —— 单应用无缝窗口选择器纯 DOM 渲染、就地 Patch 与模态焦点管理 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});
  var containerWired = false;
  var activePickerCtx = null;
  var renderedGridQuery = null;
  var renderedActiveSig = null;

  function core() {
    return ns._picker;
  }

  function getContainer() {
    return document.getElementById("p1AppPicker");
  }

  function clearNode(node) {
    while (node && node.firstChild) node.removeChild(node.firstChild);
  }

  function hasBlockingTopModal() {
    if (document.querySelector(".rc-modal-backdrop")) return true;
    var gate = document.getElementById("gateOverlay");
    return Boolean(gate && !gate.hidden);
  }

  function makeBtn(cls, label, onClick) {
    var btn = ns.el("button", cls, label);
    btn.type = "button";
    btn.addEventListener("click", onClick);
    return btn;
  }

  function getFocusableElements(dialog) {
    if (!dialog) return [];
    var raw = dialog.querySelectorAll(
      'button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])'
    );
    var list = [];
    for (var i = 0; i < raw.length; i += 1) {
      var el = raw[i];
      if (!el || el.hidden || el.closest("[hidden]")) continue;
      if (el.getClientRects().length === 0) continue;
      list.push(el);
    }
    return list;
  }

  function ensureContainerListeners(ctx) {
    activePickerCtx = ctx;
    if (containerWired) return;
    containerWired = true;
    var container = getContainer();
    if (container) {
      container.addEventListener("click", function (e) {
        var c = core();
        if (!c || !c.state.open || !activePickerCtx) return;
        if (e.target === container) {
          c.closePicker(activePickerCtx);
          return;
        }
        var target = e.target;
        if (!target || typeof target.closest !== "function") return;
        if (!target.closest(".app-picker__sec-wrap") && ns._pickerSecurity) {
          ns._pickerSecurity.closePopover(activePickerCtx);
        }
        if (target.closest(".app-picker__error-close")) {
          c.clearBannerError(activePickerCtx);
          return;
        }
        var activeClose = target.closest(".app-picker__active-chip-close");
        if (activeClose) {
          e.stopPropagation();
          var aId = activeClose.getAttribute("data-app-id");
          var aApp = c.findAppById(aId) || (aId ? { app_id: aId, name: aId } : null);
          if (aApp) c.handleCloseAppClick(activePickerCtx, aApp);
          return;
        }
        var activeChip = target.closest(".app-picker__active-chip");
        if (activeChip) {
          var chipAppId = activeChip.getAttribute("data-app-id");
          var rawWinId = activeChip.getAttribute("data-window-id");
          var winId = rawWinId && /^\d+$/.test(rawWinId) ? Number(rawWinId) : null;
          if (chipAppId) c.handleFocusWindowClick(activePickerCtx, chipAppId, winId);
          return;
        }
        var closeBtn = target.closest(".app-picker__tile-close");
        if (closeBtn) {
          e.stopPropagation();
          var closeApp = c.findAppById(closeBtn.getAttribute("data-app-id"));
          if (closeApp) c.handleCloseAppClick(activePickerCtx, closeApp);
          return;
        }
        var tile = target.closest(".app-picker__tile");
        if (tile) {
          var openApp = c.findAppById(tile.getAttribute("data-app-id"));
          if (openApp) c.handleOpenAppClick(activePickerCtx, openApp);
        }
      });
    }

    document.addEventListener("keydown", function (e) {
      var c = core();
      if (!c || !c.state.open || !activePickerCtx) return;
      if (hasBlockingTopModal()) return;
      if (e.key === "Escape") {
        e.preventDefault();
        if (ns._pickerSecurity && ns._pickerSecurity.state.popoverOpen) {
          ns._pickerSecurity.closePopover(activePickerCtx);
          return;
        }
        c.closePicker(activePickerCtx);
        return;
      }
      if (e.key === "Tab") {
        var box = getContainer();
        var dialog = box && box.querySelector(".app-picker__dialog");
        var focusables = getFocusableElements(dialog);
        if (focusables.length === 0) {
          e.preventDefault();
          if (dialog) dialog.focus();
          return;
        }
        var first = focusables[0];
        var last = focusables[focusables.length - 1];
        if (e.shiftKey) {
          if (document.activeElement === first || !dialog.contains(document.activeElement)) {
            e.preventDefault();
            last.focus();
          }
        } else if (document.activeElement === last || !dialog.contains(document.activeElement)) {
          e.preventDefault();
          first.focus();
        }
      }
    });
  }

  function buildHeaderShell(refs) {
    var head = ns.el("div", "app-picker__head");
    var titleWrap = ns.el("div", "app-picker__title-wrap");
    titleWrap.appendChild(ns.el("h3", "app-picker__title", "应用窗口"));

    var devPill = ns.el("span", "app-picker__pill");
    devPill.hidden = true;
    titleWrap.appendChild(devPill);

    var statusPill = ns.el("span", "app-picker__pill");
    statusPill.hidden = true;
    titleWrap.appendChild(statusPill);
    head.appendChild(titleWrap);

    var actions = ns.el("div", "app-picker__head-actions");
    if (ns._pickerSecurity) {
      actions.appendChild(
        ns._pickerSecurity.buildHeaderControl(refs, function () { return activePickerCtx; })
      );
    }
    var btnRefresh = makeBtn("rc-btn rc-btn--secondary", "刷新列表", function () {
      if (activePickerCtx) core().handleRefreshClick(activePickerCtx);
    });
    actions.appendChild(btnRefresh);

    var btnDesktop = makeBtn("rc-btn rc-btn--primary", "进入完整桌面", function () {
      if (activePickerCtx) core().handleEnterFullDesktop(activePickerCtx);
    });
    actions.appendChild(btnDesktop);

    var btnCloseAll = makeBtn("rc-btn rc-btn--secondary", "关闭全部窗口", function () {
      if (activePickerCtx) core().handleCloseAllApps(activePickerCtx);
    });
    btnCloseAll.hidden = true;
    actions.appendChild(btnCloseAll);

    var btnClose = ns.el("button", "rc-btn rc-btn--ghost app-picker__close-btn");
    btnClose.type = "button";
    btnClose.setAttribute("aria-label", "关闭");
    btnClose.title = "关闭";
    btnClose.appendChild(ns.useIcon("x", 16));
    btnClose.addEventListener("click", function () {
      if (activePickerCtx) core().closePicker(activePickerCtx);
    });
    actions.appendChild(btnClose);
    head.appendChild(actions);

    refs.devPill = devPill;
    refs.statusPill = statusPill;
    refs.btnRefresh = btnRefresh;
    refs.btnDesktop = btnDesktop;
    refs.btnCloseAll = btnCloseAll;
    return head;
  }

  function patchHeaderInPlace(ctx, refs) {
    var c = core();
    var st = c.state;
    var device = c.currentDeviceForPicker(ctx);
    var pickerSess =
      typeof c.findSessionForPicker === "function" ? c.findSessionForPicker(ctx, device) : null;
    var devLabel = (device && device.name) || (pickerSess && pickerSess.deviceName) || "";
    if (devLabel) {
      refs.devPill.hidden = false;
      if (refs.devPill.textContent !== devLabel) refs.devPill.textContent = devLabel;
      refs.devPill.title = devLabel;
    } else {
      refs.devPill.hidden = true;
      refs.devPill.removeAttribute("title");
    }

    var hostLocked = Boolean(
      c.hasReadyConnection(ctx, device) && (st.hostScreenLocked || st.hostLoginWindow)
    );
    var unsupported =
      !hostLocked &&
      c.hasReadyConnection(ctx, device) &&
      ((st.capabilitiesReceived && !st.capabilities.supports_window_mode) ||
        st.capabilitiesTimedOut);
    if (hostLocked) {
      var lockText = st.hostLoginWindow ? "对端处于登录界面" : "对端已锁屏";
      refs.statusPill.hidden = false;
      refs.statusPill.classList.add("app-picker__pill--warn");
      if (refs.statusPill.textContent !== lockText) refs.statusPill.textContent = lockText;
      refs.statusPill.title = lockText;
    } else if (st.activeApps.length > 0) {
      var openText = "已开 " + st.activeApps.length + " 个独立窗口";
      refs.statusPill.hidden = false;
      refs.statusPill.classList.remove("app-picker__pill--warn");
      if (refs.statusPill.textContent !== openText) refs.statusPill.textContent = openText;
      refs.statusPill.title = openText;
    } else if (unsupported) {
      var warnText = "对端暂不支持单应用模式";
      refs.statusPill.hidden = false;
      refs.statusPill.classList.add("app-picker__pill--warn");
      if (refs.statusPill.textContent !== warnText) refs.statusPill.textContent = warnText;
      refs.statusPill.title = warnText;
    } else {
      refs.statusPill.hidden = true;
      refs.statusPill.removeAttribute("title");
    }

    refs.btnRefresh.disabled = Boolean(st.connecting || st.loading || c.isRefreshInFlight());
    var hasAnyOpen = st.activeApps.length > 0 || st.desiredApps.length > 0;
    refs.btnCloseAll.hidden = !hasAnyOpen;
    refs.btnCloseAll.disabled = Boolean(st.connecting || c.isReadOnly(ctx));
    if (ns._pickerSecurity) {
      ns._pickerSecurity.patchHeaderControl(ctx, refs);
    }
  }

  function buildControlsShell(refs) {
    var controls = ns.el("div", "app-picker__controls");
    var topRow = ns.el("div", "app-picker__controls-row");

    var searchWrap = ns.el("div", "app-picker__search-wrap");
    var searchInput = document.createElement("input");
    searchInput.type = "search";
    searchInput.className = "app-picker__search";
    searchInput.placeholder = "搜索应用名称或 Bundle ID…";
    searchInput.setAttribute("aria-label", "搜索远端应用");
    searchInput.addEventListener("input", function () {
      var c = core();
      c.state.query = searchInput.value || "";
      if (activePickerCtx) renderAppBodyOnly(activePickerCtx);
    });
    searchWrap.appendChild(searchInput);
    topRow.appendChild(searchWrap);

    var ctrlActions = ns.el("div", "app-picker__controls-actions");

    var schemeGroup = ns.el("div", "app-picker__scheme-group");
    schemeGroup.setAttribute("role", "group");
    schemeGroup.setAttribute("aria-label", "窗口采集显示方案");

    var btnPhysical = makeBtn("app-picker__scheme-btn", "物理屏", function () {
      if (activePickerCtx) {
        core().syncDisplayScheme(activePickerCtx, "physical_screen", "切换物理屏直采失败：");
      }
    });
    btnPhysical.title = "物理屏直采：不移动远端窗口位置";
    var btnVirtual = makeBtn("app-picker__scheme-btn", "虚拟屏 2×", function () {
      if (activePickerCtx) {
        core().syncDisplayScheme(activePickerCtx, "virtual_display", "切换虚拟屏隔离失败：");
      }
    });
    btnVirtual.title =
      "虚拟屏隔离（2× HiDPI）：在独立 2× Retina 虚拟屏运行共享窗口，关闭应用窗口后自动移回物理屏";
    schemeGroup.appendChild(btnPhysical);
    schemeGroup.appendChild(btnVirtual);
    ctrlActions.appendChild(schemeGroup);

    var btnRescue = makeBtn(
      "rc-btn rc-btn--secondary app-picker__rescue-btn",
      "移回主屏",
      function () {
        if (activePickerCtx) core().handleRescueWindows(activePickerCtx);
      }
    );
    btnRescue.title = "将虚拟屏中的共享窗口立即移回被控端主物理屏";
    btnRescue.hidden = true;
    ctrlActions.appendChild(btnRescue);

    var btnSettings = ns.el("button", "app-picker__settings-toggle");
    btnSettings.type = "button";
    btnSettings.setAttribute("aria-expanded", "false");
    btnSettings.setAttribute("aria-controls", "appPickerSettingsPanel");
    btnSettings.appendChild(ns.el("span", null, "音频设置"));
    var chev = ns.el("span", "app-picker__settings-chevron");
    chev.appendChild(ns.useIcon("chevron-down", 14));
    btnSettings.appendChild(chev);
    btnSettings.addEventListener("click", function () {
      var c = core();
      c.state.settingsOpen = !c.state.settingsOpen;
      if (activePickerCtx) patchControlsInPlace(activePickerCtx, refs);
    });
    ctrlActions.appendChild(btnSettings);

    topRow.appendChild(ctrlActions);
    controls.appendChild(topRow);

    /* 可折叠音频设置面板 */
    var panel = ns.el("div", "app-picker__settings-panel");
    panel.id = "appPickerSettingsPanel";
    panel.hidden = true;

    /* 1. 单应用音频 */
    var rowAudio = ns.el("div", "app-picker__setting-row");
    var audioInfo = ns.el("div", "app-picker__setting-info");
    var audioLabel = ns.el("label", "app-picker__check");
    var chkAudio = document.createElement("input");
    chkAudio.type = "checkbox";
    chkAudio.addEventListener("change", function () {
      var c = core();
      if (activePickerCtx) {
        var muteHost = c.isReadOnly(activePickerCtx) ? false : c.state.muteHost;
        c.syncAudioConfig(activePickerCtx, Boolean(chkAudio.checked), muteHost, "更新音频设置失败：");
      }
    });
    audioLabel.appendChild(chkAudio);
    audioLabel.appendChild(document.createTextNode("单应用音频"));
    audioInfo.appendChild(audioLabel);
    audioInfo.appendChild(
      ns.el("span", "app-picker__setting-desc", "仅传输已共享应用的音频，随窗口自动接管")
    );
    rowAudio.appendChild(audioInfo);
    panel.appendChild(rowAudio);

    /* 2. 静音远端应用 */
    var rowMute = ns.el("div", "app-picker__setting-row");
    var muteInfo = ns.el("div", "app-picker__setting-info");
    var muteLabel = ns.el("label", "app-picker__check");
    var chkMute = document.createElement("input");
    chkMute.type = "checkbox";
    chkMute.addEventListener("change", function () {
      var c = core();
      if (activePickerCtx) {
        c.syncAudioConfig(activePickerCtx, c.state.audioEnabled, Boolean(chkMute.checked), "更新静音设置失败：");
      }
    });
    muteLabel.appendChild(chkMute);
    muteLabel.appendChild(document.createTextNode("静音远端应用"));
    muteInfo.appendChild(muteLabel);
    muteInfo.appendChild(
      ns.el("span", "app-picker__setting-desc", "使用系统单应用音频分流，不影响远端其他软件声音")
    );
    rowMute.appendChild(muteInfo);
    panel.appendChild(rowMute);

    controls.appendChild(panel);

    refs.searchInput = searchInput;
    refs.schemeGroup = schemeGroup;
    refs.btnSettings = btnSettings;
    refs.btnRescue = btnRescue;
    refs.settingsPanel = panel;
    refs.audioLabel = audioLabel;
    refs.chkAudio = chkAudio;
    refs.muteLabel = muteLabel;
    refs.chkMute = chkMute;
    refs.btnPhysical = btnPhysical;
    refs.btnVirtual = btnVirtual;
    return controls;
  }

  function patchControlsInPlace(ctx, refs) {
    var c = core();
    var st = c.state;
    var device = c.currentDeviceForPicker(ctx);
    var hostLocked = isHostLockedState(ctx, device);
    if (refs.controlsSlot) {
      refs.controlsSlot.hidden = hostLocked;
    }
    if (hostLocked && st.settingsOpen) {
      st.settingsOpen = false;
    }
    if (refs.wasHostLocked && !hostLocked) {
      window.requestAnimationFrame(function () {
        if (!core().state.open || hasBlockingTopModal()) return;
        if (ns._pickerSecurity && ns._pickerSecurity.state.popoverOpen) return;
        if (refs.searchInput && document.contains(refs.searchInput) && !refs.searchInput.disabled && !refs.controlsSlot.hidden) {
          refs.searchInput.focus();
        } else if (refs.dialog && document.contains(refs.dialog)) {
          refs.dialog.focus();
        }
      });
    }
    refs.wasHostLocked = hostLocked;

    var isVirtual = st.displayScheme === "virtual_display";
    var readOnly = Boolean(c.isReadOnly(ctx));
    var busyOrReadOnly = Boolean(st.connecting || readOnly);
    var unsupported = isUnsupportedState(ctx, device);
    var supportsVirtualDisplay =
      st.capabilities ? st.capabilities.supports_window_virtual_display : null;
    var tauriWindowModeReady =
      !ctx.IS_TAURI ||
      Boolean(
        c.hasReadyConnection(ctx, device) &&
          st.capabilitiesReceived &&
          st.capabilities &&
          st.capabilities.supports_window_mode &&
          !st.lastError
      );
    var hideSchemeSwitch = Boolean(
      unsupported || supportsVirtualDisplay === false || !tauriWindowModeReady
    );
    var hasOpenOrOpeningApps = st.activeApps.length > 0 || st.desiredApps.length > 0;

    if (document.activeElement !== refs.searchInput && refs.searchInput.value !== st.query) {
      refs.searchInput.value = st.query;
    }
    if (refs.schemeGroup) {
      refs.schemeGroup.hidden = hideSchemeSwitch;
    }
    refs.btnSettings.disabled = Boolean(st.connecting);
    refs.btnSettings.setAttribute("aria-expanded", st.settingsOpen ? "true" : "false");
    refs.settingsPanel.hidden = !st.settingsOpen;

    refs.btnRescue.hidden = Boolean(hideSchemeSwitch || !isVirtual || !hasOpenOrOpeningApps);
    refs.btnRescue.disabled = busyOrReadOnly;

    refs.chkAudio.checked = Boolean(st.audioEnabled);
    refs.chkAudio.disabled = Boolean(st.connecting);
    refs.audioLabel.classList.toggle("is-disabled", Boolean(st.connecting));

    refs.chkMute.checked = Boolean(st.muteHost);
    refs.chkMute.disabled = busyOrReadOnly;
    refs.muteLabel.classList.toggle("is-disabled", busyOrReadOnly);

    refs.btnPhysical.classList.toggle("is-active", !isVirtual);
    refs.btnPhysical.setAttribute("aria-pressed", !isVirtual ? "true" : "false");
    refs.btnPhysical.disabled = busyOrReadOnly;

    refs.btnVirtual.classList.toggle("is-active", isVirtual);
    refs.btnVirtual.setAttribute("aria-pressed", isVirtual ? "true" : "false");
    refs.btnVirtual.disabled = busyOrReadOnly;
    refs.btnVirtual.title = st.displaySchemeAuto
      ? "虚拟屏隔离（2× HiDPI）：已为 1× 物理屏自动启用，关闭应用窗口后自动移回物理屏"
      : "虚拟屏隔离（2× HiDPI）：在独立 2× Retina 虚拟屏运行共享窗口，关闭应用窗口后自动移回物理屏";
  }

  function renderBannerErrorSlot(ctx) {
    var container = getContainer();
    if (!container) return;
    var slot = container.querySelector(".app-picker__error-slot");
    if (!slot) return;
    var st = core().state;
    clearNode(slot);
    if (!st.bannerError) {
      slot.hidden = true;
      return;
    }
    slot.hidden = false;
    var bannerCls =
      "app-picker__error-banner" +
      (st.bannerKind === "notice" ? " app-picker__error-banner--notice" : "");
    var banner = ns.el("div", bannerCls);
    banner.setAttribute("role", "alert");
    banner.appendChild(ns.el("span", "app-picker__error-text", st.bannerError));

    var rightActions = ns.el("div", "app-picker__error-actions");
    if (st.bannerAction && st.bannerAction.label) {
      var actKind = st.bannerAction.kind;
      var actBtn = makeBtn(
        "rc-btn rc-btn--primary app-picker__error-action-btn",
        st.bannerAction.label,
        function () {
          var targetCtx = ctx || activePickerCtx;
          if (!targetCtx) return;
          if (actKind === "desktop") {
            core().handleEnterFullDesktop(targetCtx);
          } else if (actKind === "restart") {
            core().handleRestartApp(targetCtx);
          } else if (actKind === "retry") {
            core().handleRetryConnect(targetCtx);
          }
        }
      );
      rightActions.appendChild(actBtn);
    }

    var closeBtn = ns.el("button", "app-picker__error-close", "×");
    closeBtn.type = "button";
    closeBtn.setAttribute("aria-label", "关闭提示");
    rightActions.appendChild(closeBtn);
    banner.appendChild(rightActions);
    slot.appendChild(banner);
  }

  function countNormalWindowsForApp(app) {
    var st = core().state;
    var topoCount = 0;
    if (Array.isArray(st.topology)) {
      for (var i = 0; i < st.topology.length; i += 1) {
        var w = st.topology[i];
        if (!w || w.app_id !== app.app_id) continue;
        if (w.is_overlay_preview || w.kind === "popover" || w.kind === "menu") continue;
        topoCount += 1;
      }
    }
    if (topoCount > 0) return topoCount;
    return Number(app.window_count || 0);
  }

  function collectActiveWindowEntries() {
    var c = core();
    var st = c.state;
    var entries = [];
    var seenApps = {};

    if (Array.isArray(st.topology)) {
      for (var i = 0; i < st.topology.length; i += 1) {
        var item = st.topology[i];
        if (!item || !item.app_id) continue;
        if (item.is_overlay_preview || item.kind === "popover" || item.kind === "menu") continue;
        var app = c.findAppById(item.app_id);
        var appName = (app && app.name) || item.app_id;
        var title = String(item.title || "").trim() || appName;
        if (item.state === "minimized") {
          title += " (已最小化)";
        }
        seenApps[item.app_id] = true;
        entries.push({
          key: item.app_id + ":" + String(item.window_id),
          appId: item.app_id,
          windowId: typeof item.window_id === "number" ? item.window_id : null,
          title: title,
          appName: appName
        });
      }
    }

    for (var j = 0; j < st.activeApps.length; j += 1) {
      var aid = st.activeApps[j];
      if (!aid || seenApps[aid]) continue;
      var found = c.findAppById(aid);
      var label = (found && found.name) || aid;
      entries.push({
        key: aid + ":app",
        appId: aid,
        windowId: null,
        title: label,
        appName: label
      });
    }
    return entries;
  }

  function patchActiveWindowsBar(ctx, activeSlot) {
    var c = core();
    var st = c.state;
    var entries = collectActiveWindowEntries();
    if (entries.length === 0 || st.connecting || st.lastError) {
      if (renderedActiveSig !== "") {
        clearNode(activeSlot);
        activeSlot.hidden = true;
        renderedActiveSig = "";
      }
      return;
    }

    var readOnly = Boolean(c.isReadOnly(ctx));
    var sig =
      (readOnly ? "1:" : "0:") +
      entries
        .map(function (e) {
          return e.key + "|" + e.title + "|" + e.appName;
        })
        .join("||");
    if (sig === renderedActiveSig && activeSlot.firstChild) {
      activeSlot.hidden = false;
      return;
    }

    clearNode(activeSlot);
    activeSlot.hidden = false;
    var bar = ns.el("div", "app-picker__active-bar");
    var head = ns.el("div", "app-picker__active-head");
    head.appendChild(
      ns.el("span", "app-picker__active-title", "已打开窗口 (" + entries.length + ")")
    );
    bar.appendChild(head);

    var list = ns.el("div", "app-picker__active-list");
    for (var i = 0; i < entries.length; i += 1) {
      var item = entries[i];
      var wrap = ns.el("div", "app-picker__active-chip-wrap");
      var chipBtn = ns.el("button", "app-picker__active-chip");
      chipBtn.type = "button";
      chipBtn.setAttribute("data-app-id", item.appId);
      if (item.windowId != null) {
        chipBtn.setAttribute("data-window-id", String(item.windowId));
      }
      chipBtn.title =
        item.title === item.appName ? item.title : item.title + " · " + item.appName;
      chipBtn.appendChild(ns.el("span", "app-picker__dot"));
      chipBtn.appendChild(ns.el("span", "app-picker__active-chip-label", item.title));
      if (item.title !== item.appName) {
        chipBtn.appendChild(ns.el("span", "app-picker__active-chip-app", item.appName));
      }
      wrap.appendChild(chipBtn);

      var closeBtn = ns.el("button", "app-picker__active-chip-close", "×");
      closeBtn.type = "button";
      closeBtn.setAttribute("data-app-id", item.appId);
      closeBtn.setAttribute("aria-label", "关闭 " + item.appName);
      closeBtn.title = "关闭 " + item.appName;
      closeBtn.disabled = readOnly;
      wrap.appendChild(closeBtn);
      list.appendChild(wrap);
    }
    bar.appendChild(list);
    activeSlot.appendChild(bar);
    renderedActiveSig = sig;
  }

  function fillIconBox(iconBox, app) {
    var c = core();
    var st = c.state;
    clearNode(iconBox);
    var iconB64 = st.icons[app.app_id];
    if (c.isSafePngBase64(iconB64)) {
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
      st.badges[app.app_id] !== undefined ? st.badges[app.app_id] : app.badge_label;
    if (badgeText && String(badgeText).trim()) {
      var cleanBadge = String(badgeText).trim();
      var badgeEl = ns.el("span", "app-picker__badge", cleanBadge);
      badgeEl.title = cleanBadge;
      iconBox.appendChild(badgeEl);
    }
  }

  function fillTileMeta(meta, app, open, opening) {
    clearNode(meta);
    var winCnt = countNormalWindowsForApp(app);
    if (opening) {
      meta.appendChild(ns.el("span", "app-picker__dot app-picker__dot--opening"));
      meta.appendChild(document.createTextNode("正在打开…"));
    } else if (open) {
      meta.appendChild(ns.el("span", "app-picker__dot"));
      meta.appendChild(
        document.createTextNode(winCnt > 0 ? "已打开 · " + winCnt + " 个窗口" : "已打开")
      );
    } else if (app.is_running) {
      meta.appendChild(ns.el("span", "app-picker__dot"));
      meta.appendChild(document.createTextNode(winCnt > 0 ? winCnt + " 个窗口" : "运行中"));
    } else {
      meta.appendChild(document.createTextNode("点击启动"));
    }
  }

  function buildTileCloseBtn(ctx, app) {
    var c = core();
    var st = c.state;
    var closeBtn = ns.el("button", "app-picker__tile-close", "×");
    closeBtn.type = "button";
    closeBtn.setAttribute("data-app-id", app.app_id);
    closeBtn.setAttribute("aria-label", "关闭 " + (app.name || app.app_id));
    closeBtn.title = "关闭 " + (app.name || app.app_id);
    closeBtn.disabled = Boolean(st.connecting || c.isReadOnly(ctx));
    return closeBtn;
  }

  function buildAppTileWrap(ctx, app) {
    var c = core();
    var st = c.state;
    var open = c.isAppOpen(app.app_id);
    var opening = c.isAppOpening(app.app_id);
    var wrap = ns.el("div", "app-picker__tile-wrap");
    wrap.setAttribute("data-app-id", app.app_id);

    var cls = "app-picker__tile" + (open ? " is-open" : "") + (opening ? " is-opening" : "");
    var tile = ns.el("button", cls);
    tile.type = "button";
    tile.setAttribute("data-app-id", app.app_id);
    tile.title = (app.name || app.app_id) + " (" + app.app_id + ")";
    tile.disabled = Boolean(st.connecting);

    var iconBox = ns.el("div", "app-picker__icon-box");
    fillIconBox(iconBox, app);
    tile.appendChild(iconBox);
    tile.appendChild(ns.el("div", "app-picker__name", app.name || app.app_id));

    var meta = ns.el("div", "app-picker__meta");
    fillTileMeta(meta, app, open, opening);
    tile.appendChild(meta);
    wrap.appendChild(tile);

    if (open) {
      wrap.appendChild(buildTileCloseBtn(ctx, app));
    }
    return wrap;
  }

  function patchTileWrapInPlace(ctx, wrap, app) {
    var c = core();
    var st = c.state;
    var open = c.isAppOpen(app.app_id);
    var opening = c.isAppOpening(app.app_id);
    var tile = wrap.querySelector(".app-picker__tile");
    if (!tile) return;

    tile.classList.toggle("is-open", open);
    tile.classList.toggle("is-opening", opening);
    tile.title = (app.name || app.app_id) + " (" + app.app_id + ")";
    tile.disabled = Boolean(st.connecting);

    var iconBox = tile.querySelector(".app-picker__icon-box");
    if (iconBox) {
      var iconB64 = st.icons[app.app_id];
      var expectedLen = c.isSafePngBase64(iconB64) ? String(iconB64.length) : null;
      var curLen = iconBox.getAttribute("data-icon-len");
      var badgeText =
        st.badges[app.app_id] !== undefined ? st.badges[app.app_id] : app.badge_label;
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

    var existingClose = wrap.querySelector(".app-picker__tile-close");
    if (open && !existingClose) {
      wrap.appendChild(buildTileCloseBtn(ctx, app));
    } else if (open && existingClose) {
      existingClose.disabled = Boolean(st.connecting || c.isReadOnly(ctx));
    } else if (!open && existingClose) {
      wrap.removeChild(existingClose);
    }
  }

  function patchAppIconsInPlace(iconAppIds) {
    var c = core();
    if (!c.state.open || !Array.isArray(iconAppIds) || iconAppIds.length === 0) return;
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
      var app = c.findAppById(id);
      var iconBox = tiles[i].querySelector(".app-picker__icon-box");
      if (app && iconBox) {
        fillIconBox(iconBox, app);
      }
    }
  }

  function getFilteredApps() {
    var st = core().state;
    var q = st.query.trim().toLowerCase();
    return st.apps.filter(function (app) {
      if (!q) return true;
      var name = String(app.name || "").toLowerCase();
      var id = String(app.app_id || "").toLowerCase();
      return name.indexOf(q) !== -1 || id.indexOf(q) !== -1;
    });
  }

  function isHostLockedState(ctx, device) {
    var c = core();
    var st = c.state;
    return Boolean(c.hasReadyConnection(ctx, device) && (st.hostScreenLocked || st.hostLoginWindow));
  }

  function isUnsupportedState(ctx, device) {
    var c = core();
    var st = c.state;
    if (isHostLockedState(ctx, device)) return false;
    if (!ctx.IS_TAURI || !c.hasReadyConnection(ctx, device) || st.apps.length > 0) return false;
    return Boolean(
      (st.capabilitiesReceived && !st.capabilities.supports_window_mode) ||
        st.capabilitiesTimedOut
    );
  }

  function shouldShowGrid(ctx) {
    var c = core();
    var st = c.state;
    var device = c.currentDeviceForPicker(ctx);
    if (st.connecting && !c.hasReadyConnection(ctx, device)) return false;
    if (st.lastError) return false;
    if (isHostLockedState(ctx, device)) return false;
    if (isUnsupportedState(ctx, device)) return false;
    if (
      (ctx.IS_TAURI &&
        c.hasReadyConnection(ctx, device) &&
        !st.capabilitiesReceived &&
        st.apps.length === 0) ||
      (st.loading && st.apps.length === 0)
    ) {
      return false;
    }
    return getFilteredApps().length > 0;
  }

  function tryPatchGridInPlace(ctx, mainSlot) {
    if (!shouldShowGrid(ctx)) return false;
    var st = core().state;
    if (renderedGridQuery !== st.query) return false;
    var grid = mainSlot.querySelector(".app-picker__grid");
    if (!grid) return false;
    var filtered = getFilteredApps();
    var wraps = grid.querySelectorAll(".app-picker__tile-wrap");
    if (wraps.length !== filtered.length) return false;
    for (var i = 0; i < filtered.length; i += 1) {
      if (wraps[i].getAttribute("data-app-id") !== filtered[i].app_id) return false;
    }
    for (var j = 0; j < filtered.length; j += 1) {
      patchTileWrapInPlace(ctx, wraps[j], filtered[j]);
    }
    return true;
  }

  function buildStatusBox(text, actionBtn) {
    var box = ns.el("div", "app-picker__status");
    box.setAttribute("role", "status");
    box.setAttribute("aria-live", "polite");
    box.appendChild(ns.el("div", "app-picker__status-text", text));
    if (actionBtn) {
      var actWrap = ns.el("div", "app-picker__status-actions");
      actWrap.appendChild(actionBtn);
      box.appendChild(actWrap);
    }
    return box;
  }

  function fillMainSlot(ctx, mainSlot) {
    var c = core();
    var st = c.state;
    var device = c.currentDeviceForPicker(ctx);

    if (st.connecting && !c.hasReadyConnection(ctx, device)) {
      renderedGridQuery = null;
      mainSlot.appendChild(buildStatusBox("正在连接并获取远端应用列表…", null));
      return;
    }
    if (st.lastError) {
      renderedGridQuery = null;
      var retryBtn = makeBtn("rc-btn rc-btn--primary", "重新连接", function () {
        c.handleRetryConnect(ctx);
      });
      mainSlot.appendChild(buildStatusBox(st.lastError, retryBtn));
      return;
    }
    if (isHostLockedState(ctx, device) && ns._pickerSecurity) {
      renderedGridQuery = null;
      ns._pickerSecurity.renderUnlockCard(ctx, mainSlot);
      return;
    }
    if (isUnsupportedState(ctx, device)) {
      renderedGridQuery = null;
      var desktopBtn = makeBtn("rc-btn rc-btn--primary", "进入完整桌面", function () {
        c.handleEnterFullDesktop(ctx, device);
      });
      mainSlot.appendChild(
        buildStatusBox(
          "对端暂不支持单应用模式（可能处于锁屏/登录界面或旧版客户端），请点击下方「进入完整桌面」。",
          desktopBtn
        )
      );
      return;
    }
    if (
      (ctx.IS_TAURI &&
        c.hasReadyConnection(ctx, device) &&
        !st.capabilitiesReceived &&
        st.apps.length === 0) ||
      (st.loading && st.apps.length === 0)
    ) {
      renderedGridQuery = null;
      mainSlot.appendChild(buildStatusBox("正在获取远端应用列表…", null));
      return;
    }

    var q = st.query.trim();
    var filtered = getFilteredApps();
    if (filtered.length === 0) {
      renderedGridQuery = null;
      mainSlot.appendChild(
        buildStatusBox(
          q ? "未找到匹配「" + q + "」的应用" : "暂无可拉取的应用，点击「刷新列表」重试",
          null
        )
      );
      return;
    }

    var grid = ns.el("div", "app-picker__grid");
    for (var i = 0; i < filtered.length; i += 1) {
      grid.appendChild(buildAppTileWrap(ctx, filtered[i]));
    }
    renderedGridQuery = st.query;
    mainSlot.appendChild(grid);
  }

  function hasActive1xNormalWindow(topology) {
    if (!Array.isArray(topology) || topology.length === 0) return false;
    for (var i = 0; i < topology.length; i += 1) {
      var w = topology[i];
      if (!w || typeof w !== "object") continue;
      if (String(w.state || "").toLowerCase() !== "normal") continue;
      if (typeof w.scale_factor === "number" && w.scale_factor > 0 && w.scale_factor <= 110) {
        return true;
      }
    }
    return false;
  }

  function patchHiDpiHintSlot(ctx, slot) {
    if (!slot) return;
    var c = core();
    var st = c.state;
    var device = c.currentDeviceForPicker(ctx);
    var dpr = Number(window.devicePixelRatio || 1);
    var hintKey = c.currentHintKey(st);
    var isHost1xDisplay =
      st.hostDisplayHidpi === false || hasActive1xNormalWindow(st.topology);
    var supportsWindowMode =
      !ctx.IS_TAURI ||
      Boolean(st.capabilitiesReceived && st.capabilities && st.capabilities.supports_window_mode);
    var virtualDisplayAllowed =
      !st.capabilities || st.capabilities.supports_window_virtual_display !== false;
    var shouldShow = Boolean(
      dpr >= 1.5 &&
        st.displayScheme === "physical_screen" &&
        !c.isReadOnly(ctx) &&
        !st.connecting &&
        !st.lastError &&
        !isHostLockedState(ctx, device) &&
        !isUnsupportedState(ctx, device) &&
        supportsWindowMode &&
        virtualDisplayAllowed &&
        isHost1xDisplay &&
        st.dismissed1xHintKey !== hintKey
    );
    if (!shouldShow) {
      if (!slot.hidden) {
        slot.hidden = true;
        slot.removeAttribute("data-hidpi-sig");
        clearNode(slot);
      }
      return;
    }
    slot.hidden = false;
    var sig = hintKey + "|" + (st.connecting ? "1" : "0");
    if (slot.getAttribute("data-hidpi-sig") === sig && slot.childElementCount > 0) {
      return;
    }
    slot.setAttribute("data-hidpi-sig", sig);
    clearNode(slot);

    var lead = ns.el("div", "app-picker__hidpi-lead");
    var ico = ns.useIcon("monitor", 16);
    ico.classList.add("app-picker__hidpi-icon");
    lead.appendChild(ico);
    lead.appendChild(
      ns.el(
        "span",
        "app-picker__hidpi-text",
        "被控端当前为 1× 非 HiDPI 显示器，切换 2× 虚拟屏可显著提升文字清晰度"
      )
    );
    slot.appendChild(lead);

    var actions = ns.el("div", "app-picker__hidpi-actions");
    var switchBtn = makeBtn(
      "rc-btn rc-btn--secondary app-picker__hidpi-btn",
      "一键切换 2× 清晰模式",
      function () {
        if (activePickerCtx) {
          core().syncDisplayScheme(activePickerCtx, "virtual_display", "切换虚拟屏隔离失败：");
        }
      }
    );
    actions.appendChild(switchBtn);

    var dismissBtn = ns.el("button", "rc-btn rc-btn--ghost app-picker__hidpi-close");
    dismissBtn.type = "button";
    dismissBtn.setAttribute("aria-label", "关闭提示");
    dismissBtn.title = "暂不提示";
    dismissBtn.appendChild(ns.useIcon("x", 14));
    dismissBtn.addEventListener("click", function () {
      if (activePickerCtx) core().dismiss1xHiDpiHint(activePickerCtx);
    });
    actions.appendChild(dismissBtn);
    slot.appendChild(actions);
  }

  function renderAppBodyOnly(ctx) {
    var container = getContainer();
    if (!container || !core().state.open) return;
    var dialog = container.querySelector(".app-picker__dialog");
    var refs = dialog && dialog._rcRefs;
    if (!refs) {
      renderPicker(ctx);
      return;
    }
    patchHiDpiHintSlot(ctx, refs.hidpiHintSlot);
    patchActiveWindowsBar(ctx, refs.activeSlot);
    var device = core().currentDeviceForPicker(ctx);
    if (
      isHostLockedState(ctx, device) &&
      ns._pickerSecurity &&
      ns._pickerSecurity.tryPatchUnlockCardInPlace(ctx, refs.mainSlot)
    ) {
      return;
    }
    if (!tryPatchGridInPlace(ctx, refs.mainSlot)) {
      clearNode(refs.mainSlot);
      fillMainSlot(ctx, refs.mainSlot);
    }
  }

  function renderPicker(ctx) {
    var container = getContainer();
    if (!container) return;
    ensureContainerListeners(ctx);
    var st = core().state;
    if (!st.open) {
      container.hidden = true;
      renderedGridQuery = null;
      renderedActiveSig = null;
      clearNode(container);
      return;
    }
    container.hidden = false;

    var dialog = container.querySelector(".app-picker__dialog");
    var refs = dialog && dialog._rcRefs;
    if (!dialog || !refs) {
      clearNode(container);
      renderedGridQuery = null;
      renderedActiveSig = null;
      refs = {};
      dialog = ns.el("div", "app-picker__dialog");
      dialog.tabIndex = -1;
      dialog._rcRefs = refs;

      var headSlot = ns.el("div", "app-picker__head-slot");
      headSlot.appendChild(buildHeaderShell(refs));
      dialog.appendChild(headSlot);

      var controlsSlot = ns.el("div", "app-picker__controls-slot");
      controlsSlot.appendChild(buildControlsShell(refs));
      dialog.appendChild(controlsSlot);

      var errorSlot = ns.el("div", "app-picker__error-slot");
      errorSlot.hidden = true;
      dialog.appendChild(errorSlot);

      var bodyEl = ns.el("div", "app-picker__body");
      var hidpiHintSlot = ns.el("div", "app-picker__hidpi-hint");
      hidpiHintSlot.setAttribute("role", "status");
      hidpiHintSlot.hidden = true;
      var activeSlot = ns.el("div", "app-picker__active-slot");
      activeSlot.hidden = true;
      var mainSlot = ns.el("div", "app-picker__main-slot");
      bodyEl.appendChild(hidpiHintSlot);
      bodyEl.appendChild(activeSlot);
      bodyEl.appendChild(mainSlot);
      dialog.appendChild(bodyEl);

      refs.dialog = dialog;
      refs.controlsSlot = controlsSlot;
      refs.wasHostLocked = false;
      refs.hidpiHintSlot = hidpiHintSlot;
      refs.activeSlot = activeSlot;
      refs.mainSlot = mainSlot;
      container.appendChild(dialog);

      patchHeaderInPlace(ctx, refs);
      patchControlsInPlace(ctx, refs);
      renderBannerErrorSlot(ctx);
      patchHiDpiHintSlot(ctx, refs.hidpiHintSlot);
      patchActiveWindowsBar(ctx, refs.activeSlot);
      fillMainSlot(ctx, refs.mainSlot);

      window.requestAnimationFrame(function () {
        if (
          core().state.open &&
          !isHostLockedState(ctx, core().currentDeviceForPicker(ctx)) &&
          refs.searchInput &&
          document.contains(refs.searchInput)
        ) {
          refs.searchInput.focus();
        }
      });
      return;
    }

    patchHeaderInPlace(ctx, refs);
    patchControlsInPlace(ctx, refs);
    renderBannerErrorSlot(ctx);
    patchHiDpiHintSlot(ctx, refs.hidpiHintSlot);
    patchActiveWindowsBar(ctx, refs.activeSlot);
    var device = core().currentDeviceForPicker(ctx);
    if (
      isHostLockedState(ctx, device) &&
      ns._pickerSecurity &&
      ns._pickerSecurity.tryPatchUnlockCardInPlace(ctx, refs.mainSlot)
    ) {
      return;
    }
    if (!tryPatchGridInPlace(ctx, refs.mainSlot)) {
      clearNode(refs.mainSlot);
      fillMainSlot(ctx, refs.mainSlot);
    }
  }

  function syncExternalWindowModeBadges(ctx) {
    if (!ctx) return;
    var c = core();
    if (!c) return;
    var p1Device = ns.findDevice(ctx, ctx.state.deviceId);
    var p1Count = p1Device ? c.getActiveAppWindowCountForDevice(ctx, p1Device) : 0;
    var p1Btn = document.getElementById("btnP1AppWindows");
    if (p1Btn) {
      var labelEl = p1Btn.querySelector(".p1__tool-label");
      var nextText = p1Count > 0 ? "应用窗口 (" + p1Count + ")" : "应用窗口";
      if (labelEl && labelEl.textContent !== nextText) {
        labelEl.textContent = nextText;
      }
      p1Btn.classList.toggle("is-active-tool", p1Count > 0);
    }

    if (ctx.state.route === "p1" && typeof ns.renderP1Banner === "function") {
      ns.renderP1Banner(ctx, p1Device);
    }
    if (typeof ns.renderP2SessionBar === "function") {
      ns.renderP2SessionBar(ctx);
    }
  }

  ns._pickerRender = {
    ensureContainerListeners: ensureContainerListeners,
    renderPicker: renderPicker,
    renderBannerErrorSlot: renderBannerErrorSlot,
    patchAppIconsInPlace: patchAppIconsInPlace,
    syncExternalWindowModeBadges: syncExternalWindowModeBadges
  };
})();
