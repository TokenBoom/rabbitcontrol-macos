/* app-power.js —— 远程重启 / 关机二次确认、倒计时取消横幅、WoL 可达性文案与实时事件同步 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  function actionLabel(action) {
    return String(action || "").toLowerCase() === "shutdown" ? "关机" : "重启";
  }

  function wolReasonText(reason) {
    var code = String(reason || "").trim().toLowerCase();
    if (code === "self_lan") {
      return "将由本机在同局域网直接发送魔术包唤醒";
    }
    if (code === "lan_peer") {
      return "将通过同局域网在线设备转发魔术包唤醒";
    }
    if (code === "server") {
      return "将通过服务器发送魔术包唤醒";
    }
    if (code === "no_relay_peer") {
      return "同局域网内无其他在线中转设备，且本机不在同一局域网，暂无法远程开机";
    }
    if (code === "wol_disabled") {
      return "目标设备未开启「允许通过远程开机启动」或未上报有效网卡 MAC";
    }
    if (code === "device_disabled") {
      return "目标设备已被管理员禁用，无法远程开机";
    }
    if (code === "online" || code === "already_online") {
      return "目标设备当前已在线，无需远程开机";
    }
    return "当前无法进行远程开机";
  }

  function wolReadyTooltip(reason) {
    var code = String(reason || "").trim().toLowerCase();
    if (!code) {
      return "发送 Wake-on-LAN 远程开机指令";
    }
    return wolReasonText(code);
  }

  function isDeviceWolReachable(device) {
    if (!device || !device.isMine || device.isLocal || device.online) return false;
    if (!device.wolCapable) return false;
    return device.wolReachable !== false;
  }

  function wolDisabledReason(device) {
    if (!device) return "请先选择目标设备";
    if (device.isLocal) return "不能对本机发送远程开机指令";
    if (device.online) return "目标设备当前已在线，无需远程开机";
    if (!device.wolCapable) {
      return wolReasonText(device.wolReachabilityReason || "wol_disabled");
    }
    if (device.wolReachable === false) {
      return wolReasonText(device.wolReachabilityReason || "no_relay_peer");
    }
    return wolReasonText(device.wolReachabilityReason || "");
  }

  function canPowerControlDevice(device) {
    if (!device || !device.isMine || device.isLocal) return false;
    return Boolean(device.online && device.allowRemoteControl && device.powerControlCapable);
  }

  function powerDisabledReason(device) {
    if (!device) return "请先选择目标设备";
    if (device.isLocal) return "不能对本机执行远程重启或关机";
    if (!device.online) return "目标设备当前离线，无法执行远程重启或关机";
    if (!device.allowRemoteControl) {
      return "目标设备未开启「允许远程控制」，无法执行远程电源操作";
    }
    if (!device.powerControlCapable) {
      return "目标设备当前不支持或已关闭远程重启 / 关机（macOS 端需安装并运行系统后台服务）";
    }
    return "";
  }

  function getO1ToolState(ctx, tool) {
    var device = ns.findDevice(ctx, ctx.state.deviceId);
    if (tool === "wol") {
      var ready = isDeviceWolReachable(device);
      return {
        disabled: !ready,
        title: ready ? wolReadyTooltip(device && device.wolReachabilityReason) : wolDisabledReason(device)
      };
    }
    if (tool === "reboot" || tool === "shutdown") {
      var canPow = canPowerControlDevice(device);
      return {
        disabled: !canPow,
        title: canPow ? "远程" + actionLabel(tool) + "目标设备" : powerDisabledReason(device)
      };
    }
    return { disabled: false, title: "" };
  }

  function clearActivePowerCountdown(ctx) {
    var active = ctx && ctx.runtime ? ctx.runtime.activePowerAction : null;
    if (active && active.timerId) {
      window.clearInterval(active.timerId);
    }
    if (active && active.graceTimerId) {
      window.clearTimeout(active.graceTimerId);
    }
    if (ctx && ctx.runtime) {
      ctx.runtime.activePowerAction = null;
    }
    var banner = ctx && ctx.dom ? ctx.dom.powerCountdownBanner : null;
    var cancelBtn = ctx && ctx.dom ? ctx.dom.btnCancelPowerAction : null;
    if (banner) banner.hidden = true;
    if (cancelBtn) {
      cancelBtn.disabled = false;
      cancelBtn.textContent = "取消操作";
    }
  }

  function renderPowerCountdownBanner(ctx) {
    var active = ctx && ctx.runtime ? ctx.runtime.activePowerAction : null;
    var banner = ctx && ctx.dom ? ctx.dom.powerCountdownBanner : null;
    var textEl = ctx && ctx.dom ? ctx.dom.powerCountdownText : null;
    var cancelBtn = ctx && ctx.dom ? ctx.dom.btnCancelPowerAction : null;
    if (!banner || !textEl) return;
    if (!active) {
      banner.hidden = true;
      return;
    }
    var remaining = Math.max(0, Math.ceil((active.deadlineMs - Date.now()) / 1000));
    var verb = actionLabel(active.action);
    if (remaining > 0) {
      textEl.textContent =
        "正在对「" +
        active.deviceName +
        "」执行远程" +
        verb +
        "，约 " +
        remaining +
        " 秒后生效";
    } else {
      textEl.textContent =
        "「" + active.deviceName + "」的远程" + verb + "倒计时已结束，等待目标设备执行…";
    }
    if (cancelBtn) {
      cancelBtn.disabled = Boolean(active.cancelling || remaining <= 0);
      cancelBtn.textContent = active.cancelling ? "取消中…" : "取消操作";
    }
    banner.hidden = false;
  }

  function startPowerCountdown(ctx, device, action, requestId, effectiveDelaySecs) {
    clearActivePowerCountdown(ctx);
    var secs = Math.max(1, Number(effectiveDelaySecs) || 15);
    var active = {
      requestId: String(requestId || ""),
      targetDeviceId: String((device && device.deviceId) || ""),
      deviceName: String((device && device.name) || ""),
      action: String(action || "reboot"),
      deadlineMs: Date.now() + secs * 1000,
      cancelling: false,
      timerId: 0,
      graceTimerId: 0
    };
    active.timerId = window.setInterval(function () {
      if (!ctx.runtime.activePowerAction || ctx.runtime.activePowerAction.requestId !== active.requestId) {
        window.clearInterval(active.timerId);
        return;
      }
      renderPowerCountdownBanner(ctx);
      if (Date.now() >= active.deadlineMs) {
        window.clearInterval(active.timerId);
        active.timerId = 0;
        if (!active.graceTimerId) {
          active.graceTimerId = window.setTimeout(function () {
            if (
              ctx.runtime.activePowerAction &&
              ctx.runtime.activePowerAction.requestId === active.requestId
            ) {
              clearActivePowerCountdown(ctx);
            }
          }, 15000);
        }
      }
    }, 500);
    ctx.runtime.activePowerAction = active;
    renderPowerCountdownBanner(ctx);
  }

  function showPowerErrorToast(ctx, errOrAck, fallbackPrefix) {
    var rootObj = typeof window !== "undefined" ? window : globalThis;
    var uiErr = errOrAck && (errOrAck.uiError || errOrAck.ui_error);
    if (rootObj && rootObj.RCErrorDisplay && uiErr) {
      rootObj.RCErrorDisplay.showToast(uiErr, {
        toastFn: function (msg) {
          ns.toast(ctx, msg);
        }
      });
      return;
    }
    if (
      rootObj &&
      rootObj.RCErrorDisplay &&
      typeof rootObj.RCErrorDisplay.extractUiError === "function" &&
      rootObj.RCErrorDisplay.extractUiError(errOrAck)
    ) {
      rootObj.RCErrorDisplay.showToast(errOrAck, {
        toastFn: function (msg) {
          ns.toast(ctx, msg);
        }
      });
      return;
    }
    var msg =
      (errOrAck && typeof errOrAck.message === "string" && errOrAck.message.trim()) ||
      (typeof errOrAck === "string" && errOrAck.trim()) ||
      "操作失败，请稍后重试";
    ns.toast(ctx, (fallbackPrefix ? fallbackPrefix + "：" : "") + msg);
  }

  function openPowerConfirmModal(ctx, device, action) {
    var target = device || ns.findDevice(ctx, ctx.state.deviceId);
    if (!canPowerControlDevice(target)) {
      ns.toast(ctx, powerDisabledReason(target));
      return;
    }
    if (!ctx.IS_TAURI || typeof ctx.Bridge.requestDevicePowerAction !== "function") {
      ns.toast(ctx, "浏览器预览模式，请在桌面端执行远程电源操作");
      return;
    }
    var did = String(target.deviceId || "");
    if (!did) return;
    if (ctx.runtime.powerInflightIds && ctx.runtime.powerInflightIds[did]) {
      ns.toast(ctx, "正在向该设备发送电源指令，请稍候");
      return;
    }
    var normAction = String(action || "").toLowerCase() === "shutdown" ? "shutdown" : "reboot";
    var verb = actionLabel(normAction);

    var desc =
      "即将向「" +
      target.name +
      "」发送远程" +
      verb +
      "指令，对方未保存的工作可能会丢失。若目标设备处于活跃桌面且开启了本地确认，将在倒计时结束后执行，期间可随时取消。";

    var actions = ns.el("div", "rc-modal__actions");
    var cancelBtn = ns.el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var confirmBtn = ns.el("button", "rc-btn rc-btn--danger", "确认" + verb);
    confirmBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(confirmBtn);

    cancelBtn.addEventListener("click", function () {
      ns.closeModal(ctx);
    });
    confirmBtn.addEventListener("click", function () {
      ns.closeModal(ctx, true);
      sendPowerActionRequest(ctx, target, normAction);
    });

    ns.showModal(ctx, {
      title: "确认远程" + verb + "设备",
      desc: desc,
      actions: actions,
      focusEl: cancelBtn
    });
  }

  function sendPowerActionRequest(ctx, device, action) {
    var did = String(device.deviceId || "");
    var inflight = ctx.runtime.powerInflightIds || (ctx.runtime.powerInflightIds = {});
    if (inflight[did]) return;
    inflight[did] = true;
    var verb = actionLabel(action);

    ctx.Bridge.requestDevicePowerAction(did, action, 0, false)
      .then(function (ack) {
        if (ack && ack.ok) {
          var status = String(ack.status || "").toLowerCase();
          var reqId = String(ack.requestId || ack.request_id || "");
          var delay = Number(
            ack.effectiveDelaySecs !== undefined
              ? ack.effectiveDelaySecs
              : ack.effective_delay_secs
          );
          if (status === "scheduled" && reqId) {
            startPowerCountdown(ctx, device, action, reqId, delay || 15);
            ns.toast(
              ctx,
              "已向「" + device.name + "」下发远程" + verb + "指令，倒计时 " + (delay || 15) + " 秒"
            );
          } else {
            ns.toast(ctx, "目标设备「" + device.name + "」正在执行远程" + verb + "…");
          }
          return;
        }
        showPowerErrorToast(ctx, ack, "远程" + verb + "失败");
      })
      .catch(function (err) {
        showPowerErrorToast(ctx, err, "远程" + verb + "失败");
      })
      .then(function () {
        delete inflight[did];
      });
  }

  function refreshOpenO1ToolStates(ctx) {
    var dialog = document.querySelector(".rc-tools");
    if (!dialog) return;
    var btns = dialog.querySelectorAll("[data-rc-tool]");
    Array.prototype.forEach.call(btns, function (btn) {
      var tool = btn.getAttribute("data-rc-tool");
      if (!tool) return;
      var st = getO1ToolState(ctx, tool) || {};
      var isDisabled = Boolean(st.disabled);
      btn.disabled = isDisabled;
      btn.classList.toggle("is-disabled", isDisabled);
      if (st.title) {
        btn.title = st.title;
      } else {
        btn.removeAttribute("title");
      }
    });
  }

  function handleDeviceOnlineTransition(ctx, device, prevOnline, nextOnline) {
    if (!device || prevOnline === nextOnline) return;
    if (prevOnline && !nextOnline) {
      var reason = String(device.wolReachabilityReason || "").trim().toLowerCase();
      if (reason === "online" || reason === "already_online") {
        device.wolReachable = null;
        device.wolReachabilityReason = "";
      }
    }
    if (typeof ns.refreshMyDevices === "function") {
      ns.refreshMyDevices(ctx, false);
    }
  }

  function applyDevicePowerChanged(ctx, ev) {
    if (!ev || typeof ev !== "object") return;
    var did = ns.stripDeviceIdSep(ev.deviceId || ev.device_id || "");
    if (!did) return;
    var changed = false;
    var onlineChanged = false;
    for (var i = 0; i < ctx.state.myDevices.length; i += 1) {
      var d = ctx.state.myDevices[i];
      if (ns.stripDeviceIdSep(d.deviceId || d.id) === did) {
        var prevOnline = Boolean(d.online);
        var effectiveOnline =
          typeof ev.online === "boolean" ? ev.online : prevOnline;
        if (typeof ev.online === "boolean" && d.online !== ev.online) {
          d.online = ev.online;
          if (!ev.online) {
            d.powerControlCapable = false;
            d.inSession = false;
            d.activeControllers = [];
          }
          changed = true;
          onlineChanged = true;
          handleDeviceOnlineTransition(ctx, d, prevOnline, effectiveOnline);
        }
        var nextCap =
          typeof ev.powerControlCapable === "boolean"
            ? ev.powerControlCapable
            : typeof ev.power_control_capable === "boolean"
              ? ev.power_control_capable
              : null;
        if (nextCap !== null) {
          var effectiveCap = Boolean(effectiveOnline && nextCap);
          if (d.powerControlCapable !== effectiveCap) {
            d.powerControlCapable = effectiveCap;
            changed = true;
          }
        }
        break;
      }
    }
    if (!changed) return;
    if (onlineChanged) {
      ns.sortMyDevices(ctx.state.myDevices);
      ns.paintSidebarRows(ctx);
    }
    if (ctx.state.route === "p3") ns.renderP3(ctx);
    if (ctx.state.route === "p1") {
      ns.renderP1(ctx);
      ns.renderTitlebar(ctx);
    }
    refreshOpenO1ToolStates(ctx);
  }

  function applyPowerActionStatus(ctx, ev) {
    if (!ev || typeof ev !== "object") return;
    var reqId = String(ev.requestId || ev.request_id || "");
    var targetDid = ns.stripDeviceIdSep(ev.targetDeviceId || ev.target_device_id || "");
    var status = String(ev.status || "").toLowerCase();
    var active = ctx.runtime.activePowerAction;
    var matchesActive = Boolean(active && (!reqId || active.requestId === reqId));
    var dev = targetDid ? ns.findMyDeviceById(ctx, targetDid) : null;
    var devName = (active && matchesActive && active.deviceName) || (dev && dev.name) || targetDid || "目标设备";
    var verb = actionLabel(active && matchesActive ? active.action : "reboot");

    if (matchesActive) {
      clearActivePowerCountdown(ctx);
    }
    if (status === "executing") {
      ns.toast(ctx, "目标设备「" + devName + "」正在执行远程" + verb + "…");
    } else if (status === "cancelled_by_host") {
      ns.toast(ctx, "目标设备「" + devName + "」本地用户已取消远程" + verb);
    } else if (status === "cancelled_by_controller") {
      ns.toast(ctx, "已取消对「" + devName + "」的远程" + verb + "指令");
    } else if (status === "failed") {
      showPowerErrorToast(ctx, ev, "远程" + verb + "执行失败");
    }
  }

  function wirePowerUi(ctx) {
    if (ctx.Overlay) {
      ctx.Overlay.getO1ToolState = function (tool) {
        return getO1ToolState(ctx, tool);
      };
    }
    var cancelBtn = ctx.dom ? ctx.dom.btnCancelPowerAction : null;
    if (cancelBtn) {
      cancelBtn.addEventListener("click", function () {
        var active = ctx.runtime.activePowerAction;
        if (!active || active.cancelling) return;
        if (!ctx.IS_TAURI || typeof ctx.Bridge.cancelDevicePowerAction !== "function") {
          clearActivePowerCountdown(ctx);
          return;
        }
        active.cancelling = true;
        renderPowerCountdownBanner(ctx);
        ctx.Bridge.cancelDevicePowerAction(active.targetDeviceId, active.requestId)
          .then(function () {
            ns.toast(ctx, "已发送取消指令，等待目标设备确认");
          })
          .catch(function (err) {
            if (ctx.runtime.activePowerAction && ctx.runtime.activePowerAction.requestId === active.requestId) {
              ctx.runtime.activePowerAction.cancelling = false;
              renderPowerCountdownBanner(ctx);
            }
            showPowerErrorToast(ctx, err, "取消远程操作失败");
          });
      });
    }
  }

  ns.wolReasonText = wolReasonText;
  ns.wolReadyTooltip = wolReadyTooltip;
  ns.isDeviceWolReachable = isDeviceWolReachable;
  ns.wolDisabledReason = wolDisabledReason;
  ns.canPowerControlDevice = canPowerControlDevice;
  ns.powerDisabledReason = powerDisabledReason;
  ns.getO1ToolState = getO1ToolState;
  ns.refreshOpenO1ToolStates = refreshOpenO1ToolStates;
  ns.handleDeviceOnlineTransition = handleDeviceOnlineTransition;
  ns.clearActivePowerCountdown = clearActivePowerCountdown;
  ns.openPowerConfirmModal = openPowerConfirmModal;
  ns.applyDevicePowerChanged = applyDevicePowerChanged;
  ns.applyPowerActionStatus = applyPowerActionStatus;
  ns.wirePowerUi = wirePowerUi;
})();
