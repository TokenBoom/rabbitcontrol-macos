/* settings-service.js —— 系统级后台被控服务托管（macOS LaunchDaemon + LaunchAgent） */
(function () {
  "use strict";

  var ns = (globalThis.__rcSettings = globalThis.__rcSettings || {});
  var Bridge = ns.Bridge;
  var IS_TAURI = ns.IS_TAURI;
  var toast = ns.toast;

  var serviceBadge = document.getElementById("service-status-badge");
  var serviceText = document.getElementById("service-status-text");
  var serviceDetail = document.getElementById("service-status-detail");
  var serviceFvNote = document.getElementById("service-filevault-note");
  var btnServiceWake = document.getElementById("btn-service-wake");
  var btnServiceInstall = document.getElementById("btn-service-install");
  var btnServiceUninstall = document.getElementById("btn-service-uninstall");
  var btnQuitAll = document.getElementById("btn-quit-all");

  function setServiceBusy(busy) {
    if (btnServiceWake) btnServiceWake.disabled = busy;
    if (btnServiceInstall) btnServiceInstall.disabled = busy;
    if (btnServiceUninstall) btnServiceUninstall.disabled = busy;
  }

  function setInstallBtnVariant(primary) {
    if (!btnServiceInstall) return;
    btnServiceInstall.classList.toggle("rc-btn--primary", Boolean(primary));
    btnServiceInstall.classList.toggle("rc-btn--secondary", !primary);
  }

  function applyServiceStatus(rep) {
    if (typeof ns.syncCloseWindowAvailability === "function") ns.syncCloseWindowAvailability(rep);
    if (!serviceBadge || !serviceText || !serviceDetail) return;
    serviceBadge.classList.remove(
      "rc-status-badge--disabled",
      "rc-status-badge--connected",
      "rc-status-badge--error"
    );
    if (!rep) {
      serviceBadge.classList.add("rc-status-badge--disabled");
      serviceText.textContent = IS_TAURI ? "独立托管模式（未安装系统服务）" : "浏览器预览模式";
      serviceDetail.hidden = true;
      if (btnServiceWake) btnServiceWake.hidden = true;
      setInstallBtnVariant(true);
      return;
    }
    if (serviceFvNote) {
      serviceFvNote.hidden = !Boolean(rep.filevaultEnabled);
    }
    if (!rep.supported) {
      serviceBadge.classList.add("rc-status-badge--disabled");
      serviceText.textContent = "当前平台不支持系统服务安装";
      serviceDetail.textContent = rep.message || "";
      serviceDetail.hidden = !rep.message;
      if (btnServiceWake) btnServiceWake.hidden = true;
      if (btnServiceInstall) btnServiceInstall.hidden = true;
      if (btnServiceUninstall) btnServiceUninstall.hidden = true;
      return;
    }
    if (rep.installed && rep.daemonRunning && rep.agentRunning) {
      serviceBadge.classList.add("rc-status-badge--connected");
      var sessLabel = rep.sessionType === "login_window"
        ? "LoginWindow 登录前"
        : rep.sessionType === "aqua"
          ? "Aqua 桌面"
          : "后台";
      serviceText.textContent = "系统服务运行中（" + sessLabel + "）";
      if (btnServiceWake) btnServiceWake.hidden = true;
      if (btnServiceInstall) {
        btnServiceInstall.hidden = false;
        btnServiceInstall.textContent = "重新安装服务";
        setInstallBtnVariant(true);
      }
      if (btnServiceUninstall) btnServiceUninstall.hidden = false;
    } else if (rep.installed && rep.manualStopped) {
      serviceBadge.classList.add("rc-status-badge--disabled");
      serviceText.textContent = "已安装系统服务（当前已整体退出暂停）";
      if (btnServiceWake) {
        btnServiceWake.hidden = false;
        btnServiceWake.textContent = "启动后台服务";
      }
      if (btnServiceInstall) {
        btnServiceInstall.hidden = false;
        btnServiceInstall.textContent = "重新安装服务";
        setInstallBtnVariant(false);
      }
      if (btnServiceUninstall) btnServiceUninstall.hidden = false;
    } else if (rep.installed) {
      serviceBadge.classList.add("rc-status-badge--error");
      serviceText.textContent = "已安装系统服务（后台进程未响应）";
      if (btnServiceWake) {
        btnServiceWake.hidden = false;
        btnServiceWake.textContent = "启动后台服务";
      }
      if (btnServiceInstall) {
        btnServiceInstall.hidden = false;
        btnServiceInstall.textContent = "修复并重载服务";
        setInstallBtnVariant(false);
      }
      if (btnServiceUninstall) btnServiceUninstall.hidden = false;
    } else {
      serviceBadge.classList.add("rc-status-badge--disabled");
      serviceText.textContent = "未安装（当前为独立托管模式）";
      if (btnServiceWake) btnServiceWake.hidden = true;
      if (btnServiceInstall) {
        btnServiceInstall.hidden = false;
        btnServiceInstall.textContent = "安装系统后台服务";
        setInstallBtnVariant(true);
      }
      if (btnServiceUninstall) btnServiceUninstall.hidden = true;
    }
    var details = [];
    if (rep.appBundlePath) details.push("应用路径: " + rep.appBundlePath);
    if (rep.message) details.push(rep.message);
    serviceDetail.textContent = details.join(" · ");
    serviceDetail.hidden = details.length === 0;
  }

  if (IS_TAURI && typeof Bridge.getServiceStatus === "function") {
    Bridge.getServiceStatus().then(applyServiceStatus).catch(function () {
      applyServiceStatus(null);
    });
    if (typeof Bridge.onServiceStatus === "function") {
      Bridge.onServiceStatus(function (rep) {
        if (rep && typeof rep === "object") applyServiceStatus(rep);
      });
    }
  } else {
    applyServiceStatus(null);
  }

  if (btnServiceWake) {
    btnServiceWake.addEventListener("click", function () {
      if (!IS_TAURI || typeof Bridge.wakeSystemServices !== "function") {
        toast("请打包并在 macOS RabbitControl.app 中使用此功能");
        return;
      }
      setServiceBusy(true);
      Bridge.wakeSystemServices()
        .then(function (rep) {
          applyServiceStatus(rep);
          toast("已启动系统级后台服务");
        })
        .catch(function (err) {
          toast(String(err));
          if (typeof Bridge.getServiceStatus === "function") {
            Bridge.getServiceStatus().then(applyServiceStatus).catch(function () {});
          }
        })
        .then(function () {
          setServiceBusy(false);
        });
    });
  }

  if (btnServiceInstall) {
    btnServiceInstall.addEventListener("click", function () {
      if (!IS_TAURI || typeof Bridge.installSystemService !== "function") {
        toast("请打包并在 macOS RabbitControl.app 中使用此功能");
        return;
      }
      setServiceBusy(true);
      Bridge.installSystemService()
        .then(function (rep) {
          applyServiceStatus(rep);
          toast("已安装并启动系统级后台服务");
        })
        .catch(function (err) {
          toast(String(err));
        })
        .then(function () {
          setServiceBusy(false);
        });
    });
  }

  if (btnServiceUninstall) {
    btnServiceUninstall.addEventListener("click", function () {
      if (!IS_TAURI || typeof Bridge.uninstallSystemService !== "function") return;
      setServiceBusy(true);
      Bridge.uninstallSystemService()
        .then(function (rep) {
          applyServiceStatus(rep);
          toast("已卸载系统后台服务并切回独立托管模式");
        })
        .catch(function (err) {
          toast(String(err));
        })
        .then(function () {
          setServiceBusy(false);
        });
    });
  }

  if (btnQuitAll) {
    btnQuitAll.addEventListener("click", function () {
      if (!IS_TAURI || typeof Bridge.quitAppCompletely !== "function") {
        window.close();
        return;
      }
      Bridge.quitAppCompletely().catch(function (err) {
        toast("整体退出失败：" + String(err));
      });
    });
  }

})();
