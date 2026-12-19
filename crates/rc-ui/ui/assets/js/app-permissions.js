/* app-permissions.js —— macOS TCC 权限引导弹窗、启动自检与顶部横幅（权限 + 后台升级重启） */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  function openPermissionModal(ctx, initialPerms, opts) {
    if (ctx.runtime.permModalOpen) return;
    ctx.runtime.permModalOpen = true;
    var modalOpts = opts || {};
    var enableHostOnReady = modalOpts.enableHostOnReady !== false;
    var isStartup = Boolean(modalOpts.startup);
    var closed = false;
    var body = ns.el("div", "rc-perm-body");
    var listEl = ns.el("div", "rc-perm-list");
    var hintEl = ns.el("p", "rc-perm-hint");
    body.appendChild(listEl);
    body.appendChild(hintEl);

    function renderPermContent(perms) {
      listEl.textContent = "";
      var items = [
        {
          name: "屏幕录制（必需）",
          granted: Boolean(perms && perms.screenRecording),
          required: true,
          kind: "screen_recording",
          canRequest: true
        },
        {
          name: "辅助功能（必需）",
          granted: Boolean(perms && perms.accessibility),
          required: true,
          kind: "accessibility",
          canRequest: false
        },
        {
          name: "输入监控（可选）",
          granted: Boolean(perms && perms.inputMonitoring),
          required: false,
          kind: "input_monitoring",
          canRequest: false
        }
      ];

      items.forEach(function (item) {
        var row = ns.el("div", "rc-perm-row");
        var info = ns.el("div", "rc-perm-row__info");
        info.appendChild(ns.el("span", "rc-perm-row__name", item.name));

        var pillCls = item.granted
          ? "rc-perm-pill rc-perm-pill--ok"
          : item.required
            ? "rc-perm-pill rc-perm-pill--missing"
            : "rc-perm-pill rc-perm-pill--optional";
        info.appendChild(ns.el("span", pillCls, item.granted ? "已授权" : "未授权"));
        row.appendChild(info);

        if (!item.granted) {
          var rowActions = ns.el("div", "rc-perm-row__actions");
          if (item.canRequest) {
            var reqBtn = ns.el("button", "rc-btn rc-btn--secondary rc-perm-btn", "请求授权");
            reqBtn.type = "button";
            reqBtn.addEventListener("click", function () {
              reqBtn.disabled = true;
              ctx.Bridge.requestScreenRecordingPermission()
                .then(function () {
                  if (closed) return null;
                  return ctx.Bridge.checkPermissions();
                })
                .then(function (latest) {
                  if (closed || !latest) return;
                  renderPermContent(latest);
                })
                .catch(function (err) {
                  ns.toast(ctx, "请求屏幕录制授权失败：" + err);
                })
                .then(function () {
                  reqBtn.disabled = false;
                });
            });
            rowActions.appendChild(reqBtn);
          }

          var openBtn = ns.el("button", "rc-btn rc-btn--secondary rc-perm-btn", "系统设置");
          openBtn.type = "button";
          openBtn.addEventListener("click", function () {
            ctx.Bridge.openPermissionSettings(item.kind).catch(function (err) {
              ns.toast(ctx, "打开系统设置失败：" + err);
            });
          });
          rowActions.appendChild(openBtn);
          row.appendChild(rowActions);
        }

        listEl.appendChild(row);
      });

      var restartNotice =
        perms && typeof perms.restartHint === "string" && perms.restartHint.trim()
          ? perms.restartHint.trim()
          : "授权勾选后若状态未立即更新，请重启 RabbitControl 使其生效。";
      hintEl.textContent = restartNotice;
    }

    renderPermContent(initialPerms);

    var actions = ns.el("div", "rc-modal__actions");
    var cancelBtn = ns.el(
      "button",
      "rc-btn rc-btn--secondary",
      isStartup ? "跳过，先使用控制端" : "取消"
    );
    cancelBtn.type = "button";
    var recheckBtn = ns.el(
      "button",
      "rc-btn rc-btn--primary",
      enableHostOnReady ? "重新检测并开启" : "重新检测"
    );
    recheckBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(recheckBtn);

    cancelBtn.addEventListener("click", function () {
      ns.closeModal(ctx);
    });

    recheckBtn.addEventListener("click", function () {
      if (recheckBtn.disabled) return;
      recheckBtn.disabled = true;
      recheckBtn.textContent = "检测中…";
      ctx.Bridge.checkPermissions()
        .then(function (latest) {
          if (closed) return;
          if (!latest || !latest.platformSupported || latest.hostReady) {
            closed = true;
            ctx.runtime.permModalOpen = false;
            ns.closeModal(ctx, true);
            if (enableHostOnReady) {
              ns.enableHostService(ctx);
            } else {
              checkAndRenderPermBanner(ctx);
              ns.toast(ctx, "系统权限已就绪");
            }
            return;
          }
          renderPermContent(latest);
          recheckBtn.disabled = false;
          recheckBtn.textContent = enableHostOnReady ? "重新检测并开启" : "重新检测";
          ns.toast(ctx, "仍有必需权限未授权，请完成授权后再试");
        })
        .catch(function (err) {
          if (closed) return;
          recheckBtn.disabled = false;
          recheckBtn.textContent = enableHostOnReady ? "重新检测并开启" : "重新检测";
          ns.toast(ctx, "检测系统权限失败：" + err);
        });
    });

    ns.showModal(ctx, {
      title: enableHostOnReady
        ? "开启远程协助前需要授权"
        : isStartup
          ? "启动系统权限检查"
          : "授予 macOS 远程控制权限",
      desc: isStartup
        ? "系统检测到以下 macOS 被控端必需权限尚未开启；若仅作为控制端远控其他设备，可点击「跳过，先使用控制端」（下次启动仍会再次检查）："
        : "macOS 需要以下系统权限才能共享画面并响应远端键鼠控制：",
      content: body,
      actions: actions,
      modalClass: "rc-modal--wide",
      focusEl: recheckBtn,
      onCancel: function () {
        closed = true;
        ctx.runtime.permModalOpen = false;
      }
    });
  }

  function runStartupPermissionCheckOnce(ctx) {
    if (!ctx.IS_TAURI) return;
    if (typeof ctx.Bridge.checkPermissions !== "function") return;
    var consumePromise =
      typeof ctx.Bridge.consumeTrayPermCheck === "function"
        ? ctx.Bridge.consumeTrayPermCheck().catch(function () {
            return false;
          })
        : Promise.resolve(false);
    consumePromise
      .then(function (fromTray) {
        if (fromTray) {
          ctx.runtime.startupPermCheckedThisLaunch = true;
          return ctx.Bridge.checkPermissions().then(function (perms) {
            if (!perms || !perms.platformSupported || perms.allGranted) {
              ns.toast(ctx, "macOS 系统权限已全部授权");
              checkAndRenderPermBanner(ctx);
              return;
            }
            openPermissionModal(ctx, perms, { enableHostOnReady: false, startup: false });
          });
        }
        if (ctx.runtime.startupPermCheckedThisLaunch) return null;
        ctx.runtime.startupPermCheckedThisLaunch = true;
        return ctx.Bridge.checkPermissions().then(function (perms) {
          if (!perms || !perms.platformSupported || perms.hostReady) return;
          openPermissionModal(ctx, perms, { enableHostOnReady: false, startup: true });
        });
      })
      .catch(function () {});
  }

  function syncPermBannerVisibility(ctx) {
    var permBanner = ctx.dom.permBanner;
    if (!permBanner) return;
    if (
      !ctx.IS_TAURI ||
      !ctx.state.gateStatus ||
      ctx.state.gateStatus.gate !== "authenticated" ||
      ctx.state.route !== "p2" ||
      ctx.state.permBannerDismissed
    ) {
      permBanner.hidden = true;
      return;
    }
    var perms = ctx.runtime.lastPermSnapshot;
    if (!perms || !perms.platformSupported || perms.hostReady) {
      permBanner.hidden = true;
      return;
    }
    var missing =
      Array.isArray(perms.missingRequired) && perms.missingRequired.length > 0
        ? perms.missingRequired.join("、")
        : "屏幕录制、辅助功能";
    if (ctx.dom.permBannerText) {
      ctx.dom.permBannerText.textContent =
        "本机 macOS 缺少「" + missing + "」权限，作为被控端暂无法共享本机画面或接收键鼠输入";
    }
    permBanner.hidden = false;
  }

  function checkAndRenderPermBanner(ctx) {
    var permBanner = ctx.dom.permBanner;
    if (!ctx.IS_TAURI || !permBanner || typeof ctx.Bridge.checkPermissions !== "function") return;
    if (!ctx.state.gateStatus || ctx.state.gateStatus.gate !== "authenticated") {
      permBanner.hidden = true;
      return;
    }
    syncPermBannerVisibility(ctx);
    ctx.Bridge.checkPermissions()
      .then(function (perms) {
        ctx.runtime.lastPermSnapshot = perms;
        syncPermBannerVisibility(ctx);
      })
      .catch(function () {});
  }

  function wirePermBanner(ctx) {
    var dom = ctx.dom;
    if (dom.btnGrantPerms) {
      dom.btnGrantPerms.addEventListener("click", function () {
        var openModalWith = function (perms) {
          openPermissionModal(ctx, perms, { enableHostOnReady: false });
        };
        if (ctx.runtime.lastPermSnapshot) {
          openModalWith(ctx.runtime.lastPermSnapshot);
          return;
        }
        ctx.Bridge.checkPermissions()
          .then(openModalWith)
          .catch(function (err) {
            ns.toast(ctx, "检查权限失败：" + err);
          });
      });
    }
    if (dom.btnRecheckPerms) {
      dom.btnRecheckPerms.addEventListener("click", function () {
        ctx.state.permBannerDismissed = false;
        checkAndRenderPermBanner(ctx);
      });
    }
    if (dom.btnDismissPerms) {
      dom.btnDismissPerms.addEventListener("click", function () {
        ctx.state.permBannerDismissed = true;
        if (dom.permBanner) dom.permBanner.hidden = true;
      });
    }
    if (dom.btnRestartForUpdate) {
      dom.btnRestartForUpdate.addEventListener("click", function () {
        if (!ctx.IS_TAURI || typeof ctx.Bridge.restartAppForUpdate !== "function") return;
        dom.btnRestartForUpdate.disabled = true;
        dom.btnRestartForUpdate.textContent = "正在重启…";
        ctx.Bridge.restartAppForUpdate().catch(function (err) {
          dom.btnRestartForUpdate.disabled = false;
          dom.btnRestartForUpdate.textContent = "立即重启";
          ns.toast(ctx, "重启应用失败：" + err);
        });
      });
    }
    if (dom.btnDismissUpdateRestart) {
      dom.btnDismissUpdateRestart.addEventListener("click", function () {
        if (dom.updateRestartBanner) dom.updateRestartBanner.hidden = true;
      });
    }
  }

  function showUpdateRestartBanner(ctx, payload) {
    var dom = ctx.dom;
    var ver = payload && payload.latestVersion ? String(payload.latestVersion).trim() : "";
    var msg = ver
      ? "应用已在后台更新至 v" + ver + "，当前远控结束后重启即可生效"
      : "应用已在后台更新至新版，当前远控结束后重启即可生效";
    if (dom.updateRestartBannerText) {
      dom.updateRestartBannerText.textContent = msg;
    }
    if (dom.btnRestartForUpdate) {
      dom.btnRestartForUpdate.disabled = false;
      dom.btnRestartForUpdate.textContent = "立即重启";
    }
    if (dom.updateRestartBanner) {
      dom.updateRestartBanner.hidden = false;
    }
    ns.toast(ctx, msg);
  }

  ns.openPermissionModal = openPermissionModal;
  ns.runStartupPermissionCheckOnce = runStartupPermissionCheckOnce;
  ns.syncPermBannerVisibility = syncPermBannerVisibility;
  ns.checkAndRenderPermBanner = checkAndRenderPermBanner;
  ns.wirePermBanner = wirePermBanner;
  ns.showUpdateRestartBanner = showUpdateRestartBanner;
})();
