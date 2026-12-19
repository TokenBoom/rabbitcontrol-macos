/* device-auto-unlock.js —— 设备信息弹窗内「连接时自动解锁被控端」与系统密码管理卡片（纯 DOM，零明文回显） */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  function isDesktopAutoUnlockEligible(device) {
    if (!device || device.isLocal) return false;
    if (device.allowRemoteControl === false) return false;
    var os = String(device.os || "").toLowerCase();
    if (os === "android" || os === "ios") return false;
    return Boolean(device.deviceId || device.deviceKey);
  }

  function resolveDeviceCredKey(device) {
    if (!device) return "";
    return String(device.deviceId || device.deviceKey || "").trim();
  }

  function mountDeviceAutoUnlockCard(ctx, parentEl, device) {
    if (!parentEl || !isDesktopAutoUnlockEligible(device)) return;
    var credKey = resolveDeviceCredKey(device);
    if (!credKey) return;

    var card = ns.el("div", "rc-device-info__card");
    var state = {
      loading: true,
      saving: false,
      autoUnlockEnabled: false,
      hasSavedPassword: false,
      onlineVerifiable: false,
      editorOpen: false,
      pwVisible: false,
      feedback: "",
      feedbackError: false
    };

    var headRow = ns.el("div", "rc-device-info__row");
    headRow.appendChild(ns.el("span", "rc-device-info__label", "自动解锁被控端"));
    var switchLabel = ns.el("label", "rc-switch");
    var switchInput = ns.el("input");
    switchInput.type = "checkbox";
    switchInput.setAttribute("aria-label", "连接时自动解锁锁屏");
    switchLabel.appendChild(switchInput);
    switchLabel.appendChild(ns.el("span", "rc-switch__knob"));
    headRow.appendChild(switchLabel);
    card.appendChild(headRow);

    var statusRow = ns.el("div", "rc-device-info__row");
    statusRow.appendChild(ns.el("span", "rc-device-info__label", "系统登录密码"));
    var statusVal = ns.el("span", "rc-device-info__val", "检测中…");
    statusRow.appendChild(statusVal);
    card.appendChild(statusRow);

    var btnRow = ns.el("div", "rc-device-info__rename-row");
    btnRow.style.gap = "8px";
    var btnEditPw = ns.el("button", "rc-device-info__rename-btn", "设置密码");
    btnEditPw.type = "button";
    var btnClearPw = ns.el("button", "rc-device-info__rename-btn", "清除密码");
    btnClearPw.type = "button";
    btnClearPw.hidden = true;
    btnRow.appendChild(btnClearPw);
    btnRow.appendChild(btnEditPw);
    card.appendChild(btnRow);

    var editorBox = ns.el("div");
    editorBox.hidden = true;
    editorBox.style.marginTop = "10px";
    editorBox.style.display = "flex";
    editorBox.style.flexDirection = "column";
    editorBox.style.gap = "8px";

    var pwWrap = ns.el("div");
    pwWrap.style.display = "flex";
    pwWrap.style.gap = "6px";
    pwWrap.style.alignItems = "center";

    var pwInput = ns.el("input", "rc-modal__input");
    pwInput.type = "password";
    pwInput.placeholder = "输入该设备的系统登录密码";
    pwInput.autocomplete = "off";
    pwInput.style.flex = "1";

    var eyeBtn = ns.el("button", "rc-device-info__rename-btn", "显示");
    eyeBtn.type = "button";

    pwWrap.appendChild(pwInput);
    pwWrap.appendChild(eyeBtn);
    editorBox.appendChild(pwWrap);

    var editorHint = ns.el("div");
    editorHint.style.fontSize = "12px";
    editorHint.style.color = "var(--text-muted)";
    editorBox.appendChild(editorHint);

    var editorActions = ns.el("div");
    editorActions.style.display = "flex";
    editorActions.style.justifyContent = "flex-end";
    editorActions.style.gap = "8px";

    var cancelBtn = ns.el("button", "rc-device-info__rename-btn", "取消");
    cancelBtn.type = "button";
    var saveBtn = ns.el("button", "rc-btn rc-btn--primary", "保存");
    saveBtn.type = "button";
    editorActions.appendChild(cancelBtn);
    editorActions.appendChild(saveBtn);
    editorBox.appendChild(editorActions);
    card.appendChild(editorBox);

    var feedbackEl = ns.el("div");
    feedbackEl.hidden = true;
    feedbackEl.style.marginTop = "6px";
    feedbackEl.style.fontSize = "12px";
    card.appendChild(feedbackEl);

    function syncUi() {
      switchInput.checked = Boolean(state.autoUnlockEnabled);
      switchInput.disabled = Boolean(state.loading || state.saving);
      statusVal.textContent = state.loading
        ? "检测中…"
        : state.hasSavedPassword
          ? (state.autoUnlockEnabled ? "已保存（连接时自动解锁）" : "已保存（仅手动一键解锁）")
          : "未保存";
      btnEditPw.textContent = state.hasSavedPassword ? "修改密码" : "设置密码";
      btnEditPw.disabled = Boolean(state.loading || state.saving);
      btnClearPw.hidden = !state.hasSavedPassword;
      btnClearPw.disabled = Boolean(state.loading || state.saving);

      editorBox.hidden = !state.editorOpen;
      editorBox.style.display = state.editorOpen ? "flex" : "none";
      pwInput.type = state.pwVisible ? "text" : "password";
      pwInput.disabled = Boolean(state.saving);
      eyeBtn.textContent = state.pwVisible ? "隐藏" : "显示";
      eyeBtn.disabled = Boolean(state.saving);
      cancelBtn.disabled = Boolean(state.saving);
      saveBtn.disabled = Boolean(state.saving);
      saveBtn.textContent = state.saving ? "保存中…" : "保存";
      editorHint.textContent = state.onlineVerifiable
        ? "当前与该设备已连接，保存时将在线核验系统密码真伪（仅存于本机钥匙串，不上传服务器）。"
        : "密码仅加密存于本机钥匙串（不上传服务器），将在下次锁屏连接时自动验证。";

      feedbackEl.hidden = !state.feedback;
      feedbackEl.textContent = state.feedback || "";
      feedbackEl.style.color = state.feedbackError
        ? "var(--danger, #e5484d)"
        : "var(--text-muted)";
    }

    function closeEditor() {
      pwInput.value = "";
      state.pwVisible = false;
      state.editorOpen = false;
      syncUi();
    }

    function applyStatus(res) {
      if (!res || typeof res !== "object") return;
      state.autoUnlockEnabled = Boolean(res.autoUnlockEnabled);
      state.hasSavedPassword = Boolean(res.hasSavedPassword);
      state.onlineVerifiable = Boolean(res.onlineVerifiable);
    }

    function refreshStatus() {
      if (!ctx || !ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.getDeviceAutoUnlockStatus !== "function") {
        state.loading = false;
        syncUi();
        return;
      }
      ctx.Bridge.getDeviceAutoUnlockStatus(credKey)
        .then(function (res) {
          state.loading = false;
          applyStatus(res);
          syncUi();
        })
        .catch(function () {
          state.loading = false;
          syncUi();
        });
    }

    switchInput.addEventListener("change", function () {
      var wantOn = Boolean(switchInput.checked);
      if (wantOn && !state.hasSavedPassword) {
        switchInput.checked = false;
        state.editorOpen = true;
        state.feedback = "请先录入该设备的系统登录密码";
        state.feedbackError = false;
        syncUi();
        pwInput.focus();
        return;
      }
      if (!ctx || !ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.setDeviceAutoUnlockEnabled !== "function") {
        state.autoUnlockEnabled = wantOn;
        syncUi();
        return;
      }
      state.saving = true;
      state.feedback = "";
      syncUi();
      ctx.Bridge.setDeviceAutoUnlockEnabled(credKey, wantOn)
        .then(function (res) {
          state.saving = false;
          applyStatus(res);
          state.feedback = wantOn ? "已开启连接时自动解锁（建议同步开启断开后自动锁屏）" : "已关闭连接时自动解锁";
          state.feedbackError = false;
          syncUi();
        })
        .catch(function (err) {
          state.saving = false;
          state.feedback = String(err || "更新自动解锁开关失败");
          state.feedbackError = true;
          syncUi();
        });
    });

    btnEditPw.addEventListener("click", function () {
      state.editorOpen = !state.editorOpen;
      state.feedback = "";
      state.feedbackError = false;
      if (!state.editorOpen) {
        pwInput.value = "";
        state.pwVisible = false;
      }
      syncUi();
      if (state.editorOpen) pwInput.focus();
    });

    eyeBtn.addEventListener("click", function () {
      state.pwVisible = !state.pwVisible;
      syncUi();
      pwInput.focus();
    });

    cancelBtn.addEventListener("click", function () {
      closeEditor();
    });

    function doSavePassword() {
      var pw = pwInput.value || "";
      if (!pw) {
        state.feedback = "请输入该设备的系统登录密码";
        state.feedbackError = true;
        syncUi();
        return;
      }
      if (!ctx || !ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.saveDeviceOsPassword !== "function") {
        pwInput.value = "";
        state.hasSavedPassword = true;
        state.autoUnlockEnabled = true;
        state.editorOpen = false;
        state.feedback = "预览模式：已模拟保存密码并开启自动解锁";
        state.feedbackError = false;
        syncUi();
        return;
      }
      state.saving = true;
      state.feedback = state.onlineVerifiable ? "正在在线校验系统密码…" : "正在保存至钥匙串…";
      state.feedbackError = false;
      pwInput.value = "";
      state.pwVisible = false;
      syncUi();
      var targetAutoEnable = state.hasSavedPassword ? Boolean(state.autoUnlockEnabled) : true;
      ctx.Bridge.saveDeviceOsPassword(credKey, pw, targetAutoEnable)
        .then(function (res) {
          state.saving = false;
          state.hasSavedPassword = Boolean(res && res.saved);
          state.autoUnlockEnabled = Boolean(res && res.autoUnlockEnabled);
          state.editorOpen = false;
          state.feedback = (res && res.hint) || "已加密保存至本机钥匙串";
          state.feedbackError = false;
          syncUi();
        })
        .catch(function (err) {
          state.saving = false;
          state.feedback = String(err || "保存系统密码失败");
          state.feedbackError = true;
          syncUi();
        });
    }

    saveBtn.addEventListener("click", doSavePassword);
    pwInput.addEventListener("keydown", function (e) {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter") {
        e.preventDefault();
        doSavePassword();
      } else if (e.key === "Escape") {
        e.preventDefault();
        closeEditor();
      }
    });

    btnClearPw.addEventListener("click", function () {
      if (!ctx || !ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.clearDeviceOsPassword !== "function") {
        state.hasSavedPassword = false;
        state.autoUnlockEnabled = false;
        state.feedback = "已清除该设备保存的密码";
        state.feedbackError = false;
        syncUi();
        return;
      }
      state.saving = true;
      state.feedback = "";
      syncUi();
      ctx.Bridge.clearDeviceOsPassword(credKey)
        .then(function (res) {
          state.saving = false;
          applyStatus(res);
          state.editorOpen = false;
          pwInput.value = "";
          state.feedback = "已从本机钥匙串清除该设备的系统密码";
          state.feedbackError = false;
          syncUi();
        })
        .catch(function (err) {
          state.saving = false;
          state.feedback = String(err || "清除密码失败");
          state.feedbackError = true;
          syncUi();
        });
    });

    parentEl.appendChild(card);
    syncUi();
    refreshStatus();
  }

  ns.mountDeviceAutoUnlockCard = mountDeviceAutoUnlockCard;
})();
