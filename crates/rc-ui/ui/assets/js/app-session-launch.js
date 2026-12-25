/* app-session-launch.js —— 远控会话与工具发起、目标解析、密码弹窗与接管确认弹窗 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  function invokeFlowSettled(cb) {
    if (typeof cb === "function") cb();
  }

  function isTargetInSessionError(err) {
    if (!err) return false;
    if (typeof err === "object") {
      var ui = err.uiError || err.ui_error || (err.code ? err : null);
      if (ui && ui.code === "signal.target_in_session") return true;
    }
    var text = String((err && err.message) || err || "");
    var lower = text.toLowerCase();
    return (
      lower.indexOf("target_in_session") !== -1 ||
      lower.indexOf("hostbusycontrolled") !== -1 ||
      lower.indexOf("host_busy_controlled") !== -1 ||
      text.indexOf("需要确认接管") !== -1
    );
  }

  function openTakeoverConfirmModal(ctx, opts) {
    var options = opts || {};
    var bodyWrap = ns.el("div", "rc-takeover-modal__body");
    var iconCircle = ns.el("div", "rc-takeover-modal__icon");
    iconCircle.setAttribute("aria-hidden", "true");
    iconCircle.appendChild(ns.useIcon("exclamation", 24));
    bodyWrap.appendChild(iconCircle);
    bodyWrap.appendChild(ns.el("h3", "rc-takeover-modal__title", "接管当前设备"));
    bodyWrap.appendChild(
      ns.el(
        "p",
        "rc-takeover-modal__desc",
        "当前设备正在被控中，接管设备后可进行远控。"
      )
    );

    var actions = ns.el("div", "rc-modal__actions rc-modal__actions--takeover");
    var cancelBtn = ns.el(
      "button",
      "rc-btn rc-btn--secondary rc-takeover-modal__cancel",
      "取消"
    );
    cancelBtn.type = "button";
    var confirmBtn = ns.el(
      "button",
      "rc-btn rc-btn--primary rc-takeover-modal__confirm",
      "接管设备"
    );
    confirmBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(confirmBtn);

    cancelBtn.addEventListener("click", function () {
      ns.closeModal(ctx);
    });
    confirmBtn.addEventListener("click", function () {
      ns.closeModal(ctx, true);
      if (typeof options.onConfirm === "function") {
        options.onConfirm();
      }
    });

    ns.showModal(ctx, {
      modalClass: "rc-modal--takeover",
      content: bodyWrap,
      actions: actions,
      focusEl: confirmBtn,
      onCancel: options.onCancel
    });
  }

  function shouldPromptTakeoverForDevice(ctx, device, extraOpts) {
    if (!device || (extraOpts && extraOpts.takeover)) return false;
    if (device.isLocal || !device.online) return false;
    if (ns.hasActiveSessionForDevice(ctx, device)) return false;
    return ns.getDeviceActiveControllers(device).length > 0;
  }

  function openSession(ctx, watchOnly, targetDevice, extraOpts) {
    var extra = extraOpts || {};
    var device = targetDevice || ns.findDevice(ctx, ctx.state.deviceId);
    if (!ns.guardRemoteControlTarget(ctx, device, "当前为本机设备，请选择其他在线设备连接")) {
      return;
    }
    if (!extra.headless && device && ns.isDesktopControlled(ctx, device)) {
      ns.focusSessionWindow(ctx, device);
      return;
    }
    if (ctx.IS_TAURI && shouldPromptTakeoverForDevice(ctx, device, extra)) {
      openTakeoverConfirmModal(ctx, {
        onConfirm: function () {
          Promise.resolve(
            openSession(ctx, watchOnly, device, {
              headless: Boolean(extra.headless),
              openToolKind: extra.openToolKind,
              pickerGen: extra.pickerGen,
              takeover: true,
              onFlowSettled: extra.onFlowSettled
            })
          ).then(
            function () { invokeFlowSettled(extra.onFlowSettled); },
            function () { invokeFlowSettled(extra.onFlowSettled); }
          );
        },
        onCancel: function () {
          if (extra.openToolKind === "app-windows" && typeof ns.onAppWindowSessionCancelled === "function") {
            ns.onAppWindowSessionCancelled(ctx, extra.pickerGen);
          }
          invokeFlowSettled(extra.onFlowSettled);
        }
      });
      return;
    }
    if (ctx.IS_TAURI) {
      var existingDevSess = device ? ns.findActiveSessionForDevice(ctx, device) : null;
      if (!extra.headless && device && existingDevSess && !existingDevSess.mediaActive) {
        var hotTarget =
          (device.isMine && device.deviceId) ||
          device.deviceId ||
          existingDevSess.target ||
          "";
        if (hotTarget) {
          return launchSessionWithTarget(
            ctx,
            hotTarget,
            Boolean(watchOnly),
            null,
            device.name || existingDevSess.deviceName || null,
            false,
            Boolean(extra.takeover),
            extra.onFlowSettled ? { onFlowSettled: extra.onFlowSettled } : null
          );
        }
      }
      if (device && device.isMine) {
        if (device.isLocal) {
          var localMsg = "当前为本机设备，请选择其他在线设备连接";
          if (
            extra.openToolKind === "app-windows" &&
            typeof ns.isAppWindowPickerOpen === "function" &&
            ns.isAppWindowPickerOpen(extra.pickerGen) &&
            typeof ns.onAppWindowSessionFailed === "function"
          ) {
            ns.onAppWindowSessionFailed(ctx, localMsg, extra.pickerGen);
          }
          ns.toast(ctx, localMsg);
          invokeFlowSettled(extra.onFlowSettled);
          return;
        }
        if (!device.online) {
          var offlineMsg = "设备「" + device.name + "」当前离线";
          if (
            extra.openToolKind === "app-windows" &&
            typeof ns.isAppWindowPickerOpen === "function" &&
            ns.isAppWindowPickerOpen(extra.pickerGen) &&
            typeof ns.onAppWindowSessionFailed === "function"
          ) {
            ns.onAppWindowSessionFailed(ctx, offlineMsg, extra.pickerGen);
          }
          ns.toast(ctx, offlineMsg);
          invokeFlowSettled(extra.onFlowSettled);
          return;
        }
        return connectToTarget(ctx, device.deviceId, {
          watchOnly: Boolean(watchOnly),
          promptPassword: false,
          displayName: device.name,
          headless: Boolean(extra.headless),
          openToolKind: extra.openToolKind,
          pickerGen: extra.pickerGen,
          takeover: Boolean(extra.takeover),
          onFlowSettled: extra.onFlowSettled
        });
      }
      if (device && device.isLan && device.deviceId) {
        return connectToTarget(ctx, device.deviceId, {
          watchOnly: Boolean(watchOnly),
          promptPassword: Boolean(device.requiresPassword && !ns.hasActiveSessionForDevice(ctx, device)),
          displayName: device.name,
          headless: Boolean(extra.headless),
          openToolKind: extra.openToolKind,
          pickerGen: extra.pickerGen,
          takeover: Boolean(extra.takeover),
          onFlowSettled: extra.onFlowSettled
        });
      }
      if (!extra.headless && !watchOnly && device && ns.hasActiveSessionForDevice(ctx, device)) {
        ns.focusSessionWindow(ctx, device);
        invokeFlowSettled(extra.onFlowSettled);
        return;
      }
      var fallbackMsg = "请先选择在线设备或在「远程协助」输入 9 位设备码连接";
      if (
        extra.openToolKind === "app-windows" &&
        typeof ns.isAppWindowPickerOpen === "function" &&
        ns.isAppWindowPickerOpen(extra.pickerGen) &&
        typeof ns.onAppWindowSessionFailed === "function"
      ) {
        ns.onAppWindowSessionFailed(ctx, fallbackMsg, extra.pickerGen);
      }
      ns.toast(ctx, fallbackMsg);
      ns.go(ctx, "p2", "assist");
      invokeFlowSettled(extra.onFlowSettled);
      return;
    }
    var params = [];
    params.push("device=" + encodeURIComponent((device && device.name) || ""));
    if (watchOnly) params.push("watch=1");
    window.open("session.html?" + params.join("&"), "rc-session", "width=1280,height=800");
  }

  function openTool(ctx, tool, targetDevice) {
    var device = targetDevice || ns.findDevice(ctx, ctx.state.deviceId);
    if (tool === "wol") {
      if (device && typeof ns.triggerDeviceWol === "function") {
        ns.triggerDeviceWol(ctx, device);
      } else {
        ns.toast(ctx, "当前无法进行远程开机");
      }
      return;
    }
    if (tool === "reboot" || tool === "shutdown") {
      if (typeof ns.openPowerConfirmModal === "function") {
        ns.openPowerConfirmModal(ctx, device, tool);
      } else {
        ns.toast(ctx, "暂不支持远程电源操作");
      }
      return;
    }
    if (!ns.guardRemoteControlTarget(ctx, device, "当前为本机设备，请选择其他在线设备")) {
      return;
    }
    if (tool === "watch") return openSession(ctx, true, targetDevice);
    if (tool === "app-windows") {
      if (typeof ns.openAppWindowPicker === "function") {
        return ns.openAppWindowPicker(ctx, device);
      }
      return;
    }
    if (tool === "transfer" || tool === "terminal" || tool === "portmap") {
      if (!ctx.IS_TAURI) return ns.openWindow(ctx, tool);
      var active = ns.findActiveSessionForDevice(ctx, device);
      if (active && active.active) {
        if (active.watchOnly) {
          ns.toast(ctx, "观看模式为只读，请切换完整控制模式后再使用工具");
          return;
        }
        if (tool === "transfer" && ns.isActiveFileTransferForbiddenForDevice(ctx, device)) {
          ns.toast(ctx, "被控端已禁止本次远程协助使用文件传输");
          return;
        }
        if (tool === "terminal" && ns.isActiveToolForbiddenForDevice(ctx, "terminal", device)) {
          ns.toast(ctx, "远程终端仅限本人账号使用");
          return;
        }
        if (tool === "portmap" && ns.isActiveToolForbiddenForDevice(ctx, "portmap", device)) {
          ns.toast(ctx, "端口映射仅限本人账号使用");
          return;
        }
        return ns.openWindow(ctx, tool, active.sessionId || null);
      }
      if (!device) {
        ns.toast(ctx, "请先选择在线设备或在「远程协助」连接后再打开工具");
        ns.go(ctx, "p2", "assist");
        return;
      }
      if (device.isLocal) {
        ns.toast(ctx, "当前为本机设备，请选择其他在线设备");
        return;
      }
      if (!device.online) {
        ns.toast(ctx, "设备「" + device.name + "」当前离线");
        return;
      }
      if (shouldPromptTakeoverForDevice(ctx, device, null)) {
        openTakeoverConfirmModal(ctx, {
          onConfirm: function () {
            openSession(ctx, false, device, {
              headless: true,
              takeover: true,
              openToolKind: tool
            });
          }
        });
        return;
      }
      openSession(ctx, false, device, { headless: true, openToolKind: tool });
      return;
    }
    ns.toast(ctx, "功能开发中");
  }

  function launchSessionWithTarget(
    ctx,
    addr,
    watchOnly,
    password,
    deviceName,
    headless,
    takeover,
    extraMeta
  ) {
    if (
      extraMeta &&
      extraMeta.openToolKind === "app-windows" &&
      typeof ns.isAppWindowPickerOpen === "function" &&
      !ns.isAppWindowPickerOpen(extraMeta.pickerGen)
    ) {
      return Promise.resolve();
    }
    var launchToken = ns.beginTargetLaunch(ctx, addr);
    var cfg = {
      target: addr,
      watchOnly: Boolean(watchOnly),
      password: password && password.length > 0 ? password : null,
      deviceName: deviceName || null,
      headless: Boolean(headless),
      takeover: Boolean(takeover),
      forWindowPicker: Boolean(extraMeta && extraMeta.openToolKind === "app-windows")
    };
    var isDeviceCode = Boolean(ns.parseDeviceIdInput(addr));
    var matchedSess = ns.findActiveSessionForDevice(ctx, {
      deviceId: addr,
      addr: addr,
      name: deviceName
    });
    var isHotUpgrade = Boolean(
      !headless && matchedSess && matchedSess.active && matchedSess.connected && !matchedSess.mediaActive
    );
    ctx.runtime.lastActiveWasDesktop = !cfg.headless;
    if (typeof ns.clearFailureToast === "function") {
      ns.clearFailureToast(ctx, launchToken.key);
    }
    ns.updateConnectState(ctx);
    if (isDeviceCode && !headless && !isHotUpgrade) {
      ns.toast(ctx, "正在连接目标设备…");
    }
    return ctx.Bridge.openSession(cfg)
      .then(function (openRes) {
        var openedSid =
          openRes && Number.isInteger(Number(openRes.sessionId)) && Number(openRes.sessionId) > 0
            ? Number(openRes.sessionId)
            : null;
        if (openedSid) {
          ctx.runtime.lastActiveWasDesktopBySid[openedSid] = !cfg.headless;
        }
        if (
          ns.isCurrentTargetLaunch(ctx, launchToken.key, launchToken.seq) &&
          extraMeta &&
          extraMeta.openToolKind
        ) {
          if (extraMeta.openToolKind === "app-windows") {
            if (typeof ns.onAppWindowSessionReady === "function") {
              ns.onAppWindowSessionReady(ctx, extraMeta.pickerGen, openedSid);
            }
          } else {
            ns.openWindow(ctx, extraMeta.openToolKind, openedSid);
          }
        }
        return openRes;
      })
      .catch(function (err) {
        if (!cfg.takeover && isTargetInSessionError(err)) {
          ns.markFailureToastShown(ctx, launchToken.key);
          openTakeoverConfirmModal(ctx, {
            onConfirm: function () {
              Promise.resolve(
                launchSessionWithTarget(
                  ctx,
                  addr,
                  watchOnly,
                  password,
                  deviceName,
                  headless,
                  true,
                  extraMeta
                )
              ).then(
                function () { invokeFlowSettled(extraMeta && extraMeta.onFlowSettled); },
                function () { invokeFlowSettled(extraMeta && extraMeta.onFlowSettled); }
              );
            },
            onCancel: function () {
              if (
                extraMeta &&
                extraMeta.openToolKind === "app-windows" &&
                typeof ns.onAppWindowSessionCancelled === "function"
              ) {
                ns.onAppWindowSessionCancelled(ctx, extraMeta.pickerGen);
              }
              invokeFlowSettled(extraMeta && extraMeta.onFlowSettled);
            }
          });
          return;
        }
        if (
          ns.isCurrentTargetLaunch(ctx, launchToken.key, launchToken.seq) &&
          extraMeta &&
          extraMeta.openToolKind === "app-windows" &&
          typeof ns.onAppWindowSessionFailed === "function"
        ) {
          ns.onAppWindowSessionFailed(ctx, err, extraMeta.pickerGen);
        }
        if (!ns.hasRecentFailureToast(ctx, launchToken.key)) {
          ns.markFailureToastShown(ctx, launchToken.key);
          ns.toast(ctx, "发起连接失败：" + err);
        }
      })
      .then(function (openRes) {
        ns.endTargetLaunch(ctx, launchToken.key, launchToken.seq);
        ns.updateConnectState(ctx);
        invokeFlowSettled(extraMeta && extraMeta.onFlowSettled);
        return openRes;
      });
  }

  function promptAndLaunchSession(ctx, target, displayTarget, targetKindLabel, options) {
    var toolMeta =
      options.openToolKind || typeof options.onFlowSettled === "function"
        ? {
            openToolKind: options.openToolKind || null,
            pickerGen: options.pickerGen,
            onFlowSettled: options.onFlowSettled
          }
        : null;
    if (options.promptPassword === false) {
      return launchSessionWithTarget(
        ctx,
        target,
        options.watchOnly,
        null,
        options.displayName,
        options.headless,
        options.takeover,
        toolMeta
      );
    }
    var field = ns.createPasswordField({
      placeholder: options.placeholder || "请输入对方验证码（无密码可留空）",
      ariaLabel: "对方验证码"
    });
    var input = field.input;

    var actions = ns.el("div", "rc-modal__actions");
    var cancelBtn = ns.el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var okBtn = ns.el("button", "rc-btn rc-btn--primary", options.watchOnly ? "观看连接" : "连接");
    okBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(okBtn);

    var submit = function () {
      var pw = input.value.trim();
      ns.closeModal(ctx, true);
      Promise.resolve(
        launchSessionWithTarget(
          ctx,
          target,
          options.watchOnly,
          pw,
          options.displayName,
          options.headless,
          options.takeover,
          toolMeta
        )
      ).then(
        function () { invokeFlowSettled(options.onFlowSettled); },
        function () { invokeFlowSettled(options.onFlowSettled); }
      );
    };

    cancelBtn.addEventListener("click", function () {
      ns.closeModal(ctx);
    });
    okBtn.addEventListener("click", submit);
    input.addEventListener("keydown", function (e) {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter") {
        e.preventDefault();
        submit();
      }
    });

    var title = options.displayName
      ? "连接至 " + options.displayName
      : "连接至 " + displayTarget;
    ns.showModal(ctx, {
      title: title,
      content: field.wrap,
      actions: actions,
      focusEl: input,
      onCancel: function () {
        if (
          options.openToolKind === "app-windows" &&
          typeof ns.onAppWindowSessionCancelled === "function"
        ) {
          ns.onAppWindowSessionCancelled(ctx, options.pickerGen);
        }
        invokeFlowSettled(options.onFlowSettled);
      }
    });
  }

  function connectToTarget(ctx, rawTarget, opts) {
    var options = opts || {};
    var targetGen =
      options.openToolKind === "app-windows"
        ? options.pickerGen != null
          ? options.pickerGen
          : typeof ns.getAppWindowPickerGen === "function"
            ? ns.getAppWindowPickerGen()
            : null
        : null;
    if (options.openToolKind === "app-windows" && options.pickerGen == null && targetGen != null) {
      options = Object.assign({}, options, { pickerGen: targetGen });
    }
    var trimmed = String(rawTarget || "").trim();
    if (!trimmed) {
      var emptyMsg = "请输入 9 位设备码（如 604 928 235）";
      if (
        options.openToolKind === "app-windows" &&
        typeof ns.isAppWindowPickerOpen === "function" &&
        ns.isAppWindowPickerOpen(targetGen) &&
        typeof ns.onAppWindowSessionFailed === "function"
      ) {
        ns.onAppWindowSessionFailed(ctx, emptyMsg, targetGen);
      }
      ns.toast(ctx, emptyMsg);
      invokeFlowSettled(options.onFlowSettled);
      return;
    }
    var deviceId = ns.parseDeviceIdInput(trimmed);
    if (deviceId) {
      var ownDev = ns.findMyDeviceById(ctx, deviceId);
      var targetProbe = ownDev || {
        deviceId: deviceId,
        id: deviceId,
        name: options.displayName || ""
      };
      var existingDidSess = ns.findActiveSessionForDevice(ctx, targetProbe);
      if (!options.headless && existingDidSess && !existingDidSess.mediaActive) {
        if (ownDev && !ownDev.allowRemoteControl) {
          var noCtrlHotMsg = "设备「" + ownDev.name + "」未开启允许远程控制，请先在设备端开启";
          if (
            options.openToolKind === "app-windows" &&
            typeof ns.isAppWindowPickerOpen === "function" &&
            ns.isAppWindowPickerOpen(targetGen) &&
            typeof ns.onAppWindowSessionFailed === "function"
          ) {
            ns.onAppWindowSessionFailed(ctx, noCtrlHotMsg, targetGen);
          }
          ns.toast(ctx, noCtrlHotMsg);
          invokeFlowSettled(options.onFlowSettled);
          return;
        }
        return launchSessionWithTarget(
          ctx,
          deviceId,
          Boolean(options.watchOnly),
          null,
          options.displayName || (ownDev && ownDev.name) || existingDidSess.deviceName || null,
          false,
          false,
          options.onFlowSettled ? { onFlowSettled: options.onFlowSettled } : null
        );
      }
      if (!ctx.state.serverStatus || ctx.state.serverStatus.state !== "connected") {
        var noSrvMsg = "请先在「设置 → 网络」配置并连接服务器";
        if (options.openToolKind === "app-windows" && typeof ns.onAppWindowSessionFailed === "function") {
          ns.onAppWindowSessionFailed(ctx, noSrvMsg, targetGen);
        }
        ns.toast(ctx, noSrvMsg);
        invokeFlowSettled(options.onFlowSettled);
        return;
      }
      if (ownDev) {
        if (ownDev.isLocal) {
          var ownLocalMsg = "当前为本机设备，请选择其他在线设备连接";
          if (
            options.openToolKind === "app-windows" &&
            typeof ns.isAppWindowPickerOpen === "function" &&
            ns.isAppWindowPickerOpen(targetGen) &&
            typeof ns.onAppWindowSessionFailed === "function"
          ) {
            ns.onAppWindowSessionFailed(ctx, ownLocalMsg, targetGen);
          }
          ns.toast(ctx, ownLocalMsg);
          invokeFlowSettled(options.onFlowSettled);
          return;
        }
        if (!ownDev.allowRemoteControl) {
          var noCtrlMsg = "设备「" + ownDev.name + "」未开启允许远程控制，请先在设备端开启";
          if (
            options.openToolKind === "app-windows" &&
            typeof ns.isAppWindowPickerOpen === "function" &&
            ns.isAppWindowPickerOpen(targetGen) &&
            typeof ns.onAppWindowSessionFailed === "function"
          ) {
            ns.onAppWindowSessionFailed(ctx, noCtrlMsg, targetGen);
          }
          ns.toast(ctx, noCtrlMsg);
          invokeFlowSettled(options.onFlowSettled);
          return;
        }
        if (shouldPromptTakeoverForDevice(ctx, ownDev, options)) {
          openTakeoverConfirmModal(ctx, {
            onConfirm: function () {
              Promise.resolve(
                connectToTarget(ctx, rawTarget, {
                  watchOnly: options.watchOnly,
                  promptPassword: false,
                  displayName: options.displayName || ownDev.name,
                  headless: Boolean(options.headless),
                  openToolKind: options.openToolKind,
                  pickerGen: targetGen,
                  takeover: true,
                  onFlowSettled: options.onFlowSettled
                })
              ).then(
                function () { invokeFlowSettled(options.onFlowSettled); },
                function () { invokeFlowSettled(options.onFlowSettled); }
              );
            },
            onCancel: function () {
              if (
                options.openToolKind === "app-windows" &&
                typeof ns.onAppWindowSessionCancelled === "function"
              ) {
                ns.onAppWindowSessionCancelled(ctx, targetGen);
              }
              invokeFlowSettled(options.onFlowSettled);
            }
          });
          return;
        }
        options = {
          watchOnly: options.watchOnly,
          promptPassword: false,
          displayName: options.displayName || ownDev.name,
          headless: Boolean(options.headless),
          openToolKind: options.openToolKind,
          pickerGen: targetGen,
          takeover: Boolean(options.takeover),
          onFlowSettled: options.onFlowSettled
        };
      }
      return promptAndLaunchSession(ctx, deviceId, ns.formatDeviceId(deviceId), "目标设备码", options);
    }
    var invalidMsg = "请输入 9 位设备码（如 604 928 235）";
    if (
      options.openToolKind === "app-windows" &&
      typeof ns.isAppWindowPickerOpen === "function" &&
      ns.isAppWindowPickerOpen(targetGen) &&
      typeof ns.onAppWindowSessionFailed === "function"
    ) {
      ns.onAppWindowSessionFailed(ctx, invalidMsg, targetGen);
    }
    ns.toast(ctx, invalidMsg);
    invokeFlowSettled(options.onFlowSettled);
  }

  ns.isTargetInSessionError = isTargetInSessionError;
  ns.openTakeoverConfirmModal = openTakeoverConfirmModal;
  ns.shouldPromptTakeoverForDevice = shouldPromptTakeoverForDevice;
  ns.openSession = openSession;
  ns.openTool = openTool;
  ns.launchSessionWithTarget = launchSessionWithTarget;
  ns.promptAndLaunchSession = promptAndLaunchSession;
  ns.connectToTarget = connectToTarget;
})();
