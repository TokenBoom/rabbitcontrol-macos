/* settings-network.js —— 网络设置（信令与中继服务器） */
(function () {
  "use strict";

  var ns = (globalThis.__rcSettings = globalThis.__rcSettings || {});
  var Bridge = ns.Bridge;
  var IS_TAURI = ns.IS_TAURI;
  var toast = ns.toast;

  /* ── 网络设置：信令与中继服务器 ──────────────────────────── */
  var NET_STORE_KEY = "rc.settings.network.v1";
  var DEFAULT_SIGNAL_PORT = 21116;
  var DEFAULT_RELAY_PORT = 21117;

  var optServerEnabled = document.getElementById("opt-server-enabled");
  var optServerHost = document.getElementById("opt-server-host");
  var optSignalPort = document.getElementById("opt-signal-port");
  var optRelayPort = document.getElementById("opt-relay-port");
  var serverStatusBadge = document.getElementById("server-status-badge");
  var serverStatusText = document.getElementById("server-status-text");
  var serverStatusDetail = document.getElementById("server-status-detail");
  var btnServerTest = document.getElementById("btn-server-test");
  var btnServerSave = document.getElementById("btn-server-save");
  var networkBusy = false;
  var lastServerRev = -1;
  var lastFieldSyncRev = -1;
  var detailSource = "status";

  function setNetworkBusy(busy) {
    networkBusy = Boolean(busy);
    btnServerTest.disabled = networkBusy;
    btnServerSave.disabled = networkBusy;
  }

  function syncSaveButtonLabel() {
    btnServerSave.textContent = optServerEnabled.checked ? "保存并连接" : "保存配置";
  }

  function setStatusDetail(text, variant, source) {
    var msg = text ? String(text).trim() : "";
    detailSource = source || "status";
    serverStatusDetail.classList.remove(
      "rc-setting-row__detail--error",
      "rc-setting-row__detail--ok"
    );
    if (!msg) {
      serverStatusDetail.textContent = "";
      serverStatusDetail.title = "";
      serverStatusDetail.hidden = true;
      return;
    }
    if (variant === "error") {
      serverStatusDetail.classList.add("rc-setting-row__detail--error");
    } else if (variant === "ok") {
      serverStatusDetail.classList.add("rc-setting-row__detail--ok");
    }
    serverStatusDetail.textContent = msg;
    serverStatusDetail.title = msg;
    serverStatusDetail.hidden = false;
  }

  function parsePortInput(input, fallback) {
    if (input && input.validity && input.validity.badInput) return null;
    var raw = String((input && input.value) || "").trim();
    if (!raw) return fallback;
    if (!/^\d+$/.test(raw)) return null;
    var num = Number(raw);
    if (!Number.isInteger(num) || num < 1 || num > 65535) return null;
    return num;
  }

  function applyServerStatus(snap, syncFields) {
    if (!snap) return;
    var rev = typeof snap.revision === "number" ? snap.revision : -1;
    if (syncFields && (rev <= 0 || rev >= lastFieldSyncRev)) {
      if (rev > lastFieldSyncRev) {
        lastFieldSyncRev = rev;
      }
      optServerEnabled.checked = Boolean(snap.enabled);
      optServerHost.value = typeof snap.serverHost === "string" ? snap.serverHost : "";
      optSignalPort.value = String(snap.signalPort || DEFAULT_SIGNAL_PORT);
      optRelayPort.value = String(snap.relayPort || DEFAULT_RELAY_PORT);
      syncSaveButtonLabel();
    }
    if (rev > 0 && rev < lastServerRev) {
      return;
    }
    if (rev > lastServerRev) {
      lastServerRev = rev;
    }

    var st = snap.state || "disabled";
    serverStatusBadge.classList.remove(
      "rc-status-badge--disabled",
      "rc-status-badge--connecting",
      "rc-status-badge--connected",
      "rc-status-badge--error"
    );

    var label = "未配置";
    var badgeTitle = "";
    if (st === "connected") {
      serverStatusBadge.classList.add("rc-status-badge--connected");
      var code = snap.deviceIdFormatted || snap.deviceId || "";
      label = code ? "已连接 · 设备码 " + code : "已连接";
      if (detailSource === "status") setStatusDetail("", null, "status");
    } else if (st === "connecting") {
      serverStatusBadge.classList.add("rc-status-badge--connecting");
      label = "连接中…";
      if (detailSource === "status") setStatusDetail("", null, "status");
    } else if (st === "error") {
      serverStatusBadge.classList.add("rc-status-badge--error");
      var errMsg = snap.errorMessage || "未知错误";
      label = "连接失败";
      badgeTitle = "连接失败：" + errMsg;
      setStatusDetail(errMsg, "error", "status");
    } else {
      serverStatusBadge.classList.add("rc-status-badge--disabled");
      var hasHost = Boolean(snap.serverHost && String(snap.serverHost).trim());
      label = snap.enabled ? "未连接" : (hasHost ? "已停用" : "未配置");
      if (detailSource === "status") setStatusDetail("", null, "status");
    }

    serverStatusText.textContent = label;
    serverStatusBadge.title = badgeTitle || label;
  }

  function loadLocalNetworkConfig() {
    var saved = null;
    try {
      saved = JSON.parse(window.localStorage.getItem(NET_STORE_KEY) || "null");
    } catch (err) {
      saved = null;
    }
    if (!saved) {
      applyServerStatus({
        enabled: false,
        serverHost: "",
        signalPort: DEFAULT_SIGNAL_PORT,
        relayPort: DEFAULT_RELAY_PORT,
        state: "disabled"
      }, true);
      return;
    }
    applyServerStatus({
      enabled: Boolean(saved.enabled),
      serverHost: typeof saved.serverHost === "string" ? saved.serverHost : "",
      signalPort: Number(saved.signalPort) || DEFAULT_SIGNAL_PORT,
      relayPort: Number(saved.relayPort) || DEFAULT_RELAY_PORT,
      state: "disabled"
    }, true);
  }

  function saveLocalNetworkConfig(cfg) {
    try {
      window.localStorage.setItem(NET_STORE_KEY, JSON.stringify(cfg));
    } catch (err) {
      /* 隐私模式 / file:// 下不可写：静默降级 */
    }
  }

  function readNetworkForm(requireHost) {
    var enabled = optServerEnabled.checked;
    var serverHost = optServerHost.value.trim();
    var signalPort = parsePortInput(optSignalPort, DEFAULT_SIGNAL_PORT);
    if (signalPort == null) {
      toast("端口号需为 1–65535 之间的整数");
      optSignalPort.focus();
      return null;
    }
    var relayPort = parsePortInput(optRelayPort, DEFAULT_RELAY_PORT);
    if (relayPort == null) {
      toast("端口号需为 1–65535 之间的整数");
      optRelayPort.focus();
      return null;
    }
    if (requireHost && !serverHost) {
      toast("请填写服务器地址");
      optServerHost.focus();
      return null;
    }
    return {
      enabled: enabled,
      serverHost: serverHost,
      signalPort: signalPort,
      relayPort: relayPort
    };
  }

  optServerEnabled.addEventListener("change", syncSaveButtonLabel);
  syncSaveButtonLabel();

  function fetchInitialServerConfig() {
    if (typeof Bridge.getServerConfig !== "function") return;
    Bridge.getServerConfig()
      .then(function (snap) {
        applyServerStatus(snap, true);
      })
      .catch(function (err) {
        toast("读取服务器配置失败：" + String(err));
      });
  }

  if (IS_TAURI && typeof Bridge.getServerConfig === "function") {
    if (typeof Bridge.onServerStatus === "function") {
      Bridge.onServerStatus(function (snap) {
        applyServerStatus(snap, false);
      }).then(fetchInitialServerConfig, fetchInitialServerConfig);
    } else {
      fetchInitialServerConfig();
    }
  } else {
    loadLocalNetworkConfig();
  }

  btnServerTest.addEventListener("click", function () {
    if (networkBusy) return;
    var form = readNetworkForm(true);
    if (!form) return;

    if (!IS_TAURI || typeof Bridge.testServerConnection !== "function") {
      toast("浏览器预览模式，请在桌面端测试服务器连通性");
      return;
    }

    setNetworkBusy(true);
    btnServerTest.textContent = "测试中…";
    Bridge.testServerConnection(form.serverHost, form.signalPort, form.relayPort)
      .then(function (msg) {
        var fullMsg = msg ? String(msg) : "服务器连通正常";
        setStatusDetail(fullMsg, "ok", "test");
        toast("服务器连通正常");
      })
      .catch(function (err) {
        var errMsg = String(err || "未知错误");
        setStatusDetail("连通性测试失败：" + errMsg, "error", "test");
        toast("连通性测试失败");
      })
      .then(function () {
        btnServerTest.textContent = "测试连通性";
        setNetworkBusy(false);
      });
  });

  btnServerSave.addEventListener("click", function () {
    if (networkBusy) return;
    var form = readNetworkForm(optServerEnabled.checked);
    if (!form) return;

    if (!IS_TAURI || typeof Bridge.saveServerConfig !== "function") {
      saveLocalNetworkConfig(form);
      setStatusDetail("", null, "status");
      applyServerStatus({
        enabled: form.enabled,
        serverHost: form.serverHost,
        signalPort: form.signalPort,
        relayPort: form.relayPort,
        state: "disabled"
      }, true);
      toast("已保存服务器配置（浏览器预览模式）");
      return;
    }

    setNetworkBusy(true);
    setStatusDetail("", null, "status");
    Bridge.saveServerConfig(form)
      .then(function (snap) {
        applyServerStatus(snap, true);
        toast(form.enabled ? "已保存配置，正在连接服务器" : "已保存配置并停用中继服务器");
      })
      .catch(function (err) {
        toast("保存服务器配置失败：" + String(err));
      })
      .then(function () {
        setNetworkBusy(false);
      });
  });

  [optServerHost, optSignalPort, optRelayPort].forEach(function (input) {
    input.addEventListener("keydown", function (e) {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter") {
        e.preventDefault();
        btnServerSave.click();
      }
    });
  });

})();
