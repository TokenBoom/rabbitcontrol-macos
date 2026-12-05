/* settings-proxy.js —— 网络代理设置 */
(function () {
  "use strict";

  var ns = (globalThis.__rcSettings = globalThis.__rcSettings || {});
  var Bridge = ns.Bridge;
  var IS_TAURI = ns.IS_TAURI;
  var toast = ns.toast;

  /* ── 网络代理设置（Issue #5）───────────────────────────────── */
  var PROXY_STORE_KEY = "rc.settings.proxy.v1";
  var optProxyMode = document.getElementById("opt-proxy-mode");
  var proxyManualFields = document.getElementById("proxy-manual-fields");
  var optProxyProtocol = document.getElementById("opt-proxy-protocol");
  var optProxyHost = document.getElementById("opt-proxy-host");
  var optProxyPort = document.getElementById("opt-proxy-port");
  var optProxyUsername = document.getElementById("opt-proxy-username");
  var optProxyPassword = document.getElementById("opt-proxy-password");
  var proxyStatusDetail = document.getElementById("proxy-status-detail");
  var btnProxyClearPassword = document.getElementById("btn-proxy-clear-password");
  var btnProxySave = document.getElementById("btn-proxy-save");
  var proxyHasSavedPassword = false;
  var proxyClearPasswordPending = false;
  var proxyBusy = false;

  function syncProxyModeUi() {
    if (!optProxyMode) return;
    var mode = optProxyMode.value || "none";
    if (proxyManualFields) {
      proxyManualFields.hidden = mode !== "manual";
    }
    if (btnProxyClearPassword) {
      btnProxyClearPassword.hidden = !(mode === "manual" && proxyHasSavedPassword && !proxyClearPasswordPending);
    }
  }

  function syncProxyPasswordPlaceholder() {
    if (!optProxyPassword) return;
    if (proxyHasSavedPassword && !proxyClearPasswordPending) {
      optProxyPassword.placeholder = "已保存密码（留空不变）";
    } else {
      optProxyPassword.placeholder = "密码（可选）";
    }
  }

  function setProxyStatusMessage(text, isError) {
    if (!proxyStatusDetail) return;
    proxyStatusDetail.classList.remove("rc-setting-row__detail--error", "rc-setting-row__detail--ok");
    if (isError) {
      proxyStatusDetail.classList.add("rc-setting-row__detail--error");
    }
    proxyStatusDetail.textContent = text;
  }

  function formatProxySummary(view) {
    if (!view || view.mode === "none") {
      return "当前不使用代理（直连模式）。";
    }
    if (view.mode === "system") {
      return "当前跟随 macOS 系统代理设置（无系统代理时自动回退环境变量）。";
    }
    var proto = String(view.protocol || "socks5").toUpperCase();
    var rawHost = String(view.host || "").trim();
    var displayHost =
      rawHost && rawHost.indexOf(":") !== -1 && rawHost.charAt(0) !== "["
        ? "[" + rawHost + "]"
        : rawHost;
    var endpoint = displayHost && view.port ? proto + " · " + displayHost + ":" + view.port : proto;
    return "当前使用手动代理：" + endpoint + (view.hasPassword ? "（已保存密码）" : "");
  }

  function applyProxyView(view) {
    if (!view || !optProxyMode) return;
    var mode = view.mode === "system" || view.mode === "manual" ? view.mode : "none";
    optProxyMode.value = mode;
    if (optProxyProtocol) {
      optProxyProtocol.value = view.protocol === "http" ? "http" : "socks5";
    }
    if (optProxyHost) {
      optProxyHost.value = typeof view.host === "string" ? view.host : "";
    }
    if (optProxyPort) {
      optProxyPort.value = view.port && Number(view.port) > 0 ? String(view.port) : "";
    }
    if (optProxyUsername) {
      optProxyUsername.value = typeof view.username === "string" ? view.username : "";
    }
    if (optProxyPassword) {
      optProxyPassword.value = "";
    }
    proxyHasSavedPassword = Boolean(view.hasPassword);
    proxyClearPasswordPending = false;
    syncProxyPasswordPlaceholder();
    syncProxyModeUi();
    setProxyStatusMessage(formatProxySummary(view), false);
  }

  function setProxyBusy(busy) {
    proxyBusy = Boolean(busy);
    if (btnProxySave) btnProxySave.disabled = proxyBusy;
    if (btnProxyClearPassword) btnProxyClearPassword.disabled = proxyBusy;
  }

  if (optProxyMode) {
    optProxyMode.addEventListener("change", function () {
      syncProxyModeUi();
    });
  }

  if (btnProxyClearPassword) {
    btnProxyClearPassword.addEventListener("click", function () {
      proxyClearPasswordPending = true;
      if (optProxyPassword) optProxyPassword.value = "";
      syncProxyPasswordPlaceholder();
      syncProxyModeUi();
      toast("将在保存代理设置后清除已存密码");
    });
  }

  if (optProxyPassword) {
    optProxyPassword.addEventListener("input", function () {
      if (optProxyPassword.value.length > 0) {
        proxyClearPasswordPending = false;
        syncProxyModeUi();
      }
    });
  }

  if (IS_TAURI && typeof Bridge.getProxyPrefs === "function") {
    Bridge.getProxyPrefs()
      .then(applyProxyView)
      .catch(function () {
        applyProxyView({ mode: "none", protocol: "socks5", host: "", port: 0, username: null, hasPassword: false });
      });
  } else {
    var savedPreviewProxy = null;
    try {
      savedPreviewProxy = JSON.parse(window.localStorage.getItem(PROXY_STORE_KEY) || "null");
    } catch (err) {
      savedPreviewProxy = null;
    }
    applyProxyView(savedPreviewProxy || { mode: "none", protocol: "socks5", host: "", port: 0, username: null, hasPassword: false });
  }

  if (btnProxySave) {
    btnProxySave.addEventListener("click", function () {
      if (proxyBusy || !optProxyMode) return;
      var mode = optProxyMode.value || "none";
      var protocol = optProxyProtocol ? (optProxyProtocol.value === "http" ? "http" : "socks5") : "socks5";
      var host = optProxyHost ? optProxyHost.value.trim() : "";
      var rawPort = optProxyPort ? optProxyPort.value.trim() : "";
      var port = 0;
      if (mode === "manual") {
        if (!host) {
          toast("请填写代理服务器地址");
          if (optProxyHost) optProxyHost.focus();
          return;
        }
        if (!/^\d+$/.test(rawPort)) {
          toast("代理端口需为 1–65535 之间的整数");
          if (optProxyPort) optProxyPort.focus();
          return;
        }
        port = Number(rawPort);
        if (!Number.isInteger(port) || port < 1 || port > 65535) {
          toast("代理端口需为 1–65535 之间的整数");
          if (optProxyPort) optProxyPort.focus();
          return;
        }
      } else if (rawPort && /^\d+$/.test(rawPort)) {
        var parsedPort = Number(rawPort);
        if (Number.isInteger(parsedPort) && parsedPort >= 1 && parsedPort <= 65535) {
          port = parsedPort;
        }
      }
      var username = optProxyUsername ? optProxyUsername.value : "";
      var password = optProxyPassword ? optProxyPassword.value : "";
      var payload = {
        mode: mode,
        protocol: protocol,
        host: host,
        port: port,
        username: username ? username : null,
        password: password ? password : null,
        clearPassword: Boolean(proxyClearPasswordPending)
      };

      if (!IS_TAURI || typeof Bridge.saveProxyPrefs !== "function") {
        var previewView = {
          mode: mode,
          protocol: protocol,
          host: host,
          port: port,
          username: username ? username : null,
          hasPassword: Boolean(password || (proxyHasSavedPassword && !proxyClearPasswordPending))
        };
        try {
          window.localStorage.setItem(PROXY_STORE_KEY, JSON.stringify(previewView));
        } catch (err) { /* ignore */ }
        applyProxyView(previewView);
        toast("已保存代理设置（浏览器预览模式）");
        return;
      }

      setProxyBusy(true);
      Bridge.saveProxyPrefs(payload)
        .then(function (view) {
          applyProxyView(view);
          toast("已保存代理设置并应用");
        })
        .catch(function (err) {
          var msg = window.RCErrorDisplay
            ? window.RCErrorDisplay.formatSummary(err, String(err))
            : String(err);
          setProxyStatusMessage("保存代理失败：" + msg, true);
          toast("保存代理失败：" + msg);
        })
        .then(function () {
          setProxyBusy(false);
        });
    });

    [optProxyHost, optProxyPort, optProxyUsername, optProxyPassword].forEach(function (inp) {
      if (!inp) return;
      inp.addEventListener("keydown", function (e) {
        if (e.isComposing || e.keyCode === 229) return;
        if (e.key === "Enter") {
          e.preventDefault();
          btnProxySave.click();
        }
      });
    });
  }

})();
