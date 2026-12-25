/* app.js —— 主窗口 P1 / P2 / P3 入口编排器与 Tauri IPC 事件订阅
 *
 * 模块加载顺序（由 index.html 维护，须位于 mock/bridge/error-display/markdown/local-controlled/overlay 之后）：
 *   1. app-state.js          —— 共享状态、DOM 缓存、常量、通用弹窗/剪贴板工具与设备模型规范化
 *   2. app-nav.js            —— 标题栏、侧栏、三页路由与我的设备实时同步
 *   3. app-p1.js             —— P1 设备主页：WoL 唤醒、壁纸快照、活跃会话态、控制端横幅与卡片交互
 *   4. app-session-launch.js —— 远控会话与工具发起、目标解析、密码弹窗与接管确认弹窗
 *   5. app-p2-host.js        —— P2 远程协助页、服务器设备码、被控服务状态、审批与验证码弹窗
 *   6. app-p3-devices.js     —— P3 全部设备页、设备信息/重命名/移除弹窗与右键上下文菜单
 *   7. app-remote-update.js  —— 自动更新版本缓存与主窗无头远程升级控制器（A1 + A3）
 *   8. app-permissions.js    —— macOS TCC 权限引导弹窗、启动自检与顶部横幅
 *   9. app-gate.js           —— 双阶强门禁（服务器锚定 / 登录 / 注册 / 强制改密）与账号改密弹窗
 *  10. app.js                —— 本入口编排器（启动状态初始化与 Tauri 事件订阅）
 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  function wireTauriEvents(ctx) {
    var Bridge = ctx.Bridge;
    var Overlay = ctx.Overlay;
    var state = ctx.state;

    if (typeof Bridge.onGateStatus === "function") {
      Bridge.onGateStatus(function (snap) {
        if (!snap || snap.gate !== "authenticated") {
          if (typeof ns.resetAppWindowPicker === "function") {
            ns.resetAppWindowPicker(ctx, { clearAllActiveApps: true });
          }
          if (typeof ns.clearActivePowerCountdown === "function") {
            ns.clearActivePowerCountdown(ctx);
          }
        }
        ns.applyGateStatus(ctx, snap);
      });
    }

    if (Overlay && typeof Overlay.applyClientLockStatus === "function") {
      var syncLockControlledBanner = function (st) {
        if (st && st.locked && typeof ns.resetAppWindowPicker === "function") {
          ns.resetAppWindowPicker(ctx, { clearAllActiveApps: true });
        }
        if (!window.RCLocalControlled) return;
        if (st && st.locked) window.RCLocalControlled.clear();
        else if (state.gateStatus && state.gateStatus.gate === "authenticated") {
          window.RCLocalControlled.refresh();
        }
      };
      if (typeof Bridge.onClientLockChanged === "function") {
        Bridge.onClientLockChanged(function (st) {
          Overlay.applyClientLockStatus(st);
          syncLockControlledBanner(st);
        });
      }
      if (typeof Bridge.getClientLockStatus === "function") {
        Bridge.getClientLockStatus()
          .then(function (st) {
            Overlay.applyClientLockStatus(st);
            syncLockControlledBanner(st);
          })
          .catch(function () {});
      }
    }

    if (typeof Bridge.onTrayOpenPermissions === "function") {
      Bridge.onTrayOpenPermissions(function () {
        if (!state.gateStatus || state.gateStatus.gate !== "authenticated") return;
        if (typeof Bridge.consumeTrayPermCheck === "function") {
          Bridge.consumeTrayPermCheck().catch(function () {});
        }
        if (typeof Bridge.checkPermissions !== "function") return;
        Bridge.checkPermissions()
          .then(function (perms) {
            if (!perms || !perms.platformSupported || perms.allGranted) {
              ns.toast(ctx, "macOS 系统权限已全部授权");
              ns.checkAndRenderPermBanner(ctx);
              return;
            }
            ns.openPermissionModal(ctx, perms, { enableHostOnReady: false, startup: false });
          })
          .catch(function () {});
      });
    }

    Bridge.onHostUpdate(function (ev) {
      ns.handleHostUpdate(ctx, ev);
    });
    if (typeof Bridge.onServerStatus === "function") {
      Bridge.onServerStatus(function (snap) {
        ns.applyServerStatus(ctx, snap);
      });
    }
    if (typeof Bridge.onDeviceSnapshots === "function") {
      Bridge.onDeviceSnapshots(function (snaps) {
        ns.applyDeviceSnapshots(ctx, snaps);
      });
    }
    if (typeof Bridge.onActiveSessionsList === "function") {
      Bridge.onActiveSessionsList(function (list) {
        ns.applyActiveSessionsList(ctx, list);
      });
    }
    if (typeof Bridge.onActiveSessionState === "function") {
      Bridge.onActiveSessionState(function (raw) {
        ns.applyActiveSessionState(ctx, raw);
        if (typeof ns.handleAppWindowSessionState === "function") {
          ns.handleAppWindowSessionState(ctx, raw);
        }
      });
    }
    if (typeof Bridge.onUpdateRestartRequired === "function") {
      Bridge.onUpdateRestartRequired(function (payload) {
        ns.showUpdateRestartBanner(ctx, payload);
      });
    }
    if (typeof Bridge.onSessionUpdate === "function") {
      Bridge.onSessionUpdate(function (upd) {
        if (!upd || !upd.kind) return;
        var data = upd.data || {};
        var updSid = Number(upd.sessionId || 0);
        if (upd.kind === "tool_permissions_updated") {
          if (typeof ns.applyToolPermissionsForSid === "function") {
            ns.applyToolPermissionsForSid(ctx, updSid, data);
          }
          return;
        }
        if (upd.kind === "tool_permission_denied") {
          var deniedUi = data.ui_error || data.uiError || null;
          if (data.channel === 1 && typeof ns.markFileTransferDeniedForSid === "function") {
            ns.markFileTransferDeniedForSid(ctx, updSid);
          }
          if (window.RCErrorDisplay && deniedUi) {
            window.RCErrorDisplay.showToast(deniedUi, {
              toastFn: function (msg) {
                ns.toast(ctx, msg);
              }
            });
          } else {
            var chName = window.RCErrorDisplay
              ? window.RCErrorDisplay.channelLabel(data.channel)
              : "远程工具";
            ns.toast(ctx, "被控端已禁止本次远程协助使用" + chName);
          }
          return;
        }
        var failureToastKeysForSid = function (sid, sess) {
          var s =
            sess ||
            (sid > 0 && typeof ns.findActiveSessionById === "function"
              ? ns.findActiveSessionById(ctx, sid)
              : null);
          var norm =
            typeof ns.normalizeLaunchKey === "function"
              ? ns.normalizeLaunchKey
              : function (v) {
                  return String(v || "").trim();
                };
          var keys = [];
          if (s && s.target) {
            var tk = norm(s.target);
            if (tk) keys.push(tk);
          }
          if (s && s.deviceKey) {
            var dk = norm(s.deviceKey);
            if (dk && keys.indexOf(dk) === -1) keys.push(dk);
          }
          if (sid > 0) keys.push("sid:" + sid);
          return keys.length > 0 ? keys : ["__global__"];
        };
        if (upd.kind === "disconnected") {
          if (data.preempted) {
            failureToastKeysForSid(updSid, null).forEach(function (k) {
              ns.markFailureToastShown(ctx, k);
            });
            ns.toast(ctx, "当前连接已被其他设备接管");
          }
          return;
        }
        if (upd.kind !== "ended") return;
        var endedSess =
          updSid > 0 && typeof ns.findActiveSessionById === "function"
            ? ns.findActiveSessionById(ctx, updSid)
            : null;
        var activeRu = ctx.runtime.activeMainRemoteUpdate;
        if (
          activeRu &&
          (!updSid ||
            activeRu.sessionId === updSid ||
            (!activeRu.sessionId &&
              endedSess &&
              typeof ns.sessionMatchesDevice === "function" &&
              ns.sessionMatchesDevice(endedSess, activeRu.device)))
        ) {
          return;
        }
        var endedUi = window.RCErrorDisplay
          ? window.RCErrorDisplay.extractUiError(data)
          : null;
        var reason =
          (endedUi && endedUi.message) ||
          (data.reason ? String(data.reason) : "");
        var rawReason = data.reason ? String(data.reason) : reason;
        var recoverable = Boolean(data.recoverable);
        var isDesktopSession = Boolean(
          (endedSess && endedSess.mediaActive) ||
            (updSid > 0
              ? ctx.runtime.lastActiveWasDesktopBySid[updSid]
              : ctx.runtime.lastActiveWasDesktop)
        );
        var endedToastKeys = failureToastKeysForSid(updSid, endedSess);
        if (updSid > 0) {
          delete ctx.runtime.lastActiveWasDesktopBySid[updSid];
          if (ctx.runtime.endedDesktopConsumedBySid) {
            ctx.runtime.endedDesktopConsumedBySid[updSid] = Date.now();
            window.setTimeout(function () {
              if (ctx.runtime.endedDesktopConsumedBySid) {
                delete ctx.runtime.endedDesktopConsumedBySid[updSid];
              }
            }, 5000);
          }
        }
        if (endedUi && endedUi.code === "signal.target_in_session") {
          return;
        }
        var hasRecentToast = endedToastKeys.some(function (k) {
          return ns.hasRecentFailureToast(ctx, k);
        });
        if (
          !recoverable &&
          !isDesktopSession &&
          !hasRecentToast &&
          reason &&
          rawReason !== "用户主动断开" &&
          rawReason !== "已主动断开远控会话"
        ) {
          endedToastKeys.forEach(function (k) {
            ns.markFailureToastShown(ctx, k);
          });
          if (window.RCErrorDisplay && endedUi) {
            window.RCErrorDisplay.showToast(endedUi, {
              toastFn: function (msg) {
                ns.toast(ctx, msg);
              }
            });
          } else {
            ns.toast(ctx, "连接失败：" + reason);
          }
        }
      });
    }
    if (typeof Bridge.onPortmapConflict === "function") {
      Bridge.onPortmapConflict(function (ev) {
        if (!ev || typeof ev !== "object") return;
        var dev = ev.deviceName ? String(ev.deviceName) : "";
        var ruleName = ev.name ? String(ev.name) : "";
        var portNum = Number(ev.localPort || ev.local_port || 0);
        var devPrefix = dev ? "设备「" + dev + "」" : "";
        var rulePart = ruleName
          ? "端口映射「" + ruleName + "」" + (portNum > 0 ? "（本地端口 " + portNum + "）" : "")
          : portNum > 0
            ? "端口映射（本地端口 " + portNum + "）"
            : "端口映射";
        ns.toast(ctx, devPrefix + rulePart + "与其他会话端口冲突，已自动暂停");
      });
    }
    if (typeof Bridge.onDeviceStatusChanged === "function") {
      Bridge.onDeviceStatusChanged(function (ev) {
        ns.applyDeviceStatusChanged(ctx, ev);
      });
    }
    if (typeof Bridge.onDeviceWolChanged === "function") {
      Bridge.onDeviceWolChanged(function (ev) {
        ns.applyDeviceWolChanged(ctx, ev);
      });
    }
    if (typeof Bridge.onDevicePowerChanged === "function") {
      Bridge.onDevicePowerChanged(function (ev) {
        if (typeof ns.applyDevicePowerChanged === "function") {
          ns.applyDevicePowerChanged(ctx, ev);
        }
      });
    }
    if (typeof Bridge.onPowerActionStatus === "function") {
      Bridge.onPowerActionStatus(function (ev) {
        if (typeof ns.applyPowerActionStatus === "function") {
          ns.applyPowerActionStatus(ctx, ev);
        }
      });
    }
    if (typeof Bridge.onDeviceControlState === "function") {
      Bridge.onDeviceControlState(function (ev) {
        ns.applyDeviceControlStateChanged(ctx, ev);
      });
    }
    if (typeof Bridge.onAuthKicked === "function") {
      Bridge.onAuthKicked(function (payload) {
        if (typeof ns.resetAppWindowPicker === "function") {
          ns.resetAppWindowPicker(ctx, { clearAllActiveApps: true });
        }
        var kickedUi = (payload && (payload.uiError || payload.ui_error)) || null;
        var reason = (payload && payload.reason) || "请重新登录";
        if (window.RCErrorDisplay && kickedUi) {
          window.RCErrorDisplay.present(kickedUi, {
            toastFn: function (msg) {
              ns.toast(ctx, msg);
            },
            onAction: function (action) {
              if (action === "relogin") ns.refreshGateStatus(ctx);
            }
          });
        } else {
          ns.toast(ctx, "账号会话已强制注销：" + reason);
        }
        ns.refreshGateStatus(ctx);
      });
    }
    if (typeof Bridge.onDockConnectDevice === "function") {
      Bridge.onDockConnectDevice(function (payload) {
        if (!payload || !payload.target) return;
        var target = String(payload.target);
        var name = payload.name ? String(payload.name) : "";
        var dockSess = ns.findActiveSessionForDevice(ctx, {
          addr: target,
          deviceId: target,
          name: name
        });
        var alreadyActive = Boolean(dockSess && dockSess.active);
        var openPickerSid =
          typeof ns.getAppWindowPickerSessionId === "function"
            ? ns.getAppWindowPickerSessionId()
            : null;
        var pickerMatchesDock = Boolean(
          typeof ns.isAppWindowPickerOpen === "function" &&
            ns.isAppWindowPickerOpen() &&
            openPickerSid &&
            dockSess &&
            Number(openPickerSid) === Number(dockSess.sessionId)
        );
        var skipBackendSync = Boolean(alreadyActive && !dockSess.mediaActive && pickerMatchesDock);
        if (typeof ns.resetAppWindowPicker === "function") {
          ns.resetAppWindowPicker(ctx, {
            skipBackendSync: skipBackendSync
          });
        }
        if (alreadyActive) {
          if (dockSess.mediaActive) {
            ns.focusSessionWindow(ctx, dockSess.sessionId || null);
          } else {
            var syncedClose = false;
            var syncClose = function () {
              if (syncedClose || !skipBackendSync) return;
              if (typeof ns.isAppWindowPickerOpen === "function" && ns.isAppWindowPickerOpen()) {
                syncedClose = true;
                return;
              }
              if (ctx.runtime.activeModal) return;
              syncedClose = true;
              if (typeof Bridge.windowModeSetPickerOpen === "function") {
                Bridge.windowModeSetPickerOpen(false, dockSess.sessionId || null).catch(function () {});
              }
            };
            Promise.resolve(
              ns.launchSessionWithTarget(
                ctx,
                target,
                false,
                null,
                name || dockSess.deviceName || null,
                false,
                false,
                skipBackendSync ? { onFlowSettled: syncClose } : null
              )
            ).then(syncClose, syncClose);
          }
          return;
        }
        ns.connectToTarget(ctx, target, {
          watchOnly: false,
          promptPassword: Boolean(payload.requiresPassword),
          displayName: name || undefined
        });
      });
    }
    if (typeof ns.wireAppWindowPicker === "function") {
      ns.wireAppWindowPicker(ctx);
    }
  }

  /* ── 启动（§2 初始状态）─────────────────────────────────────── */
  function boot() {
    if (typeof ns.createAppContext !== "function") return;
    var ctx = ns.createAppContext();
    var dom = ctx.dom;
    var state = ctx.state;

    /* Tauri 真窗口：原生标题栏（titleBarStyle: Overlay）已提供交通灯，
     * 打 .is-tauri 让自绘交通灯隐藏（overlay.css），浏览器预览时保留以便比对设计稿。 */
    if (window.__TAURI_INTERNALS__ || window.__TAURI__) {
      document.body.classList.add("is-tauri");
    }

    ns.wireTitlebar(ctx);
    ns.wireSidebarGroups();
    ns.wireP1(ctx);
    ns.wireP2(ctx);
    ns.wireP3(ctx);
    if (typeof ns.wirePowerUi === "function") ns.wirePowerUi(ctx);
    ns.wirePermBanner(ctx);
    ns.wireGateOverlay(ctx);
    if (window.RCLocalControlled) window.RCLocalControlled.init();
    ns.renderSidebar(ctx);

    if (ctx.IS_TAURI) {
      /* 真实桌面端：启动期间激活门禁加载态，待 getGateStatus() 回填后决定解锁主界面或显示门禁 1/2 */
      if (dom.gateOverlay) {
        dom.gateOverlay.hidden = false;
        ns.showGateStep(ctx, "loading");
      }
      if (dom.pages.p2) dom.pages.p2.classList.add("is-booting");
      state.allowAssist = false;
      if (dom.p2Allow) dom.p2Allow.checked = false;
      state.deviceId = null;
      state.sidebarKey = "all";
      ns.go(ctx, "p3", "all");
      ns.renderP2DeviceId(ctx);
    } else {
      /* 浏览器静态预览：默认开启远程协助并选中 yii's MacBook Pro → P1（08 §2） */
      if (dom.gateOverlay) dom.gateOverlay.hidden = true;
      state.allowAssist = true;
      if (dom.p2Allow) dom.p2Allow.checked = true;
      state.deviceId = ctx.MOCK.defaultDeviceId;
      state.sidebarKey = "device:" + ctx.MOCK.defaultDeviceId;
      ns.go(ctx, "p1");
    }

    ns.renderP2Body(ctx);
    ns.renderP2Code(ctx);
    ns.renderP2SessionBar(ctx);
    ns.updateConnectState(ctx);

    if (ctx.IS_TAURI) {
      var finishBootSync = function () {
        if (!dom.pages.p2 || !dom.pages.p2.classList.contains("is-booting")) return;
        window.requestAnimationFrame(function () {
          if (dom.pages.p2) dom.pages.p2.classList.remove("is-booting");
        });
      };
      window.setTimeout(finishBootSync, 350);

      wireTauriEvents(ctx);
      ns.refreshGateStatus(ctx).then(finishBootSync, finishBootSync);
    }

    ns.applyHashRoute(ctx);
    window.addEventListener("hashchange", function () {
      ns.applyHashRoute(ctx);
    });
    if (ctx.IS_TAURI) {
      var handleForegroundResume = function () {
        if (document.hidden) return;
        if (!state.gateStatus || state.gateStatus.gate !== "authenticated") return;
        ns.refreshMyDevicesIfStale(ctx);
        ns.runSilentUpdateCheckIfStale(ctx, false);
      };
      window.addEventListener("focus", handleForegroundResume);
      document.addEventListener("visibilitychange", function () {
        if (!document.hidden) handleForegroundResume();
      });
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", boot);
  } else {
    boot();
  }
})();
