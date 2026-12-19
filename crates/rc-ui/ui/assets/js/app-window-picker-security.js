/* app-window-picker-security.js —— 应用窗口安全状态气泡（对齐远程桌面）与本人锁屏密码直接解锁卡片 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  var PRIVACY_PRESETS = [
    { id: "preset-1", label: "守护深蓝" },
    { id: "preset-2", label: "深邃星空" },
    { id: "preset-3", label: "静谧森绿" },
    { id: "preset-4", label: "极光紫夜" },
    { id: "preset-5", label: "极简石墨" },
    { id: "preset-6", label: "纯黑防窥" }
  ];

  var secState = {
    popoverOpen: false,
    stylePanelOpen: false,
    savedPrivacyMode: "off",
    savedPrivacyPreset: "preset-1",
    customImageDataUrl: "",
    hasSavedPassword: false,
    unlockPrivacyDefaultInit: false,
    unlockEnablePrivacyAfter: false,
    unlockRemember: false,
    unlockSubmitting: false,
    unlockError: "",
    unlockCooldownUntil: 0,
    unlockCooldownTimer: null,
    pendingFocusPassword: false,
    pendingOpenStylePanel: false,
    loadConfigSeq: 0
  };

  function pickerCore() {
    return ns._picker;
  }

  function resolvePickerSessionId(ctx, c) {
    if (ns._pickerMulti && typeof ns._pickerMulti.resolvePickerSessionId === "function") {
      var dev = c && typeof c.currentDeviceForPicker === "function" ? c.currentDeviceForPicker(ctx) : null;
      return ns._pickerMulti.resolvePickerSessionId(ctx, c && c.state, dev);
    }
    if (c && c.state && Number.isInteger(Number(c.state.sessionId)) && Number(c.state.sessionId) > 0) {
      return Number(c.state.sessionId);
    }
    return null;
  }

  function isStaleSecurityReq(ctx, reqGen, targetSid) {
    if (typeof ns.getAppWindowPickerGen === "function" && reqGen !== ns.getAppWindowPickerGen()) {
      return true;
    }
    return Boolean(targetSid && resolvePickerSessionId(ctx, pickerCore()) !== targetSid);
  }

  function normPrivacyMode(raw) {
    return raw === "privacy" || raw === "black" ? raw : "off";
  }

  function normPrivacyPreset(raw) {
    var s = String(raw || "").trim();
    if (s === "custom") return "custom";
    for (var i = 0; i < PRIVACY_PRESETS.length; i += 1) {
      if (PRIVACY_PRESETS[i].id === s) return s;
    }
    return "preset-1";
  }

  function clearCooldownTimer() {
    if (secState.unlockCooldownTimer !== null) {
      window.clearInterval(secState.unlockCooldownTimer);
      secState.unlockCooldownTimer = null;
    }
  }

  function remainingCooldownSecs() {
    var rem = Math.ceil((secState.unlockCooldownUntil - Date.now()) / 1000);
    return rem > 0 ? rem : 0;
  }

  function startCooldown(ctx, secs) {
    clearCooldownTimer();
    var s = Number(secs || 0);
    if (!Number.isFinite(s) || s <= 0) {
      secState.unlockCooldownUntil = 0;
      return;
    }
    secState.unlockCooldownUntil = Date.now() + s * 1000;
    secState.unlockCooldownTimer = window.setInterval(function () {
      if (remainingCooldownSecs() <= 0) {
        clearCooldownTimer();
        secState.unlockCooldownUntil = 0;
      }
      if (ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") {
        ns._pickerRender.renderPicker(ctx);
      }
    }, 500);
  }

  function compressImageFileToDataUrl(file, cb) {
    ns._pickerMulti.compressImageFileToDataUrl(file, cb);
  }

  function loadSecurityConfig(ctx) {
    if (!ctx || !ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.windowModeGetSecurityConfig !== "function") {
      return;
    }
    var c0 = pickerCore();
    var reqSid = resolvePickerSessionId(ctx, c0);
    var reqGen = typeof ns.getAppWindowPickerGen === "function" ? ns.getAppWindowPickerGen() : 0;
    secState.loadConfigSeq += 1;
    var reqSeq = secState.loadConfigSeq;
    ctx.Bridge.windowModeGetSecurityConfig(reqSid)
      .then(function (cfg) {
        if (reqSeq !== secState.loadConfigSeq || isStaleSecurityReq(ctx, reqGen, reqSid)) return;
        if (!cfg || typeof cfg !== "object") return;
        secState.savedPrivacyMode = normPrivacyMode(cfg.savedPrivacyMode);
        secState.savedPrivacyPreset = normPrivacyPreset(cfg.savedPrivacyPreset);
        secState.customImageDataUrl = typeof cfg.customImageDataUrl === "string" ? cfg.customImageDataUrl : "";
        secState.hasSavedPassword = Boolean(cfg.hasSavedPassword);
        if (!secState.unlockPrivacyDefaultInit) {
          secState.unlockPrivacyDefaultInit = true;
          secState.unlockEnablePrivacyAfter = secState.savedPrivacyMode !== "off";
        }
        var c = pickerCore();
        if (c && c.state) {
          if (typeof cfg.savedLockOnExit === "boolean") c.state.lockOnExit = cfg.savedLockOnExit;
          if (typeof cfg.savedRestoreAudioOnExit === "boolean") {
            c.state.hostRestoreAudioOnExit = cfg.savedRestoreAudioOnExit;
          }
          if (c.state.open && ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") {
            ns._pickerRender.renderPicker(ctx);
          }
        }
      })
      .catch(function () {});
  }

  function applyPrivacyModeFromPicker(ctx, mode, preset, customDataUrl) {
    var c = pickerCore();
    if (!c) return;
    if (c.isReadOnly(ctx)) {
      ns.toast(ctx, "观看模式下不可修改被控端防窥隐私设置");
      return;
    }
    var normMode = normPrivacyMode(mode);
    var effPreset = normPrivacyPreset(preset || c.state.privacyPreset || secState.savedPrivacyPreset);
    var prevMode = c.state.privacyMode;
    var prevPreset = c.state.privacyPreset;
    var prevSavedMode = secState.savedPrivacyMode;
    var prevSavedPreset = secState.savedPrivacyPreset;
    var prevUnlockPrivAfter = secState.unlockEnablePrivacyAfter;
    var prevCustomImage = secState.customImageDataUrl;
    c.state.privacyMode = normMode;
    c.state.privacyPreset = effPreset;
    secState.savedPrivacyMode = normMode;
    secState.savedPrivacyPreset = effPreset;
    secState.unlockEnablePrivacyAfter = normMode !== "off";
    if (customDataUrl) secState.customImageDataUrl = customDataUrl;
    if (ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") {
      ns._pickerRender.renderPicker(ctx);
    }
    if (!ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.setSessionPrivacyMode !== "function") {
      ns.toast(ctx, normMode === "privacy" ? "已开启隐私屏保" : normMode === "black" ? "已开启黑屏防窥" : "已关闭防窥模式");
      return;
    }
    var targetSid = resolvePickerSessionId(ctx, c);
    var reqGen = typeof ns.getAppWindowPickerGen === "function" ? ns.getAppWindowPickerGen() : 0;
    ctx.Bridge.setSessionPrivacyMode(
      normMode,
      effPreset,
      effPreset === "custom" ? (customDataUrl || secState.customImageDataUrl || null) : null,
      true,
      targetSid
    )
      .then(function () {
        if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
        ns.toast(
          ctx,
          normMode === "privacy"
            ? "已开启被控端隐私屏保"
            : normMode === "black"
              ? "已开启被控端黑屏防窥"
              : "已关闭被控端防窥模式"
        );
      })
      .catch(function (err) {
        if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
        c.state.privacyMode = prevMode;
        c.state.privacyPreset = prevPreset;
        secState.savedPrivacyMode = prevSavedMode;
        secState.savedPrivacyPreset = prevSavedPreset;
        secState.unlockEnablePrivacyAfter = prevUnlockPrivAfter;
        secState.customImageDataUrl = prevCustomImage;
        if (ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") {
          ns._pickerRender.renderPicker(ctx);
        }
        ns.toast(ctx, "设置防窥模式失败：" + String(err || "未知错误"));
      });
  }

  function applyHostMuteFromPicker(ctx, muted) {
    var c = pickerCore();
    if (!c) return;
    if (c.isReadOnly(ctx)) {
      ns.toast(ctx, "观看模式下不可修改被控端静音状态");
      return;
    }
    var prev = Boolean(c.state.hostSystemMuted);
    c.state.hostSystemMuted = Boolean(muted);
    if (ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") {
      ns._pickerRender.renderPicker(ctx);
    }
    if (!ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.setSessionHostMute !== "function") {
      ns.toast(ctx, muted ? "已开启被控端静音运行" : "已恢复被控端本机外放");
      return;
    }
    var targetSid = resolvePickerSessionId(ctx, c);
    var reqGen = typeof ns.getAppWindowPickerGen === "function" ? ns.getAppWindowPickerGen() : 0;
    ctx.Bridge.setSessionHostMute(
      Boolean(muted),
      Boolean(c.state.hostRestoreAudioOnExit),
      true,
      targetSid
    )
      .then(function () {
        if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
        ns.toast(ctx, muted ? "已开启被控端静音运行" : "已恢复被控端本机外放");
      })
      .catch(function (err) {
        if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
        c.state.hostSystemMuted = prev;
        if (ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") {
          ns._pickerRender.renderPicker(ctx);
        }
        ns.toast(ctx, "设置被控端静音失败：" + String(err || "未知错误"));
      });
  }

  function applyLockOnExitFromPicker(ctx, enabled) {
    var c = pickerCore();
    if (!c) return;
    if (c.isReadOnly(ctx)) {
      ns.toast(ctx, "观看模式下不可修改断开自动锁屏设置");
      return;
    }
    var prev = Boolean(c.state.lockOnExit);
    c.state.lockOnExit = Boolean(enabled);
    if (ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") {
      ns._pickerRender.renderPicker(ctx);
    }
    if (!ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.windowModeSetLockOnExit !== "function") {
      ns.toast(ctx, enabled ? "已开启断开后自动锁屏" : "已关闭断开后自动锁屏");
      return;
    }
    var targetSid = resolvePickerSessionId(ctx, c);
    var reqGen = typeof ns.getAppWindowPickerGen === "function" ? ns.getAppWindowPickerGen() : 0;
    ctx.Bridge.windowModeSetLockOnExit(Boolean(enabled), targetSid)
      .then(function () {
        if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
        ns.toast(ctx, enabled ? "已开启远程结束后被控端自动锁屏" : "已关闭远程结束后被控端自动锁屏");
      })
      .catch(function (err) {
        if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
        c.state.lockOnExit = prev;
        if (ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") {
          ns._pickerRender.renderPicker(ctx);
        }
        ns.toast(ctx, "保存断开自动锁屏设置失败：" + String(err || "未知错误"));
      });
  }

  function lockRemoteNowFromPicker(ctx) {
    var c = pickerCore();
    if (!c) return;
    if (c.isReadOnly(ctx)) {
      ns.toast(ctx, "观看模式下无法锁定被控端");
      return;
    }
    if (!ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.sessionCommand !== "function") {
      ns.toast(ctx, "锁屏指令将在远控连接后生效");
      return;
    }
    var targetSid = resolvePickerSessionId(ctx, c);
    if (!targetSid) {
      ns.toast(ctx, "当前无活动远控会话");
      return;
    }
    var reqGen = typeof ns.getAppWindowPickerGen === "function" ? ns.getAppWindowPickerGen() : 0;
    ctx.Bridge.sessionCommand({ type: "lock_remote_screen" }, targetSid)
      .then(function () {
        if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
        secState.popoverOpen = false;
        secState.stylePanelOpen = false;
        ns.toast(ctx, "已发送锁屏指令至被控端");
        if (ns._pickerRender && typeof ns._pickerRender.renderPicker === "function") {
          ns._pickerRender.renderPicker(ctx);
        }
      })
      .catch(function (err) {
        if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
        ns.toast(ctx, "发送锁屏指令失败：" + String(err || "未知错误"));
      });
  }

  function submitDesktopUnlock(ctx, password, username) {
    var c = pickerCore();
    if (!c || secState.unlockSubmitting) return;
    if (remainingCooldownSecs() > 0) {
      secState.unlockError = "请等待 " + remainingCooldownSecs() + " 秒后再试";
      if (ns._pickerRender) ns._pickerRender.renderPicker(ctx);
      return;
    }
    if (!password) {
      secState.unlockError = "请输入被控端系统登录密码";
      if (ns._pickerRender) ns._pickerRender.renderPicker(ctx);
      return;
    }
    if (!ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.windowModeUnlockDesktop !== "function") {
      ns.toast(ctx, "浏览器预览模式：已模拟解锁桌面");
      c.state.hostScreenLocked = false;
      c.state.hostLoginWindow = false;
      if (ns._pickerRender) ns._pickerRender.renderPicker(ctx);
      return;
    }
    secState.unlockSubmitting = true;
    secState.unlockError = "";
    if (ns._pickerRender) ns._pickerRender.renderPicker(ctx);

    var targetMode = secState.savedPrivacyMode === "black" ? "black" : "privacy";
    var targetSid = resolvePickerSessionId(ctx, c);
    var reqGen = typeof ns.getAppWindowPickerGen === "function" ? ns.getAppWindowPickerGen() : 0;
    ctx.Bridge.windowModeUnlockDesktop(
      password,
      username || null,
      Boolean(secState.unlockRemember),
      Boolean(secState.unlockEnablePrivacyAfter),
      secState.unlockEnablePrivacyAfter ? targetMode : null,
      targetSid
    ).catch(function (err) {
      if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
      secState.unlockSubmitting = false;
      secState.unlockError = String(err || "提交解锁请求失败");
      if (ns._pickerRender) ns._pickerRender.renderPicker(ctx);
    });
  }

  function submitSavedPasswordUnlock(ctx, username) {
    var c = pickerCore();
    if (!c || secState.unlockSubmitting) return;
    if (!ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.windowModeUnlockDesktopWithSavedPassword !== "function") {
      return;
    }
    secState.unlockSubmitting = true;
    secState.unlockError = "";
    if (ns._pickerRender) ns._pickerRender.renderPicker(ctx);

    var targetMode = secState.savedPrivacyMode === "black" ? "black" : "privacy";
    var targetSid = resolvePickerSessionId(ctx, c);
    var reqGen = typeof ns.getAppWindowPickerGen === "function" ? ns.getAppWindowPickerGen() : 0;
    ctx.Bridge.windowModeUnlockDesktopWithSavedPassword(
      username || null,
      Boolean(secState.unlockEnablePrivacyAfter),
      secState.unlockEnablePrivacyAfter ? targetMode : null,
      targetSid
    )
      .then(function (submitted) {
        if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
        if (!submitted) {
          secState.unlockSubmitting = false;
          secState.hasSavedPassword = false;
          secState.unlockError = "本机钥匙串中暂无此设备的已保存密码，请手动输入";
          if (ns._pickerRender) ns._pickerRender.renderPicker(ctx);
        }
      })
      .catch(function (err) {
        if (isStaleSecurityReq(ctx, reqGen, targetSid)) return;
        secState.unlockSubmitting = false;
        secState.unlockError = String(err || "读取钥匙串密码失败");
        if (ns._pickerRender) ns._pickerRender.renderPicker(ctx);
      });
  }

  /* ── 1:1 对齐远程桌面 S1/S2 的「安全状态」盾按钮与毛玻璃弹层 ── */
  function buildSecurityHeaderControl(refs, getCtx) {
    var wrap = ns.el("div", "app-picker__sec-wrap");
    var btn = ns.el("button", "rc-btn rc-btn--ghost app-picker__sec-btn");
    btn.type = "button";
    btn.setAttribute("aria-haspopup", "dialog");
    btn.setAttribute("aria-expanded", "false");
    btn.setAttribute("aria-label", "安全状态");
    btn.title = "安全状态";
    var ico = ns.useIcon("shield", 18);
    var dot = ns.el("span", "app-picker__sec-dot");
    dot.setAttribute("aria-hidden", "true");
    dot.hidden = true;
    btn.appendChild(ico);
    btn.appendChild(dot);

    btn.addEventListener("click", function (e) {
      e.stopPropagation();
      secState.popoverOpen = !secState.popoverOpen;
      if (!secState.popoverOpen) secState.stylePanelOpen = false;
      var ctx = getCtx();
      if (ctx) {
        if (secState.popoverOpen) loadSecurityConfig(ctx);
        if (ns._pickerRender) ns._pickerRender.renderPicker(ctx);
      }
    });

    var pop = ns.el("section", "app-picker__sec-popover");
    pop.setAttribute("role", "dialog");
    pop.setAttribute("aria-label", "安全状态");
    pop.hidden = true;
    pop.addEventListener("click", function (e) { e.stopPropagation(); });

    var arrow = ns.el("span", "app-picker__sec-arrow");
    arrow.setAttribute("aria-hidden", "true");
    var popBody = ns.el("div", "app-picker__sec-popover-body");
    pop.appendChild(arrow);
    pop.appendChild(popBody);

    wrap.appendChild(btn);
    wrap.appendChild(pop);
    refs.secWrap = wrap;
    refs.secBtn = btn;
    refs.secDot = dot;
    refs.secPopover = pop;
    refs.secPopoverBody = popBody;
    return wrap;
  }

  function renderSecurityPopoverContent(ctx, popBody) {
    var c = pickerCore();
    if (!c) return;
    var st = c.state;
    var readOnly = c.isReadOnly(ctx);
    var pMode = normPrivacyMode(st.privacyMode);
    var lockOn = Boolean(st.lockOnExit);
    var hostMuted = Boolean(st.hostSystemMuted);
    var popSig = [
      readOnly ? "1" : "0",
      st.connecting ? "1" : "0",
      pMode,
      normPrivacyPreset(st.privacyPreset || secState.savedPrivacyPreset),
      lockOn ? "1" : "0",
      hostMuted ? "1" : "0",
      st.hostRestoreAudioOnExit ? "1" : "0",
      String(st.transportLabel || ""),
      String(st.peerFingerprint || ""),
      secState.stylePanelOpen ? "1" : "0",
      String(secState.customImageDataUrl ? secState.customImageDataUrl.length : 0)
    ].join("|");
    if (popBody.getAttribute("data-sec-pop-sig") === popSig && popBody.childElementCount > 0) {
      return;
    }
    popBody.setAttribute("data-sec-pop-sig", popSig);
    while (popBody.firstChild) popBody.removeChild(popBody.firstChild);
    var needsAttention = pMode === "off" && !lockOn;

    var head = ns.el("div", "app-picker__sec-head");
    head.appendChild(ns.el("h4", "app-picker__sec-title", "安全状态"));
    if (needsAttention) {
      var warnPill = ns.el("span", "pill pill--warning app-picker__sec-warn");
      warnPill.appendChild(ns.useIcon("triangle-alert", 14));
      warnPill.appendChild(ns.el("span", null, "需关注"));
      head.appendChild(warnPill);
    }
    popBody.appendChild(head);
    popBody.appendChild(ns.el("div", "app-picker__sec-divider"));

    /* 1. 防窥模式（对齐 S2：18px 行首图标 + 统一 .rc-select + 缩进说明与屏保样式） */
    var rowPriv = ns.el("div", "app-picker__sec-row");
    var privIco = ns.useIcon("monitor", 18);
    privIco.classList.add("app-picker__sec-icon");
    rowPriv.appendChild(privIco);
    rowPriv.appendChild(ns.el("span", "app-picker__sec-label", "防窥模式"));

    var privCtrl = ns.el("div", "app-picker__sec-control");
    var selectWrap = ns.el("label", "rc-select app-picker__sec-select");
    var sel = document.createElement("select");
    sel.setAttribute("aria-label", "防窥模式");
    sel.disabled = readOnly || Boolean(st.connecting);
    [
      ["privacy", "隐私屏保"],
      ["black", "黑屏"],
      ["off", "关闭"]
    ].forEach(function (pair) {
      var opt = document.createElement("option");
      opt.value = pair[0];
      opt.textContent = pair[1];
      if (pair[0] === pMode) opt.selected = true;
      sel.appendChild(opt);
    });
    sel.addEventListener("change", function () {
      applyPrivacyModeFromPicker(ctx, sel.value, st.privacyPreset || secState.savedPrivacyPreset, null);
    });
    var chevIco = ns.useIcon("chevron-down", 14);
    chevIco.classList.add("rc-icon");
    selectWrap.appendChild(sel);
    selectWrap.appendChild(chevIco);
    privCtrl.appendChild(selectWrap);
    rowPriv.appendChild(privCtrl);
    popBody.appendChild(rowPriv);

    var descText =
      pMode === "privacy"
        ? "被控端屏幕已防护，遮挡屏幕内容"
        : pMode === "black"
          ? "被控端已黑屏，防止周围窥视"
          : "被控端屏幕内容当前可见";
    var privDescRow = ns.el("div", "app-picker__sec-desc-row");
    privDescRow.appendChild(ns.el("span", "app-picker__sec-desc", descText));
    var styleToggle = ns.el(
      "button",
      "app-picker__sec-link",
      secState.stylePanelOpen ? "收起样式" : "屏保样式…"
    );
    styleToggle.type = "button";
    styleToggle.disabled = readOnly || Boolean(st.connecting);
    styleToggle.addEventListener("click", function () {
      secState.stylePanelOpen = !secState.stylePanelOpen;
      renderSecurityPopoverContent(ctx, popBody);
    });
    privDescRow.appendChild(styleToggle);
    popBody.appendChild(privDescRow);

    if (secState.stylePanelOpen) {
      var styleBox = ns.el("div", "app-picker__sec-styles");
      var curPreset = normPrivacyPreset(st.privacyPreset || secState.savedPrivacyPreset);
      var swatchGrid = ns.el("div", "app-picker__sec-swatches");
      PRIVACY_PRESETS.forEach(function (item) {
        var sw = ns.el(
          "button",
          "app-picker__sec-swatch app-picker__sec-swatch--" +
            item.id +
            (curPreset === item.id ? " is-selected" : ""),
          item.label
        );
        sw.type = "button";
        sw.disabled = readOnly || Boolean(st.connecting);
        sw.addEventListener("click", function () {
          applyPrivacyModeFromPicker(ctx, "privacy", item.id, null);
        });
        swatchGrid.appendChild(sw);
      });
      styleBox.appendChild(swatchGrid);

      var customRow = ns.el("div", "app-picker__sec-custom-row");
      var fileInput = document.createElement("input");
      fileInput.type = "file";
      fileInput.accept = "image/png,image/jpeg,image/webp";
      fileInput.hidden = true;
      fileInput.addEventListener("change", function () {
        var file = fileInput.files && fileInput.files[0];
        if (!file) return;
        var reqGen = typeof ns.getAppWindowPickerGen === "function" ? ns.getAppWindowPickerGen() : 0;
        var reqSid = resolvePickerSessionId(ctx, pickerCore());
        compressImageFileToDataUrl(file, function (err, dataUrl) {
          if (isStaleSecurityReq(ctx, reqGen, reqSid)) return;
          if (err || !dataUrl) {
            ns.toast(ctx, err || "处理自定义屏保图片失败");
            return;
          }
          secState.customImageDataUrl = dataUrl;
          applyPrivacyModeFromPicker(ctx, "privacy", "custom", dataUrl);
        });
      });
      var uploadBtn = ns.el("button", "rc-btn rc-btn--secondary app-picker__sec-mini-btn");
      uploadBtn.type = "button";
      uploadBtn.disabled = readOnly || Boolean(st.connecting);
      uploadBtn.appendChild(ns.useIcon("image", 14));
      uploadBtn.appendChild(ns.el("span", null, "自定义图片"));
      uploadBtn.addEventListener("click", function () {
        fileInput.value = "";
        fileInput.click();
      });
      customRow.appendChild(uploadBtn);
      if (secState.customImageDataUrl) {
        var useCustomBtn = ns.el(
          "button",
          "rc-btn rc-btn--secondary app-picker__sec-mini-btn" + (curPreset === "custom" ? " is-active" : ""),
          "使用已存图片"
        );
        useCustomBtn.type = "button";
        useCustomBtn.disabled = readOnly || Boolean(st.connecting);
        useCustomBtn.addEventListener("click", function () {
          applyPrivacyModeFromPicker(ctx, "privacy", "custom", secState.customImageDataUrl);
        });
        customRow.appendChild(useCustomBtn);
      }
      customRow.appendChild(fileInput);
      styleBox.appendChild(customRow);
      popBody.appendChild(styleBox);
    }

    /* 2. 被控静音（对齐 S2：18px 行首图标 + 状态文案 + 40×24 .rc-switch） */
    var rowMute = ns.el("div", "app-picker__sec-row");
    var muteIco = ns.useIcon("volume-x", 18);
    muteIco.classList.add("app-picker__sec-icon");
    rowMute.appendChild(muteIco);
    rowMute.appendChild(ns.el("span", "app-picker__sec-label", "被控静音"));
    rowMute.appendChild(ns.el("span", "app-picker__sec-val", hostMuted ? "已静音" : "已外放"));
    var muteCtrl = ns.el("div", "app-picker__sec-control");
    var muteSwitch = ns.el("label", "rc-switch");
    var chkMute = document.createElement("input");
    chkMute.type = "checkbox";
    chkMute.setAttribute("aria-label", "被控静音");
    chkMute.checked = hostMuted;
    chkMute.disabled = readOnly || Boolean(st.connecting);
    chkMute.addEventListener("change", function () {
      applyHostMuteFromPicker(ctx, Boolean(chkMute.checked));
    });
    muteSwitch.appendChild(chkMute);
    muteSwitch.appendChild(ns.el("span", "rc-switch__knob"));
    muteCtrl.appendChild(muteSwitch);
    rowMute.appendChild(muteCtrl);
    popBody.appendChild(rowMute);

    /* 3. 自动锁屏（对齐 S2：18px 行首图标 + 状态文案 + 40×24 .rc-switch）+ 独立全宽次级锁屏按钮 */
    var rowLock = ns.el("div", "app-picker__sec-row");
    var lockIco = ns.useIcon("lock", 18);
    lockIco.classList.add("app-picker__sec-icon");
    rowLock.appendChild(lockIco);
    rowLock.appendChild(ns.el("span", "app-picker__sec-label", "自动锁屏"));
    rowLock.appendChild(ns.el("span", "app-picker__sec-val", lockOn ? "已开启" : "未开启"));
    var lockCtrl = ns.el("div", "app-picker__sec-control");
    var lockSwitch = ns.el("label", "rc-switch");
    var chkLock = document.createElement("input");
    chkLock.type = "checkbox";
    chkLock.setAttribute("aria-label", "自动锁屏");
    chkLock.checked = lockOn;
    chkLock.disabled = readOnly || Boolean(st.connecting);
    chkLock.addEventListener("change", function () {
      applyLockOnExitFromPicker(ctx, Boolean(chkLock.checked));
    });
    lockSwitch.appendChild(chkLock);
    lockSwitch.appendChild(ns.el("span", "rc-switch__knob"));
    lockCtrl.appendChild(lockSwitch);
    rowLock.appendChild(lockCtrl);
    popBody.appendChild(rowLock);

    var rowLockNow = ns.el("div", "app-picker__sec-actions");
    var btnLockNow = ns.el("button", "rc-btn rc-btn--secondary app-picker__sec-lock-btn");
    btnLockNow.type = "button";
    btnLockNow.disabled = readOnly || Boolean(st.connecting);
    btnLockNow.appendChild(ns.useIcon("lock", 14));
    btnLockNow.appendChild(ns.el("span", null, "立即锁定被控端"));
    btnLockNow.addEventListener("click", function () {
      lockRemoteNowFromPicker(ctx);
    });
    rowLockNow.appendChild(btnLockNow);
    popBody.appendChild(rowLockNow);

    /* 4. 链路加密信息（对齐远程桌面 S2） */
    popBody.appendChild(ns.el("div", "app-picker__sec-divider"));
    var linkBox = ns.el("div", "app-picker__sec-link-box");
    var linkHead = ns.el("div", "app-picker__sec-link-head");
    var shieldIco = ns.useIcon("shield", 18);
    shieldIco.classList.add("app-picker__sec-icon");
    linkHead.appendChild(shieldIco);
    linkHead.appendChild(ns.el("span", "app-picker__sec-label", "链路加密"));
    linkHead.appendChild(ns.el("span", "app-picker__sec-badge", st.transportLabel || "mTLS 1.3"));
    linkBox.appendChild(linkHead);
    linkBox.appendChild(ns.el("div", "app-picker__sec-link-status", "mTLS 1.3 双向证书已验证"));
    if (st.peerFingerprint) {
      linkBox.appendChild(
        ns.el("div", "app-picker__sec-fp", "对端证书指纹：" + String(st.peerFingerprint).slice(0, 24))
      );
    }
    popBody.appendChild(linkBox);
  }

  function patchSecurityHeaderControl(ctx, refs) {
    if (!refs || !refs.secWrap || !refs.secBtn || !refs.secPopover || !refs.secPopoverBody) return;
    var c = pickerCore();
    if (!c) return;
    var st = c.state;
    var device = c.currentDeviceForPicker(ctx);
    var ready = c.hasReadyConnection(ctx, device) || !ctx.IS_TAURI;
    refs.secWrap.hidden = !ready;
    if (!ready) {
      secState.popoverOpen = false;
      refs.secPopover.hidden = true;
      return;
    }
    var pMode = normPrivacyMode(st.privacyMode);
    var lockOn = Boolean(st.lockOnExit);
    var needsAttention = pMode === "off" && !lockOn;

    refs.secBtn.classList.toggle("is-protected", pMode !== "off");
    refs.secBtn.classList.toggle("is-warn", needsAttention);
    refs.secBtn.setAttribute("aria-expanded", secState.popoverOpen ? "true" : "false");
    var btnTooltip =
      pMode === "privacy"
        ? "安全状态：隐私屏保中"
        : pMode === "black"
          ? "安全状态：黑屏防窥中"
          : needsAttention
            ? "安全状态：需关注（点击配置防窥或自动锁屏）"
            : "安全状态";
    refs.secBtn.title = btnTooltip;
    refs.secBtn.setAttribute("aria-label", btnTooltip);

    if (pMode !== "off") {
      refs.secDot.hidden = false;
      refs.secDot.className = "app-picker__sec-dot app-picker__sec-dot--active";
    } else if (needsAttention) {
      refs.secDot.hidden = false;
      refs.secDot.className = "app-picker__sec-dot app-picker__sec-dot--warn";
    } else {
      refs.secDot.hidden = true;
      refs.secDot.className = "app-picker__sec-dot";
    }

    if (secState.pendingOpenStylePanel) {
      secState.pendingOpenStylePanel = false;
      secState.popoverOpen = true;
      secState.stylePanelOpen = true;
    }
    refs.secPopover.hidden = !secState.popoverOpen;
    if (secState.popoverOpen) {
      renderSecurityPopoverContent(ctx, refs.secPopoverBody);
    } else {
      refs.secPopoverBody.removeAttribute("data-sec-pop-sig");
    }
  }

  /* ── 锁屏内联密码解锁卡片（仅限本人账号自控） ── */
  function renderUnlockCard(ctx, mainSlot) {
    var c = pickerCore();
    if (!c) return;
    var st = c.state;
    var device = c.currentDeviceForPicker(ctx);
    var card = ns.el("div", "app-picker__unlock-card");

    card.setAttribute(
      "data-unlock-sig",
      String(Boolean(st.hostLoginWindow)) +
        "|" +
        String(Boolean(st.canDesktopUnlock && !c.isReadOnly(ctx))) +
        "|" +
        String(st.hostLockUsername || "")
    );
    var badge = ns.el("div", "app-picker__unlock-badge");
    badge.appendChild(ns.useIcon("lock", 18));
    card.appendChild(badge);

    var canShowUnlockForm = Boolean(!st.hostLoginWindow && st.canDesktopUnlock && !c.isReadOnly(ctx));
    var title = st.hostLoginWindow
      ? "被控端处于登录前界面（LoginWindow）"
      : canShowUnlockForm
        ? "被控端已锁屏 · 输入系统密码解锁"
        : "被控端已锁屏";
    card.appendChild(ns.el("h4", "app-picker__unlock-title", title));

    if (!canShowUnlockForm) {
      var reason = st.hostLoginWindow
        ? "被控端当前处于重启/注销后的登录前界面，为确保密码安全请点击下方「进入完整桌面」完成登录，登录后可无缝切回应用窗口。"
        : c.isReadOnly(ctx)
          ? "当前为只读观看模式，无法远程解锁被控端桌面。"
          : "远程密码解锁桌面仅限本人账号自控，且需被控端具备锁屏输入权限（macOS 需授权辅助功能，Windows 需安装系统后台服务），请点击下方「进入完整桌面」手动解锁。";
      card.appendChild(ns.el("p", "app-picker__unlock-desc", reason));
      var actRow = ns.el("div", "app-picker__unlock-actions");
      var desktopBtn = ns.el("button", "rc-btn rc-btn--primary", "进入完整桌面");
      desktopBtn.type = "button";
      desktopBtn.addEventListener("click", function () {
        c.handleEnterFullDesktop(ctx, device);
      });
      actRow.appendChild(desktopBtn);
      card.appendChild(actRow);
      mainSlot.appendChild(card);
      return;
    }

    if (remainingCooldownSecs() > 0 && secState.unlockCooldownTimer === null) {
      startCooldown(ctx, remainingCooldownSecs());
    }

    var userHint = st.hostLockUsername
      ? "系统账号：" + st.hostLockUsername + " · 验证后自动加载应用列表"
      : "仅限本人账号自控，输入系统密码解锁后自动加载应用列表";
    card.appendChild(ns.el("p", "app-picker__unlock-desc", userHint));

    var form = document.createElement("form");
    form.className = "app-picker__unlock-form";

    var pwWrap = ns.el("div", "app-picker__unlock-pw-wrap");
    var pwInput = document.createElement("input");
    pwInput.type = "password";
    pwInput.className = "app-picker__unlock-input app-picker__unlock-pw";
    pwInput.placeholder = "请输入被控端系统登录密码";
    pwInput.autocomplete = "current-password";
    pwInput.disabled = Boolean(secState.unlockSubmitting);

    var eyeBtn = ns.el("button", "app-picker__unlock-eye");
    eyeBtn.type = "button";
    eyeBtn.disabled = Boolean(secState.unlockSubmitting);
    var eyeSvg = ns.useIcon("eye-off", 16);
    var eyeUse = eyeSvg.querySelector("use");
    eyeBtn.appendChild(eyeSvg);
    var pwVisible = false;
    function syncUnlockEye() {
      pwInput.type = pwVisible ? "text" : "password";
      var href = pwVisible ? "#i-eye" : "#i-eye-off";
      if (eyeUse) {
        eyeUse.setAttribute("href", href);
        eyeUse.setAttributeNS("http://www.w3.org/1999/xlink", "xlink:href", href);
      }
      var eyeLabel = pwVisible ? "隐藏密码" : "显示密码";
      eyeBtn.setAttribute("aria-pressed", pwVisible ? "true" : "false");
      eyeBtn.setAttribute("aria-label", eyeLabel);
      eyeBtn.title = eyeLabel;
    }
    syncUnlockEye();
    eyeBtn.addEventListener("click", function () {
      if (eyeBtn.disabled) return;
      pwVisible = !pwVisible;
      syncUnlockEye();
      pwInput.focus();
    });
    pwWrap.appendChild(pwInput);
    pwWrap.appendChild(eyeBtn);
    form.appendChild(pwWrap);

    var optsWrap = ns.el("div", "app-picker__unlock-opts");
    var privOptLabel = ns.el("label", "app-picker__check");
    var chkPrivAfter = document.createElement("input");
    chkPrivAfter.type = "checkbox";
    chkPrivAfter.className = "app-picker__unlock-priv-chk";
    chkPrivAfter.checked = Boolean(secState.unlockEnablePrivacyAfter);
    chkPrivAfter.disabled = secState.unlockSubmitting;
    chkPrivAfter.addEventListener("change", function () {
      secState.unlockEnablePrivacyAfter = Boolean(chkPrivAfter.checked);
    });
    privOptLabel.appendChild(chkPrivAfter);
    privOptLabel.appendChild(
      ns.el(
        "span",
        "app-picker__unlock-priv-text",
        secState.savedPrivacyMode === "black"
          ? "解锁后立即开启黑屏防窥（防周围窥视）"
          : "解锁后立即开启隐私屏保（防周围窥视）"
      )
    );
    optsWrap.appendChild(privOptLabel);

    var rememberLabel = ns.el("label", "app-picker__check");
    var chkRemember = document.createElement("input");
    chkRemember.type = "checkbox";
    chkRemember.className = "app-picker__unlock-rem-chk";
    chkRemember.checked = Boolean(secState.unlockRemember);
    chkRemember.disabled = secState.unlockSubmitting;
    chkRemember.addEventListener("change", function () {
      secState.unlockRemember = Boolean(chkRemember.checked);
    });
    rememberLabel.appendChild(chkRemember);
    rememberLabel.appendChild(document.createTextNode("记住密码并在下次连接时自动解锁（仅存本机登录钥匙串）"));
    optsWrap.appendChild(rememberLabel);
    form.appendChild(optsWrap);

    var errEl = ns.el("div", "app-picker__unlock-error", secState.unlockError || "");
    errEl.setAttribute("role", "alert");
    errEl.hidden = !secState.unlockError;
    form.appendChild(errEl);

    var coolSecs = remainingCooldownSecs();
    var actions = ns.el("div", "app-picker__unlock-actions");
    var submitBtn = ns.el(
      "button",
      "rc-btn rc-btn--primary app-picker__unlock-submit",
      secState.unlockSubmitting
        ? "正在解锁桌面…"
        : coolSecs > 0
          ? "请等待 " + coolSecs + " 秒"
          : "解锁并加载应用"
    );
    submitBtn.type = "submit";
    submitBtn.disabled = secState.unlockSubmitting || coolSecs > 0;
    actions.appendChild(submitBtn);

    var savedBtn = ns.el(
      "button",
      "rc-btn rc-btn--secondary app-picker__unlock-saved",
      "使用钥匙串密码一键解锁"
    );
    savedBtn.type = "button";
    savedBtn.hidden = !secState.hasSavedPassword;
    savedBtn.disabled = secState.unlockSubmitting || coolSecs > 0;
    savedBtn.addEventListener("click", function () {
      submitSavedPasswordUnlock(ctx, st.hostLockUsername || "");
    });
    actions.appendChild(savedBtn);
    form.appendChild(actions);

    form.addEventListener("submit", function (e) {
      e.preventDefault();
      submitDesktopUnlock(ctx, pwInput.value || "", st.hostLockUsername || "");
    });

    card.appendChild(form);
    mainSlot.appendChild(card);

    if (secState.pendingFocusPassword || !secState.unlockSubmitting) {
      secState.pendingFocusPassword = false;
      window.setTimeout(function () {
        if (document.contains(pwInput) && !pwInput.disabled) {
          pwInput.focus();
        }
      }, 20);
    }
  }

  function closeSecurityPopover(ctx) {
    if (!secState.popoverOpen && !secState.stylePanelOpen) return;
    secState.popoverOpen = false;
    secState.stylePanelOpen = false;
    if (ctx && ns._pickerRender) ns._pickerRender.renderPicker(ctx);
  }

  function resetOnClose() {
    secState.popoverOpen = false;
    secState.stylePanelOpen = false;
    secState.unlockSubmitting = false;
    secState.unlockError = "";
    secState.unlockRemember = false;
    secState.unlockPrivacyDefaultInit = false;
    secState.pendingFocusPassword = false;
    secState.pendingOpenStylePanel = false;
    clearCooldownTimer();
  }

  function wireSecurityEvents(ctx) {
    if (!ctx || !ctx.IS_TAURI || !ctx.Bridge) return;
    var Bridge = ctx.Bridge;

    if (typeof Bridge.onWindowModeDesktopUnlockResult === "function") {
      Bridge.onWindowModeDesktopUnlockResult(function (res) {
        if (!res || typeof res !== "object") return;
        var c = pickerCore();
        if (!c || !c.state || !c.state.open) return;
        if (c.state.connecting && !c.hasReadyConnection(ctx, c.currentDeviceForPicker(ctx))) return;
        var evSid =
          ns._pickerMulti && typeof ns._pickerMulti.parsePositiveSid === "function"
            ? ns._pickerMulti.parsePositiveSid(
                res.sessionId !== undefined ? res.sessionId : res.session_id
              )
            : null;
        var curSid = resolvePickerSessionId(ctx, c);
        if (evSid && (!curSid || evSid !== curSid)) return;
        secState.unlockSubmitting = false;
        if (res.ok) {
          secState.unlockError = "";
          startCooldown(ctx, 0);
          ns.toast(
            ctx,
            res.alreadyUnlocked ? "被控端桌面已处于解锁状态" : "被控端桌面已解锁，正在加载应用列表…"
          );
          loadSecurityConfig(ctx);
        } else {
          secState.unlockError = String(res.error || "解锁失败，请重试");
          if (Number(res.retryAfterSecs || 0) > 0) {
            startCooldown(ctx, Number(res.retryAfterSecs));
          }
          if (res.invalidPassword) {
            loadSecurityConfig(ctx);
          }
        }
        if (c && c.state && c.state.open && ns._pickerRender) {
          ns._pickerRender.renderPicker(ctx);
        }
      });
    }

    if (typeof Bridge.onAutoUnlockState === "function") {
      Bridge.onAutoUnlockState(function (payload) {
        if (!payload || typeof payload !== "object") return;
        var c = pickerCore();
        if (!c || !c.state || !c.state.open) return;
        var evSid =
          ns._pickerMulti && typeof ns._pickerMulti.parsePositiveSid === "function"
            ? ns._pickerMulti.parsePositiveSid(
                payload.sessionId !== undefined ? payload.sessionId : payload.session_id
              )
            : null;
        var curSid = resolvePickerSessionId(ctx, c);
        if (evSid && (!curSid || evSid !== curSid)) return;
        secState.unlockSubmitting = Boolean(payload.inFlight);
        if (payload.inFlight) {
          secState.unlockError = "";
        }
        if (ns._pickerRender) {
          ns._pickerRender.renderPicker(ctx);
        }
      });
    }

    if (typeof Bridge.onWindowModeOpenPrivacyStyle === "function") {
      Bridge.onWindowModeOpenPrivacyStyle(function (payload) {
        if (typeof ns.openAppWindowPicker === "function") {
          var resolved =
            ns._pickerMulti && typeof ns._pickerMulti.resolveTargetFromEventPayload === "function"
              ? ns._pickerMulti.resolveTargetFromEventPayload(ctx, payload)
              : { device: null, sessionId: null };
          ns.openAppWindowPicker(ctx, resolved.device, {
            useActiveSession: !resolved.device,
            forceOpen: true,
            sessionId: resolved.sessionId,
            openStylePanel: true
          });
        }
      });
    }

    if (typeof Bridge.onWindowModeOpenDesktopUnlock === "function") {
      Bridge.onWindowModeOpenDesktopUnlock(function (payload) {
        secState.unlockError = "";
        if (typeof ns.openAppWindowPicker === "function") {
          var resolved =
            ns._pickerMulti && typeof ns._pickerMulti.resolveTargetFromEventPayload === "function"
              ? ns._pickerMulti.resolveTargetFromEventPayload(ctx, payload)
              : { device: null, sessionId: null };
          ns.openAppWindowPicker(ctx, resolved.device, {
            useActiveSession: !resolved.device,
            forceOpen: true,
            sessionId: resolved.sessionId,
            focusPassword: true
          });
        }
      });
    }
  }

  function clearSecurityFields(st) {
    secState.popoverOpen = false;
    secState.stylePanelOpen = false;
    secState.unlockSubmitting = false;
    secState.unlockError = "";
    secState.unlockRemember = false;
    secState.hasSavedPassword = false;
    secState.unlockCooldownUntil = 0;
    secState.unlockPrivacyDefaultInit = false;
    secState.pendingFocusPassword = false;
    secState.pendingOpenStylePanel = false;
    secState.loadConfigSeq += 1;
    clearCooldownTimer();
    if (!st) return;
    st.hostScreenLocked = false;
    st.hostLoginWindow = false;
    st.hostLockUsername = "";
    st.supportsDesktopUnlock = false;
    st.canDesktopUnlock = false;
    st.privacyMode = "off";
    st.privacyPreset = "preset-1";
    st.privacySupported = true;
    st.hostSystemMuted = false;
    st.hostRestoreAudioOnExit = true;
    st.lockOnExit = false;
    st.transportLabel = "";
    st.peerFingerprint = "";
  }

  function applySecuritySnapshot(st, snap) {
    if (!st || !snap || typeof snap !== "object") return false;
    var wasLocked = Boolean(st.hostScreenLocked || st.hostLoginWindow);
    if (typeof snap.hostScreenLocked === "boolean") st.hostScreenLocked = snap.hostScreenLocked;
    if (typeof snap.hostLoginWindow === "boolean") st.hostLoginWindow = snap.hostLoginWindow;
    if (typeof snap.hostLockUsername === "string") {
      st.hostLockUsername = snap.hostLockUsername;
    } else if (snap.hostLockUsername === null) {
      st.hostLockUsername = "";
    }
    if (typeof snap.supportsDesktopUnlock === "boolean") {
      st.supportsDesktopUnlock = snap.supportsDesktopUnlock;
    }
    if (typeof snap.canDesktopUnlock === "boolean") {
      st.canDesktopUnlock = snap.canDesktopUnlock;
    }
    if (typeof snap.privacyMode === "string") st.privacyMode = normPrivacyMode(snap.privacyMode);
    if (typeof snap.privacyPreset === "string" && snap.privacyPreset) {
      st.privacyPreset = normPrivacyPreset(snap.privacyPreset);
    }
    if (typeof snap.privacySupported === "boolean") st.privacySupported = snap.privacySupported;
    if (typeof snap.hostSystemMuted === "boolean") st.hostSystemMuted = snap.hostSystemMuted;
    if (typeof snap.hostRestoreAudioOnExit === "boolean") {
      st.hostRestoreAudioOnExit = snap.hostRestoreAudioOnExit;
    }
    if (typeof snap.lockOnExit === "boolean") st.lockOnExit = snap.lockOnExit;
    if (typeof snap.transportLabel === "string") st.transportLabel = snap.transportLabel;
    if (typeof snap.peerFingerprint === "string") {
      st.peerFingerprint = snap.peerFingerprint;
    } else if (snap.peerFingerprint === null) {
      st.peerFingerprint = "";
    }
    var nowLocked = Boolean(st.hostScreenLocked || st.hostLoginWindow);
    var justUnlocked = wasLocked && !nowLocked;
    var justLocked = !wasLocked && nowLocked;
    if (justLocked) {
      secState.popoverOpen = false;
      secState.stylePanelOpen = false;
    }
    if (justUnlocked) {
      secState.unlockSubmitting = false;
      secState.unlockError = "";
      secState.unlockCooldownUntil = 0;
      clearCooldownTimer();
    }
    return { justUnlocked: justUnlocked, justLocked: justLocked };
  }

  function tryPatchUnlockCardInPlace(ctx, mainSlot) {
    var c = pickerCore();
    if (!c || !mainSlot) return false;
    var st = c.state;
    var card = mainSlot.querySelector(".app-picker__unlock-card");
    if (!card) return false;
    var expectedSig =
      String(Boolean(st.hostLoginWindow)) +
      "|" +
      String(Boolean(st.canDesktopUnlock && !c.isReadOnly(ctx))) +
      "|" +
      String(st.hostLockUsername || "");
    if (card.getAttribute("data-unlock-sig") !== expectedSig) return false;

    if (remainingCooldownSecs() > 0 && secState.unlockCooldownTimer === null) {
      startCooldown(ctx, remainingCooldownSecs());
    }
    var inputs = card.querySelectorAll(".app-picker__unlock-input");
    for (var i = 0; i < inputs.length; i += 1) {
      inputs[i].disabled = Boolean(secState.unlockSubmitting);
    }
    var eyeBtn = card.querySelector(".app-picker__unlock-eye");
    if (eyeBtn) {
      eyeBtn.disabled = Boolean(secState.unlockSubmitting);
    }
    var privChk = card.querySelector(".app-picker__unlock-priv-chk");
    if (privChk) {
      privChk.checked = Boolean(secState.unlockEnablePrivacyAfter);
      privChk.disabled = Boolean(secState.unlockSubmitting);
    }
    var privText = card.querySelector(".app-picker__unlock-priv-text");
    if (privText) {
      var expectedPrivText =
        secState.savedPrivacyMode === "black"
          ? "解锁后立即开启黑屏防窥（防周围窥视）"
          : "解锁后立即开启隐私屏保（防周围窥视）";
      if (privText.textContent !== expectedPrivText) {
        privText.textContent = expectedPrivText;
      }
    }
    var remChk = card.querySelector(".app-picker__unlock-rem-chk");
    if (remChk) {
      remChk.checked = Boolean(secState.unlockRemember);
      remChk.disabled = Boolean(secState.unlockSubmitting);
    }
    var pwInput = card.querySelector(".app-picker__unlock-pw");
    var errEl = card.querySelector(".app-picker__unlock-error");
    if (errEl) {
      errEl.hidden = !secState.unlockError;
      if (errEl.textContent !== (secState.unlockError || "")) {
        errEl.textContent = secState.unlockError || "";
      }
    }
    var coolSecs = remainingCooldownSecs();
    var submitBtn = card.querySelector(".app-picker__unlock-submit");
    if (submitBtn) {
      submitBtn.disabled = Boolean(secState.unlockSubmitting || coolSecs > 0);
      submitBtn.textContent = secState.unlockSubmitting
        ? "正在解锁桌面…"
        : coolSecs > 0
          ? "请等待 " + coolSecs + " 秒"
          : "解锁并加载应用";
    }
    var savedBtn = card.querySelector(".app-picker__unlock-saved");
    if (savedBtn) {
      savedBtn.hidden = !secState.hasSavedPassword;
      savedBtn.disabled = Boolean(secState.unlockSubmitting || coolSecs > 0);
    }
    if (secState.pendingFocusPassword && pwInput && !pwInput.disabled) {
      secState.pendingFocusPassword = false;
      pwInput.focus();
    }
    return true;
  }

  ns._pickerSecurity = {
    state: secState,
    clearFields: clearSecurityFields,
    applySnapshot: applySecuritySnapshot,
    loadConfig: loadSecurityConfig,
    buildHeaderControl: buildSecurityHeaderControl,
    patchHeaderControl: patchSecurityHeaderControl,
    renderUnlockCard: renderUnlockCard,
    tryPatchUnlockCardInPlace: tryPatchUnlockCardInPlace,
    closePopover: closeSecurityPopover,
    resetOnClose: resetOnClose,
    wireEvents: wireSecurityEvents
  };
})();
