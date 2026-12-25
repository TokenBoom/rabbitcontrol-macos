/* settings-general.js —— 常规设置（自启/防休眠/锐化/默认画质与连接模式/关窗/WoL/路径/更新镜像） */
(function () {
  "use strict";

  var ns = (globalThis.__rcSettings = globalThis.__rcSettings || {});
  var Bridge = ns.Bridge;
  var IS_TAURI = ns.IS_TAURI;
  var toast = ns.toast;

  /* ── 常规：开机自启、防休眠、关闭窗口行为、远程开机与文件传输存储路径（Tauri 持久化 prefs.json）+ 系统后台服务托管 ── */
  var optAutostart = document.getElementById("opt-autostart");
  var descAutostart = document.getElementById("desc-autostart");
  var optAwake = document.getElementById("opt-awake");
  var optStillRefinement = document.getElementById("opt-still-refinement");
  var optCloseWindow = document.getElementById("opt-close-window");
  var optAllowWol = document.getElementById("opt-allow-wol");
  var optAllowRemotePower = document.getElementById("opt-allow-remote-power");
  var optConfirmRemotePower = document.getElementById("opt-confirm-remote-power");
  var descRemotePowerService = document.getElementById("desc-remote-power-service");
  var optDownloadPath = document.getElementById("opt-download-path");
  var btnChangeDownloadPath = document.getElementById("btn-change-download-path");
  var btnOpenDownloadPath = document.getElementById("btn-open-download-path");
  var optDebugLog = document.getElementById("opt-debug-log");
  var optDebugLogPath = document.getElementById("opt-debug-log-path");
  var btnOpenDebugLogDir = document.getElementById("btn-open-debug-log-dir");
  var rowCloseWindowItem = document.getElementById("row-close-window-item");
  var descCloseWindow = document.getElementById("desc-close-window");
  var groupSystemService = document.getElementById("group-system-service");
  var serviceProxyLocked = false;
  var loadedCloseToTray = null;
  var loadedAutostart = false;
  var loadedKeepAwakeMode = "never";
  var loadedStillRefinementEnabled = true;
  var loadedDebugLogEnabled = false;
  var loadedAllowRemotePower = true;
  var loadedConfirmRemotePower = true;
  var pickingDownloadPath = false;

  function syncRemotePowerServiceHint(ready) {
    if (!descRemotePowerService) return;
    descRemotePowerService.hidden = Boolean(ready);
  }

  function applyDebugLogPathText(path) {
    if (!optDebugLogPath) return;
    var text = typeof path === "string" && path.trim() ? path.trim() : "未配置";
    optDebugLogPath.textContent = text;
    optDebugLogPath.title = text;
  }

  function awakeModeLabel(mode) {
    if (mode === "10m") return "10 分钟";
    if (mode === "30m") return "30 分钟";
    if (mode === "1h") return "1 小时";
    return "永不";
  }

  function applyDownloadPathText(path) {
    if (!optDownloadPath) return;
    var text = typeof path === "string" && path.trim() ? path.trim() : "未配置";
    optDownloadPath.textContent = text;
    optDownloadPath.title = text;
  }

  function syncCloseWindowAvailability(rep) {
    var unsupported = Boolean(rep && rep.supported === false);
    if (rowCloseWindowItem) rowCloseWindowItem.hidden = unsupported;
    if (groupSystemService) groupSystemService.hidden = unsupported;
    serviceProxyLocked = Boolean(
      rep && rep.supported !== false && (rep.proxyActive || (rep.installed && !rep.manualStopped))
    );
    if (rep && rep.supported !== false) {
      syncRemotePowerServiceHint(Boolean(rep.installed && rep.daemonRunning));
    }
    if (descAutostart) {
      var sysInstalled = Boolean(rep && rep.supported !== false && rep.installed);
      descAutostart.textContent = sysInstalled
        ? "系统级后台服务已接管被控端开机常驻；此开关额外控制登录后是否自动弹出主窗口。"
        : "登录后自动启动 RabbitControl 客户端。";
    }
    if (optCloseWindow) {
      if (serviceProxyLocked) {
        optCloseWindow.value = "tray";
        optCloseWindow.disabled = true;
      } else {
        optCloseWindow.disabled = false;
        if (typeof loadedCloseToTray === "boolean") {
          optCloseWindow.value = loadedCloseToTray ? "tray" : "quit";
        }
      }
    }
    if (descCloseWindow) {
      descCloseWindow.hidden = !serviceProxyLocked;
      if (serviceProxyLocked) {
        descCloseWindow.textContent =
          "已启用系统级后台被控服务，关闭主窗口固定隐藏到顶部菜单栏；如需完全停止请使用「整体退出」。";
      }
    }
  }

  if (IS_TAURI && typeof Bridge.getGeneralPrefs === "function") {
    Bridge.getGeneralPrefs()
      .then(function (gp) {
        if (gp && optAutostart && typeof gp.autostart === "boolean") {
          loadedAutostart = gp.autostart;
          optAutostart.checked = gp.autostart;
        }
        if (gp && optAwake && typeof gp.keepAwakeMode === "string" && gp.keepAwakeMode) {
          loadedKeepAwakeMode = gp.keepAwakeMode;
          optAwake.value = gp.keepAwakeMode;
        }
        if (gp && optCloseWindow && typeof gp.closeToTray === "boolean") {
          loadedCloseToTray = gp.closeToTray;
          if (!serviceProxyLocked) {
            optCloseWindow.value = gp.closeToTray ? "tray" : "quit";
          }
        }
        if (gp && typeof gp.fileTransferDir === "string") {
          applyDownloadPathText(gp.fileTransferDir);
        }
        if (gp && optAllowWol && typeof gp.allowWol === "boolean") {
          optAllowWol.checked = gp.allowWol;
        }
        if (gp && optAllowRemotePower && typeof gp.allowRemotePower === "boolean") {
          loadedAllowRemotePower = gp.allowRemotePower;
          optAllowRemotePower.checked = gp.allowRemotePower;
        }
        if (gp && optConfirmRemotePower && typeof gp.confirmRemotePowerWhenActive === "boolean") {
          loadedConfirmRemotePower = gp.confirmRemotePowerWhenActive;
          optConfirmRemotePower.checked = gp.confirmRemotePowerWhenActive;
        }
        if (gp && typeof gp.powerServiceReady === "boolean") {
          syncRemotePowerServiceHint(gp.powerServiceReady);
        }
        if (gp && optDebugLog && typeof gp.debugLogEnabled === "boolean") {
          loadedDebugLogEnabled = gp.debugLogEnabled;
          optDebugLog.checked = gp.debugLogEnabled;
        }
        if (gp && typeof gp.debugLogDir === "string") {
          applyDebugLogPathText(gp.debugLogDir);
        }
      })
      .catch(function () {
        applyDownloadPathText("读取失败");
        applyDebugLogPathText("读取失败");
      });
    if (optAutostart) {
      optAutostart.addEventListener("change", function () {
        if (typeof Bridge.saveGeneralPrefs !== "function") return;
        var prev = loadedAutostart;
        var desired = Boolean(optAutostart.checked);
        optAutostart.disabled = true;
        Bridge.saveGeneralPrefs({ autostart: desired })
          .then(function (saved) {
            var actual = saved && typeof saved.autostart === "boolean" ? saved.autostart : desired;
            loadedAutostart = actual;
            optAutostart.checked = actual;
            toast(actual ? "已开启开机自启动" : "已关闭开机自启动");
          })
          .catch(function (err) {
            optAutostart.checked = prev;
            toast("保存开机自启动失败：" + String(err));
          })
          .then(function () {
            optAutostart.disabled = false;
          });
      });
    }
    if (optAwake) {
      optAwake.addEventListener("change", function () {
        if (typeof Bridge.saveGeneralPrefs !== "function") return;
        var prev = loadedKeepAwakeMode;
        var desired = String(optAwake.value || "never");
        optAwake.disabled = true;
        Bridge.saveGeneralPrefs({ keepAwakeMode: desired })
          .then(function (saved) {
            var actual =
              saved && typeof saved.keepAwakeMode === "string" && saved.keepAwakeMode
                ? saved.keepAwakeMode
                : desired;
            loadedKeepAwakeMode = actual;
            optAwake.value = actual;
            toast(
              actual === "never"
                ? "已关闭保持唤醒（恢复系统默认睡眠策略）"
                : "已开启防系统休眠（" + awakeModeLabel(actual) + "）"
            );
          })
          .catch(function (err) {
            optAwake.value = prev;
            toast("设置保持唤醒失败：" + String(err));
          })
          .then(function () {
            optAwake.disabled = false;
          });
      });
    }
    if (optAllowWol) {
      optAllowWol.addEventListener("change", function () {
        if (typeof Bridge.saveGeneralPrefs !== "function") return;
        var desired = Boolean(optAllowWol.checked);
        optAllowWol.disabled = true;
        Bridge.saveGeneralPrefs({ allowWol: desired })
          .then(function (saved) {
            if (saved && typeof saved.allowWol === "boolean") {
              optAllowWol.checked = saved.allowWol;
            }
            toast(desired ? "已开启允许通过远程开机启动" : "已关闭远程开机启动");
          })
          .catch(function (err) {
            optAllowWol.checked = !desired;
            toast("保存远程开机设置失败：" + String(err));
          })
          .then(function () {
            optAllowWol.disabled = false;
          });
      });
    }
    if (optAllowRemotePower) {
      optAllowRemotePower.addEventListener("change", function () {
        if (typeof Bridge.saveGeneralPrefs !== "function") return;
        var prev = loadedAllowRemotePower;
        var desired = Boolean(optAllowRemotePower.checked);
        optAllowRemotePower.disabled = true;
        Bridge.saveGeneralPrefs({ allowRemotePower: desired })
          .then(function (saved) {
            var actual =
              saved && typeof saved.allowRemotePower === "boolean"
                ? saved.allowRemotePower
                : desired;
            loadedAllowRemotePower = actual;
            optAllowRemotePower.checked = actual;
            if (saved && typeof saved.powerServiceReady === "boolean") {
              syncRemotePowerServiceHint(saved.powerServiceReady);
            }
            toast(actual ? "已允许本机接受远程重启 / 关机" : "已关闭远程重启 / 关机权限");
          })
          .catch(function (err) {
            optAllowRemotePower.checked = prev;
            toast("保存远程电源设置失败：" + String(err));
          })
          .then(function () {
            optAllowRemotePower.disabled = false;
          });
      });
    }
    if (optConfirmRemotePower) {
      optConfirmRemotePower.addEventListener("change", function () {
        if (typeof Bridge.saveGeneralPrefs !== "function") return;
        var prev = loadedConfirmRemotePower;
        var desired = Boolean(optConfirmRemotePower.checked);
        optConfirmRemotePower.disabled = true;
        Bridge.saveGeneralPrefs({ confirmRemotePowerWhenActive: desired })
          .then(function (saved) {
            var actual =
              saved && typeof saved.confirmRemotePowerWhenActive === "boolean"
                ? saved.confirmRemotePowerWhenActive
                : desired;
            loadedConfirmRemotePower = actual;
            optConfirmRemotePower.checked = actual;
            toast(
              actual
                ? "已开启活跃桌面远程重启 / 关机倒计时确认"
                : "已关闭活跃桌面远程重启 / 关机倒计时确认"
            );
          })
          .catch(function (err) {
            optConfirmRemotePower.checked = prev;
            toast("保存远程电源确认设置失败：" + String(err));
          })
          .then(function () {
            optConfirmRemotePower.disabled = false;
          });
      });
    }
    if (optCloseWindow) {
      optCloseWindow.addEventListener("change", function () {
        if (serviceProxyLocked) {
          optCloseWindow.value = "tray";
          return;
        }
        if (typeof Bridge.saveGeneralPrefs !== "function") return;
        var closeToTray = optCloseWindow.value !== "quit";
        Bridge.saveGeneralPrefs({ closeToTray: closeToTray })
          .then(function () {
            loadedCloseToTray = closeToTray;
            toast(closeToTray ? "关闭主窗口时将隐藏到顶部菜单栏" : "关闭主窗口时将退出主程序");
          })
          .catch(function (err) {
            toast("保存窗口行为失败：" + String(err));
          });
      });
    }
    if (optDebugLog) {
      optDebugLog.addEventListener("change", function () {
        if (typeof Bridge.saveGeneralPrefs !== "function") return;
        var prev = loadedDebugLogEnabled;
        var desired = Boolean(optDebugLog.checked);
        optDebugLog.disabled = true;
        Bridge.saveGeneralPrefs({ debugLogEnabled: desired })
          .then(function (saved) {
            var actual =
              saved && typeof saved.debugLogEnabled === "boolean"
                ? saved.debugLogEnabled
                : desired;
            loadedDebugLogEnabled = actual;
            optDebugLog.checked = actual;
            if (saved && typeof saved.debugLogDir === "string") {
              applyDebugLogPathText(saved.debugLogDir);
            }
            toast(actual ? "已开启 1 秒帧级调试日志输出" : "已关闭调试日志输出");
          })
          .catch(function (err) {
            optDebugLog.checked = prev;
            toast("保存调试日志设置失败：" + String(err));
          })
          .then(function () {
            optDebugLog.disabled = false;
          });
      });
    }
  } else {
    applyDownloadPathText("~/Library/Application Support/RabbitControl/Download");
    applyDebugLogPathText("~/.config/rabbitcontrol/logs");
  }

  var optCodecPrefSeg = document.getElementById("opt-codec-pref-seg");
  var descCodecPref = document.getElementById("desc-codec-pref");
  var optConnModeSeg = document.getElementById("opt-conn-mode-seg");
  var loadedCodecPref = "auto";
  var savingCodecPref = false;
  var loadedConnMode = "auto";
  var savingConnMode = false;

  var CODEC_PREF_LABELS = {
    auto: "自动均衡",
    office_clear: "办公清晰",
    ultra_low_latency: "游戏模式"
  };
  var CODEC_PREF_DESCS = {
    auto: "按网络与刷新率自动平衡画质与延迟",
    office_clear: "优先文字清晰度，推荐开启静止画面无损锐化",
    ultra_low_latency: "优先最低硬件延迟与满帧跟手，已自动暂停静止画面无损锐化"
  };
  var CONN_MODE_LABELS = {
    auto: "自动",
    p2p_only: "仅 P2P",
    tcp_relay: "TCP 中继"
  };

  function normalizeCodecPref(raw) {
    var s = String(raw || "").trim().toLowerCase();
    if (s === "office_clear" || s === "office-clear") return "office_clear";
    if (s === "ultra_low_latency" || s === "ultra-low-latency") return "ultra_low_latency";
    return "auto";
  }

  function normalizeConnMode(raw) {
    var s = String(raw || "").trim().toLowerCase();
    if (s === "p2p_only" || s === "p2p-only" || s === "p2p") return "p2p_only";
    if (s === "tcp_relay" || s === "tcp-relay" || s === "relay") return "tcp_relay";
    return "auto";
  }

  function setSegBusy(segEl, busy) {
    if (!segEl) return;
    Array.prototype.forEach.call(segEl.querySelectorAll("button"), function (btn) {
      btn.disabled = Boolean(busy);
    });
  }

  function syncCodecPrefSegUi(pref) {
    var mode = normalizeCodecPref(pref);
    loadedCodecPref = mode;
    if (optCodecPrefSeg) {
      Array.prototype.forEach.call(
        optCodecPrefSeg.querySelectorAll("[data-codec-pref]"),
        function (btn) {
          var active = btn.getAttribute("data-codec-pref") === mode;
          btn.classList.toggle("is-active", active);
          btn.setAttribute("aria-checked", active ? "true" : "false");
        }
      );
    }
    if (descCodecPref) {
      descCodecPref.textContent = CODEC_PREF_DESCS[mode] || CODEC_PREF_DESCS.auto;
    }
  }

  function syncConnModeSegUi(mode) {
    var norm = normalizeConnMode(mode);
    loadedConnMode = norm;
    if (optConnModeSeg) {
      Array.prototype.forEach.call(
        optConnModeSeg.querySelectorAll("[data-conn-mode]"),
        function (btn) {
          var active = btn.getAttribute("data-conn-mode") === norm;
          btn.classList.toggle("is-active", active);
          btn.setAttribute("aria-checked", active ? "true" : "false");
        }
      );
    }
  }

  if (IS_TAURI && typeof Bridge.getAppPrefs === "function") {
    Bridge.getAppPrefs()
      .then(function (ap) {
        if (!ap || typeof ap !== "object") return;
        if (optStillRefinement && typeof ap.stillRefinementEnabled === "boolean") {
          loadedStillRefinementEnabled = ap.stillRefinementEnabled;
          optStillRefinement.checked = ap.stillRefinementEnabled;
        }
        syncCodecPrefSegUi(ap.codecSelectionPref || "auto");
        syncConnModeSegUi(ap.connectionMode || "auto");
      })
      .catch(function () {});
    if (optStillRefinement && typeof Bridge.onStillRefinementPref === "function") {
      Bridge.onStillRefinementPref(function (enabled) {
        if (typeof enabled === "boolean") {
          loadedStillRefinementEnabled = enabled;
          optStillRefinement.checked = enabled;
        }
      });
    }
    if (optStillRefinement) {
      optStillRefinement.addEventListener("change", function () {
        if (typeof Bridge.saveStreamPrefs !== "function") return;
        var prev = loadedStillRefinementEnabled;
        var desired = Boolean(optStillRefinement.checked);
        optStillRefinement.disabled = true;
        Bridge.saveStreamPrefs({ stillRefinementEnabled: desired })
          .then(function (saved) {
            var actual =
              saved && typeof saved.stillRefinementEnabled === "boolean"
                ? saved.stillRefinementEnabled
                : desired;
            loadedStillRefinementEnabled = actual;
            optStillRefinement.checked = actual;
            toast(actual ? "已开启静止画面无损文字锐化" : "已关闭静止画面无损文字锐化");
          })
          .catch(function (err) {
            optStillRefinement.checked = prev;
            toast("保存静止画面文字锐化设置失败：" + String(err));
          })
          .then(function () {
            optStillRefinement.disabled = false;
          });
      });
    }
  }

  if (optCodecPrefSeg) {
    Array.prototype.forEach.call(
      optCodecPrefSeg.querySelectorAll("[data-codec-pref]"),
      function (btn) {
        btn.addEventListener("click", function () {
          if (savingCodecPref) return;
          var desired = normalizeCodecPref(btn.getAttribute("data-codec-pref"));
          if (desired === loadedCodecPref) return;
          var prev = loadedCodecPref;
          syncCodecPrefSegUi(desired);
          if (!IS_TAURI || typeof Bridge.saveCodecSelectionPref !== "function") {
            toast("已切换默认画质模式：" + (CODEC_PREF_LABELS[desired] || desired));
            return;
          }
          savingCodecPref = true;
          setSegBusy(optCodecPrefSeg, true);
          Bridge.saveCodecSelectionPref(desired)
            .then(function (saved) {
              var actual = normalizeCodecPref(saved || desired);
              syncCodecPrefSegUi(actual);
              toast("已保存默认画质模式：" + (CODEC_PREF_LABELS[actual] || actual));
            })
            .catch(function (err) {
              syncCodecPrefSegUi(prev);
              toast("保存默认画质模式失败：" + String(err));
            })
            .then(function () {
              savingCodecPref = false;
              setSegBusy(optCodecPrefSeg, false);
            });
        });
      }
    );
  }

  if (optConnModeSeg) {
    Array.prototype.forEach.call(
      optConnModeSeg.querySelectorAll("[data-conn-mode]"),
      function (btn) {
        btn.addEventListener("click", function () {
          if (savingConnMode) return;
          var desired = normalizeConnMode(btn.getAttribute("data-conn-mode"));
          if (desired === loadedConnMode) return;
          var prev = loadedConnMode;
          syncConnModeSegUi(desired);
          if (!IS_TAURI || typeof Bridge.saveConnectionMode !== "function") {
            toast("已切换默认连接模式：" + (CONN_MODE_LABELS[desired] || desired));
            return;
          }
          savingConnMode = true;
          setSegBusy(optConnModeSeg, true);
          Bridge.saveConnectionMode(desired)
            .then(function (saved) {
              var actual = normalizeConnMode(saved || desired);
              syncConnModeSegUi(actual);
              toast("已保存默认连接模式：" + (CONN_MODE_LABELS[actual] || actual));
            })
            .catch(function (err) {
              syncConnModeSegUi(prev);
              toast("保存默认连接模式失败：" + String(err));
            })
            .then(function () {
              savingConnMode = false;
              setSegBusy(optConnModeSeg, false);
            });
        });
      }
    );
  }

  if (btnChangeDownloadPath) {
    btnChangeDownloadPath.addEventListener("click", function () {
      if (pickingDownloadPath) return;
      if (
        !IS_TAURI ||
        typeof Bridge.pickTransferStorageDir !== "function" ||
        typeof Bridge.saveGeneralPrefs !== "function"
      ) {
        toast("浏览器预览模式，请在桌面端修改存储路径");
        return;
      }
      pickingDownloadPath = true;
      btnChangeDownloadPath.disabled = true;
      Bridge.pickTransferStorageDir()
        .then(function (picked) {
          if (typeof picked !== "string" || !picked.trim()) {
            return null;
          }
          return Bridge.saveGeneralPrefs({ fileTransferDir: picked }).then(function (saved) {
            applyDownloadPathText((saved && saved.fileTransferDir) || picked);
            toast("已更新传输文件存储路径");
          });
        })
        .catch(function (err) {
          toast("修改存储路径失败：" + String(err));
        })
        .then(function () {
          pickingDownloadPath = false;
          btnChangeDownloadPath.disabled = false;
        });
    });
  }

  if (btnOpenDownloadPath) {
    btnOpenDownloadPath.addEventListener("click", function () {
      if (!IS_TAURI || typeof Bridge.openTransferStorageDir !== "function") {
        toast("浏览器预览模式，请在桌面端打开文件夹");
        return;
      }
      Bridge.openTransferStorageDir().catch(function (err) {
        toast("打开文件夹失败：" + String(err));
      });
    });
  }

  if (btnOpenDebugLogDir) {
    btnOpenDebugLogDir.addEventListener("click", function () {
      if (!IS_TAURI || typeof Bridge.openDebugLogDir !== "function") {
        toast("浏览器预览模式，请在桌面端打开日志目录");
        return;
      }
      Bridge.openDebugLogDir().catch(function (err) {
        toast("打开日志目录失败：" + String(err));
      });
    });
  }


  /* ── 自动更新镜像加速前缀配置 ───────────────────────────── */
  var optUpdateMirror = document.getElementById("opt-update-mirror");
  var btnUpdateMirrorSave = document.getElementById("btn-update-mirror-save");
  if (optUpdateMirror && btnUpdateMirrorSave) {
    if (IS_TAURI && typeof Bridge.getUpdateMirrorUrl === "function") {
      Bridge.getUpdateMirrorUrl()
        .then(function (url) {
          if (typeof url === "string") optUpdateMirror.value = url;
        })
        .catch(function () {});
    }
    btnUpdateMirrorSave.addEventListener("click", function () {
      var raw = optUpdateMirror.value.trim();
      if (!IS_TAURI || typeof Bridge.saveUpdateMirrorUrl !== "function") {
        toast("已保存更新镜像配置（浏览器预览模式）");
        return;
      }
      btnUpdateMirrorSave.disabled = true;
      Bridge.saveUpdateMirrorUrl(raw)
        .then(function (saved) {
          optUpdateMirror.value = typeof saved === "string" ? saved : raw;
          toast(optUpdateMirror.value ? "已保存更新镜像加速前缀" : "已清除镜像，将直连 GitHub");
        })
        .catch(function (err) {
          toast("保存镜像失败：" + String(err));
        })
        .then(function () {
          btnUpdateMirrorSave.disabled = false;
        });
    });
    optUpdateMirror.addEventListener("keydown", function (e) {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter") {
        e.preventDefault();
        btnUpdateMirrorSave.click();
      }
    });
  }


  ns.syncCloseWindowAvailability = syncCloseWindowAvailability;
})();
