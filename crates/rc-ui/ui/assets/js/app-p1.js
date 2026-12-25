/* app-p1.js —— P1 设备主页：WoL 唤醒、壁纸快照、活跃会话态、控制端横幅与卡片交互 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  /* ── 远程开机（WoL）─────────────────────────────────────────── */
  function setWolButtonBusy(btn, busy) {
    if (!btn) return;
    btn.disabled = Boolean(busy);
    var labelEl = btn.querySelector(".p1__wol-label");
    if (labelEl) {
      labelEl.textContent = busy ? "唤醒中…" : "远程开机";
    } else {
      btn.textContent = busy ? "唤醒中…" : "远程开机";
    }
  }

  function syncWolButtonsState(ctx) {
    var wolInflightIds = ctx.runtime.wolInflightIds;
    if (ctx.dom.p1WolBtn) {
      var cur = ns.findDevice(ctx, ctx.state.deviceId);
      var curDid = cur && cur.deviceId ? String(cur.deviceId) : "";
      var curBusy = Boolean(curDid && wolInflightIds[curDid]);
      var curBlocked = Boolean(cur && cur.wolReachable === false);
      setWolButtonBusy(ctx.dom.p1WolBtn, curBusy);
      if (!curBusy && curBlocked) {
        ctx.dom.p1WolBtn.disabled = true;
      }
      ctx.dom.p1WolBtn.classList.toggle("is-disabled", !curBusy && curBlocked);
      ctx.dom.p1WolBtn.title =
        cur && typeof ns.wolDisabledReason === "function"
          ? curBlocked
            ? ns.wolDisabledReason(cur)
            : typeof ns.wolReadyTooltip === "function"
              ? ns.wolReadyTooltip(cur.wolReachabilityReason)
              : ns.wolReasonText(cur.wolReachabilityReason)
          : "";
    }
    var liveP3Btns = document.querySelectorAll(".p3__wol-btn[data-wol-device-id]");
    Array.prototype.forEach.call(liveP3Btns, function (btn) {
      var btnDid = btn.getAttribute("data-wol-device-id") || "";
      var dev = btnDid ? ns.findMyDeviceById(ctx, btnDid) : null;
      var busy = Boolean(btnDid && wolInflightIds[btnDid]);
      var blocked = Boolean(dev && dev.wolReachable === false);
      setWolButtonBusy(btn, busy);
      if (!busy && blocked) btn.disabled = true;
      btn.classList.toggle("is-disabled", !busy && blocked);
    });
  }

  function triggerDeviceWol(ctx, device) {
    if (!device || !device.deviceId) return;
    if (device.wolReachable === false) {
      ns.toast(
        ctx,
        typeof ns.wolDisabledReason === "function"
          ? ns.wolDisabledReason(device)
          : "当前无法进行远程开机"
      );
      return;
    }
    var did = String(device.deviceId);
    var wolInflightIds = ctx.runtime.wolInflightIds;
    if (wolInflightIds[did]) return;
    if (!ctx.IS_TAURI || typeof ctx.Bridge.requestDeviceWol !== "function") {
      ns.toast(ctx, "浏览器预览模式，请在桌面端发送远程开机指令");
      return;
    }
    wolInflightIds[did] = true;
    syncWolButtonsState(ctx);
    ctx.Bridge.requestDeviceWol(did)
      .then(function (ack) {
        if (ack && ack.ok) {
          var method = String(ack.method || "").toLowerCase();
          if (method === "already_online") {
            ns.toast(ctx, "设备「" + device.name + "」当前已在线，无需唤醒");
            ns.refreshMyDevices(ctx, true);
          } else if (method === "self_lan") {
            ns.toast(ctx, "已由本机在同局域网向「" + device.name + "」直接发送远程开机魔术包");
          } else if (method === "lan_peer") {
            ns.toast(ctx, "已通过同局域网在线设备向「" + device.name + "」发送远程开机魔术包");
          } else if (method === "server") {
            ns.toast(ctx, "已通过服务器向「" + device.name + "」发送远程开机魔术包");
          } else {
            ns.toast(
              ctx,
              (ack.message && String(ack.message).trim()) ||
                "已向「" + device.name + "」发送远程开机指令"
            );
          }
          return;
        }
        var ackUiErr = ack && (ack.uiError || ack.ui_error);
        if (window.RCErrorDisplay && ackUiErr) {
          window.RCErrorDisplay.showToast(ackUiErr, {
            toastFn: function (msg) {
              ns.toast(ctx, msg);
            }
          });
        } else {
          var failMsg =
            (ack && ack.message && String(ack.message).trim()) ||
            "目标设备暂不支持或无法完成远程开机";
          ns.toast(ctx, "远程开机失败：" + failMsg);
        }
      })
      .catch(function (err) {
        if (window.RCErrorDisplay && window.RCErrorDisplay.extractUiError(err)) {
          window.RCErrorDisplay.showToast(err, {
            toastFn: function (msg) {
              ns.toast(ctx, msg);
            }
          });
        } else {
          ns.toast(ctx, "远程开机失败：" + String(err || "未知错误"));
        }
      })
      .then(function () {
        delete wolInflightIds[did];
        syncWolButtonsState(ctx);
      });
  }

  /* ── 设备壁纸快照与活跃会话同步 ──────────────────────────────── */
  function applyDeviceSnapshots(ctx, raw) {
    var map = {};
    var addEntry = function (entry, fallbackKey) {
      if (!entry || typeof entry !== "object") return;
      var keys = [];
      if (entry.key) keys.push(String(entry.key));
      if (fallbackKey) keys.push(String(fallbackKey));
      if (entry.addr) keys.push(String(entry.addr));
      if (entry.deviceId) keys.push(String(entry.deviceId));
      if (entry.name) keys.push(String(entry.name));
      keys.forEach(function (k) {
        var norm = String(k).trim();
        if (norm) map[norm] = entry;
      });
    };
    if (Array.isArray(raw)) {
      raw.forEach(function (item) {
        addEntry(item, null);
      });
    } else if (raw && typeof raw === "object") {
      Object.keys(raw).forEach(function (k) {
        addEntry(raw[k], k);
      });
    }
    ctx.state.deviceSnapshots = map;
    if (ctx.state.route === "p1") renderP1(ctx);
  }

  function applyActiveSessionState(ctx, raw) {
    if (Array.isArray(raw) && typeof ns.applyActiveSessionsList === "function") {
      ns.applyActiveSessionsList(ctx, raw);
      return;
    }
    var item =
      typeof ns.normalizeActiveSessionInfo === "function"
        ? ns.normalizeActiveSessionInfo(raw)
        : raw && typeof raw === "object"
          ? raw
          : { active: false, sessionId: 0 };
    if (typeof ns.applyActiveSessionsList === "function") {
      var list = Array.isArray(ctx.state.activeSessions) ? ctx.state.activeSessions.slice() : [];
      if (item.sessionId > 0) {
        list = list.filter(function (s) {
          return s && s.sessionId !== item.sessionId;
        });
        if (item.active) list.push(item);
        ns.applyActiveSessionsList(ctx, list);
        return;
      }
      if (!item.active) {
        ns.applyActiveSessionsList(ctx, []);
        return;
      }
    }
    ctx.state.activeSession = item;
    ctx.runtime.lastActiveWasDesktop = Boolean(item && item.mediaActive);
    ns.paintSidebarRows(ctx);
    if (ctx.state.route === "p1") renderP1(ctx);
    syncP1ToolPermissions(ctx);
    ns.renderP2SessionBar(ctx);
  }

  function syncP1ToolPermissions(ctx) {
    var device = ns.findDevice(ctx, ctx.state.deviceId);
    var specs = [
      { tool: "transfer", titleOk: "文件传输", titleDenied: "被控端已禁止本次远程协助使用文件传输" },
      { tool: "terminal", titleOk: "远程终端", titleDenied: "远程终端仅限本人账号使用" },
      { tool: "portmap", titleOk: "端口映射", titleDenied: "端口映射仅限本人账号使用" }
    ];
    specs.forEach(function (spec) {
      var forbidden = ns.isActiveToolForbiddenForDevice(ctx, spec.tool, device);
      var btns = document.querySelectorAll('.p1__tool[data-tool="' + spec.tool + '"]');
      Array.prototype.forEach.call(btns, function (btn) {
        btn.disabled = forbidden;
        btn.classList.toggle("is-disabled", forbidden);
        btn.setAttribute("aria-disabled", forbidden ? "true" : "false");
        btn.title = forbidden ? spec.titleDenied : spec.titleOk;
      });
    });
  }

  function resolveSessionTargetSid(ctx, sidOrDevice) {
    if (typeof sidOrDevice === "number" && Number.isInteger(sidOrDevice) && sidOrDevice > 0) {
      return sidOrDevice;
    }
    var sess = null;
    if (sidOrDevice && typeof sidOrDevice === "object") {
      if (Number.isInteger(Number(sidOrDevice.sessionId)) && Number(sidOrDevice.sessionId) > 0) {
        return Number(sidOrDevice.sessionId);
      }
      sess =
        typeof ns.findActiveSessionForDevice === "function"
          ? ns.findActiveSessionForDevice(ctx, sidOrDevice)
          : null;
    } else {
      var curDev = ns.findDevice(ctx, ctx.state.deviceId);
      sess =
        typeof ns.findActiveSessionForDevice === "function"
          ? ns.findActiveSessionForDevice(ctx, curDev) || ns.findActiveSessionForDevice(ctx, null)
          : ctx.state.activeSession;
    }
    return sess && sess.sessionId > 0 ? sess.sessionId : null;
  }

  function focusSessionWindow(ctx, sidOrDevice) {
    var targetSid = resolveSessionTargetSid(ctx, sidOrDevice);
    if (ctx.IS_TAURI && !targetSid) {
      ns.toast(ctx, "当前无活动远控会话");
      return;
    }
    if (ctx.IS_TAURI && typeof ctx.Bridge.focusSessionWindow === "function") {
      ctx.Bridge.focusSessionWindow(targetSid).catch(function (err) {
        ns.toast(ctx, "显示远控窗口失败：" + err);
      });
      return;
    }
    if (ctx.IS_TAURI && typeof ctx.Bridge.openSessionWindow === "function") {
      var sess =
        targetSid && typeof ns.findActiveSessionById === "function"
          ? ns.findActiveSessionById(ctx, targetSid)
          : ctx.state.activeSession;
      ctx.Bridge.openSessionWindow(Boolean(sess && sess.watchOnly), targetSid).catch(function (err) {
        ns.toast(ctx, "显示远控窗口失败：" + err);
      });
      return;
    }
    ns.toast(ctx, "已切换至远控窗口");
  }

  function disconnectActiveSession(ctx, options) {
    var opts = options || {};
    var silentSuccess = Boolean(opts.silentSuccess);
    var targetSid = resolveSessionTargetSid(
      ctx,
      opts.sessionId != null ? opts.sessionId : opts.device || null
    );
    if (ctx.IS_TAURI && !targetSid) {
      if (!silentSuccess) {
        ns.toast(ctx, "当前无活动远控会话");
      }
      return;
    }
    var callPromise = null;
    if (ctx.IS_TAURI && targetSid && typeof ctx.Bridge.disconnectSession === "function") {
      callPromise = ctx.Bridge.disconnectSession(targetSid, null);
    } else if (ctx.IS_TAURI && targetSid && typeof ctx.Bridge.sessionCommand === "function") {
      callPromise = ctx.Bridge.sessionCommand({ type: "disconnect" }, targetSid);
    }
    if (callPromise) {
      callPromise
        .then(function () {
          if (!silentSuccess) {
            ns.toast(ctx, "已断开远程控制");
          }
        })
        .catch(function (err) {
          var rootObj = typeof window !== "undefined" ? window : globalThis;
          if (rootObj && rootObj.RCErrorDisplay && rootObj.RCErrorDisplay.extractUiError(err)) {
            rootObj.RCErrorDisplay.showToast(err, {
              toastFn: function (msg) {
                ns.toast(ctx, msg);
              }
            });
          } else {
            ns.toast(ctx, "断开失败：" + formatRemoteDisconnectError(err));
          }
        });
      return;
    }
    applyActiveSessionState(ctx, { active: false, sessionId: targetSid || 0 });
    if (!silentSuccess) {
      ns.toast(ctx, "已断开远程控制");
    }
  }

  /* ── P1 控制端横幅与远程断开（#8）─────────────────────────────── */
  function getDeviceActiveControllers(device) {
    if (!device || !device.online) return [];
    return Array.isArray(device.activeControllers) ? device.activeControllers : [];
  }

  function getSidebarControllerCount(ctx, device) {
    if (!device || !device.online) return 0;
    var ctrls = getDeviceActiveControllers(device);
    if (ctrls.length > 0) return ctrls.length;
    return ns.hasActiveSessionForDevice(ctx, device) ? 1 : 0;
  }

  function controllerModeLabel(mode) {
    if (mode === "watch_only") return "观看模式";
    if (mode === "tools") return "工具连接";
    return "远程控制";
  }

  function controllerOsLabel(os) {
    var lower = String(os || "").toLowerCase();
    if (lower.indexOf("win") !== -1) return "Windows";
    if (lower.indexOf("android") !== -1) return "Android";
    if (
      lower.indexOf("ios") !== -1 ||
      lower.indexOf("iphone") !== -1 ||
      lower.indexOf("ipad") !== -1
    ) {
      return "iOS";
    }
    if (
      lower.indexOf("mac") !== -1 ||
      lower.indexOf("darwin") !== -1 ||
      lower.indexOf("apple") !== -1
    ) {
      return "macOS";
    }
    if (lower.indexOf("linux") !== -1) return "Linux";
    return os ? String(os) : "未知系统";
  }

  function controllerOsSymbol(os) {
    var lower = String(os || "").toLowerCase();
    if (lower.indexOf("win") !== -1) return "i-os-windows";
    if (lower.indexOf("android") !== -1) return "i-os-android";
    if (
      lower.indexOf("ios") !== -1 ||
      lower.indexOf("iphone") !== -1 ||
      lower.indexOf("ipad") !== -1
    ) {
      return "i-smartphone";
    }
    if (
      lower.indexOf("mac") !== -1 ||
      lower.indexOf("darwin") !== -1 ||
      lower.indexOf("apple") !== -1
    ) {
      return "i-os-macos";
    }
    return "i-laptop";
  }

  function formatControlledBannerText(controllers) {
    var total = controllers.length;
    var ownerCount = 0;
    for (var i = 0; i < total; i += 1) {
      if (controllers[i].isOwner) ownerCount += 1;
    }
    var guestCount = total - ownerCount;
    if (guestCount === 0) {
      return "当前有 " + total + " 台本账号设备正在控制此电脑";
    }
    if (ownerCount === 0) {
      return "当前有 " + total + " 台访客设备正在控制此电脑";
    }
    return (
      "当前有 " +
      total +
      " 台设备（" +
      ownerCount +
      " 台本账号、" +
      guestCount +
      " 台访客）正在控制此电脑"
    );
  }

  function formatRemoteDisconnectError(err) {
    var rootObj = typeof window !== "undefined" ? window : globalThis;
    if (
      rootObj &&
      rootObj.RCErrorDisplay &&
      typeof rootObj.RCErrorDisplay.formatToastText === "function"
    ) {
      var formatted = rootObj.RCErrorDisplay.formatToastText(err, "");
      if (formatted) return formatted;
    }
    if (err && typeof err === "object") {
      var ui = err.uiError || err.ui_error || err;
      var title = typeof ui.title === "string" ? ui.title.trim() : "";
      var message = typeof ui.message === "string" ? ui.message.trim() : "";
      var detail = typeof ui.detail === "string" ? ui.detail.trim() : "";
      if (title && message && message.indexOf(title) === -1 && title.length <= 16) {
        return title + "：" + message;
      }
      if (message) return message;
      if (title) return title;
      if (detail) return detail;
      if (typeof err.message === "string" && err.message.trim()) return err.message.trim();
      return "操作失败，请稍后重试";
    }
    if (typeof err === "string" && err.trim()) return err.trim();
    var str = err != null ? String(err) : "";
    return str && str !== "[object Object]" ? str : "未知错误";
  }

  function forceDisconnectRemoteController(ctx, device, controllerDeviceId, sessionId, triggerBtn) {
    if (!device) return;
    if (!device.deviceId || typeof ctx.Bridge.forceDisconnectRemoteDevice !== "function") {
      if (ns.hasActiveSessionForDevice(ctx, device)) {
        disconnectActiveSession(ctx, { device: device });
      }
      return;
    }
    if (triggerBtn) triggerBtn.disabled = true;
    ctx.Bridge.forceDisconnectRemoteDevice(
      device.deviceId,
      controllerDeviceId || null,
      sessionId || null
    )
      .then(function () {
        ns.toast(
          ctx,
          sessionId || controllerDeviceId ? "已发送断开该控制端指令" : "已发送断开所有远控指令"
        );
        ns.refreshMyDevices(ctx, true);
      })
      .catch(function (err) {
        var rootObj = typeof window !== "undefined" ? window : globalThis;
        if (rootObj && rootObj.RCErrorDisplay && rootObj.RCErrorDisplay.extractUiError(err)) {
          rootObj.RCErrorDisplay.showToast(err, {
            toastFn: function (msg) {
              ns.toast(ctx, msg);
            }
          });
        } else {
          ns.toast(ctx, "断开远控失败：" + formatRemoteDisconnectError(err));
        }
      })
      .then(function () {
        if (triggerBtn) triggerBtn.disabled = false;
      });
  }

  function renderP1ControllersPanel(ctx, device, controllers) {
    var p1ControllersPanel = ctx.dom.p1ControllersPanel;
    var p1BannerExpand = ctx.dom.p1BannerExpand;
    if (!p1ControllersPanel) return;
    p1ControllersPanel.textContent = "";
    if (!controllers || controllers.length === 0) {
      ctx.runtime.p1ControllersExpanded = false;
      p1ControllersPanel.hidden = true;
      if (p1BannerExpand) p1BannerExpand.setAttribute("aria-expanded", "false");
      return;
    }
    for (var i = 0; i < controllers.length; i += 1) {
      (function (ctrl) {
        var row = ns.el("div", "p1__ctrl-item");

        var osWrap = ns.el("span", "p1__ctrl-os");
        osWrap.appendChild(ns.useIcon(controllerOsSymbol(ctrl.controllerOs).slice(2), 15));
        row.appendChild(osWrap);

        var info = ns.el("div", "p1__ctrl-info");
        var nameRow = ns.el("div", "p1__ctrl-name-row");
        var nameEl = ns.el("span", "p1__ctrl-name", ctrl.controllerDeviceName);
        nameEl.title = ctrl.controllerDeviceName;
        nameRow.appendChild(nameEl);

        var rolePill = ns.el(
          "span",
          ctrl.isOwner ? "p1__ctrl-pill" : "p1__ctrl-pill p1__ctrl-pill--guest",
          ctrl.isOwner ? "本账号" : "访客"
        );
        nameRow.appendChild(rolePill);
        info.appendChild(nameRow);

        var metaParts = [controllerOsLabel(ctrl.controllerOs), controllerModeLabel(ctrl.mode)];
        if (ctrl.controllerDeviceId) {
          metaParts.push(ns.formatDeviceId(ctrl.controllerDeviceId));
        }
        info.appendChild(ns.el("div", "p1__ctrl-meta", metaParts.join(" · ")));
        row.appendChild(info);

        var discBtn = ns.el("button", "rc-btn rc-btn--secondary p1__ctrl-disconnect", "断开");
        discBtn.type = "button";
        discBtn.addEventListener("click", function (e) {
          e.stopPropagation();
          forceDisconnectRemoteController(
            ctx,
            device,
            ctrl.controllerDeviceId || null,
            ctrl.sessionId || null,
            discBtn
          );
        });
        row.appendChild(discBtn);

        p1ControllersPanel.appendChild(row);
      })(controllers[i]);
    }
    p1ControllersPanel.hidden = !ctx.runtime.p1ControllersExpanded;
    if (p1BannerExpand) {
      p1BannerExpand.setAttribute(
        "aria-expanded",
        ctx.runtime.p1ControllersExpanded ? "true" : "false"
      );
    }
  }

  function renderP1Banner(ctx, device) {
    var dom = ctx.dom;
    var controllers = device ? getDeviceActiveControllers(device) : [];
    var hasRemoteControllers = controllers.length > 0;
    var hasLocalSession = device ? ns.hasActiveSessionForDevice(ctx, device) : false;
    var visible = Boolean(device && (hasRemoteControllers || hasLocalSession));

    if (!visible) {
      ctx.runtime.p1ControllersExpanded = false;
      if (dom.p1BannerWrap) dom.p1BannerWrap.hidden = true;
      if (dom.p1SessionBanner) dom.p1SessionBanner.hidden = true;
      if (dom.p1BannerExpand) {
        dom.p1BannerExpand.hidden = true;
        dom.p1BannerExpand.setAttribute("aria-expanded", "false");
      }
      if (dom.p1ControllersPanel) {
        dom.p1ControllersPanel.hidden = true;
        dom.p1ControllersPanel.textContent = "";
      }
      return;
    }

    if (dom.p1BannerWrap) dom.p1BannerWrap.hidden = false;
    if (dom.p1SessionBanner) dom.p1SessionBanner.hidden = false;

    var activeAppCount =
      device && typeof ns.getActiveAppWindowCountForDevice === "function"
        ? ns.getActiveAppWindowCountForDevice(ctx, device)
        : 0;
    var deviceSess =
      device && typeof ns.findActiveSessionForDevice === "function"
        ? ns.findActiveSessionForDevice(ctx, device)
        : ctx.state.activeSession;
    var hasDesktopMedia = Boolean(deviceSess && deviceSess.mediaActive);

    if (hasRemoteControllers) {
      if (dom.p1BannerTag) dom.p1BannerTag.textContent = "被控中";
      if (dom.p1BannerText) {
        dom.p1BannerText.textContent =
          formatControlledBannerText(controllers) +
          (hasLocalSession && activeAppCount > 0
            ? "（含本机 " + activeAppCount + " 个应用窗口）"
            : "");
      }
      if (dom.p1BannerDisconnect) dom.p1BannerDisconnect.textContent = "断开所有远控";
      if (dom.p1BannerExpand) dom.p1BannerExpand.hidden = false;
      renderP1ControllersPanel(ctx, device, controllers);
    } else {
      ctx.runtime.p1ControllersExpanded = false;
      if (activeAppCount > 0 && !hasDesktopMedia) {
        if (dom.p1BannerTag) dom.p1BannerTag.textContent = "窗口模式";
        if (dom.p1BannerText) {
          dom.p1BannerText.textContent = "本机正在共享 " + activeAppCount + " 个独立应用窗口";
        }
      } else if (activeAppCount > 0) {
        if (dom.p1BannerTag) dom.p1BannerTag.textContent = "被控中";
        if (dom.p1BannerText) {
          dom.p1BannerText.textContent =
            "本机正在控制此电脑（已开 " + activeAppCount + " 个独立应用窗口）";
        }
      } else {
        if (dom.p1BannerTag) dom.p1BannerTag.textContent = "被控中";
        if (dom.p1BannerText) dom.p1BannerText.textContent = "本机正在控制此电脑";
      }
      if (dom.p1BannerDisconnect) dom.p1BannerDisconnect.textContent = "断开远控";
      if (dom.p1BannerExpand) {
        dom.p1BannerExpand.hidden = true;
        dom.p1BannerExpand.setAttribute("aria-expanded", "false");
      }
      if (dom.p1ControllersPanel) {
        dom.p1ControllersPanel.hidden = true;
        dom.p1ControllersPanel.textContent = "";
      }
    }
  }

  /* ── P1 预览卡渲染与事件绑定 ────────────────────────────────── */
  function renderP1(ctx) {
    var dom = ctx.dom;
    var device = ns.findDevice(ctx, ctx.state.deviceId);
    if (!device) {
      dom.p1Watermark.textContent = "RabbitControl";
      dom.p1Card.setAttribute("aria-label", "暂无选中设备");
      dom.p1Card.classList.remove("is-controlling");
      dom.p1Card.classList.remove("is-wol-ready");
      renderP1Banner(ctx, null);
      if (dom.p1ActiveOverlay) dom.p1ActiveOverlay.hidden = true;
      if (dom.p1WolBtn) dom.p1WolBtn.hidden = true;
      if (dom.p1PreviewName) dom.p1PreviewName.textContent = "暂无绑定设备";
      if (dom.p1PreviewHint) {
        dom.p1PreviewHint.textContent = "请在「远程协助」输入设备码，或在其他设备登录同一账号";
      }
      if (dom.p1Wallpaper) {
        dom.p1Wallpaper.hidden = true;
        dom.p1Wallpaper.removeAttribute("src");
      }
      if (dom.p1Preview) {
        dom.p1Preview.classList.remove("has-wallpaper");
        dom.p1Preview.classList.add("p1__preview--empty");
        dom.p1Preview.classList.add("p1__preview--offline");
      }
      return;
    }
    dom.p1Watermark.textContent = device.name;

    var snap = ns.findDeviceSnapshot(ctx, device);
    var wallpaperUrl =
      snap && snap.wallpaperDataUrl
        ? String(snap.wallpaperDataUrl)
        : device.snapshotUrl && String(device.snapshotUrl).length
          ? String(device.snapshotUrl)
          : "";
    var hasWallpaper = Boolean(wallpaperUrl);
    var offline = !device.online;

    if (dom.p1PreviewName) dom.p1PreviewName.textContent = device.name;
    if (dom.p1Preview) {
      var iconUse = dom.p1Preview.querySelector(".p1__preview-icon use");
      if (iconUse && device.icon) {
        var iconHref = "#i-" + device.icon;
        iconUse.setAttribute("href", iconHref);
        iconUse.setAttributeNS("http://www.w3.org/1999/xlink", "xlink:href", iconHref);
      }
      if (dom.p1Wallpaper) {
        if (hasWallpaper) {
          dom.p1Wallpaper.src = wallpaperUrl;
          dom.p1Wallpaper.hidden = false;
        } else {
          dom.p1Wallpaper.hidden = true;
          dom.p1Wallpaper.removeAttribute("src");
        }
      }
      dom.p1Preview.classList.toggle("has-wallpaper", hasWallpaper);
      dom.p1Preview.classList.toggle("p1__preview--empty", !hasWallpaper);
      dom.p1Preview.classList.toggle("p1__preview--offline", offline);
      if (!hasWallpaper && dom.p1PreviewHint) {
        dom.p1PreviewHint.textContent =
          snap && Number(snap.lastConnectedTs) > 0 ? "最近已连接" : "尚未连接过该设备";
      }
    }

    var desktopControlled = ns.isDesktopControlled(ctx, device);
    var showWolBtn = Boolean(
      device.isMine && !device.isLocal && !device.online && device.wolCapable && !desktopControlled
    );
    var wolReady = showWolBtn && device.wolReachable !== false;
    dom.p1Card.classList.toggle("is-controlling", desktopControlled);
    dom.p1Card.classList.toggle("is-wol-ready", wolReady);
    dom.p1Card.setAttribute(
      "aria-label",
      (desktopControlled ? "显示远控窗口：" : wolReady ? "远程开机：" : "进入桌面：") + device.name
    );
    renderP1Banner(ctx, device);
    if (dom.p1ActiveOverlay) dom.p1ActiveOverlay.hidden = !desktopControlled;
    if (dom.p1WolBtn) {
      dom.p1WolBtn.hidden = !showWolBtn;
      syncWolButtonsState(ctx);
    }
    syncP1ToolPermissions(ctx);
    var p1AppWinBtn = document.getElementById("btnP1AppWindows");
    if (p1AppWinBtn) {
      var winCount =
        typeof ns.getActiveAppWindowCountForDevice === "function"
          ? ns.getActiveAppWindowCountForDevice(ctx, device)
          : 0;
      var appWinLabel = p1AppWinBtn.querySelector(".p1__tool-label");
      if (appWinLabel) {
        appWinLabel.textContent = winCount > 0 ? "应用窗口 (" + winCount + ")" : "应用窗口";
      }
      p1AppWinBtn.classList.toggle("is-active-tool", winCount > 0);
    }
  }

  function wireP1(ctx) {
    var dom = ctx.dom;
    /* 预览卡整体可点击 → S1 会话（若当前正在远控此设备则直接聚焦远控窗） */
    dom.p1Card.addEventListener("click", function () {
      ns.openSession(ctx, false);
    });
    dom.p1Card.addEventListener("keydown", function (e) {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        ns.openSession(ctx, false);
      }
    });

    if (dom.p1BannerDisconnect) {
      dom.p1BannerDisconnect.addEventListener("click", function (e) {
        e.stopPropagation();
        var device = ns.findDevice(ctx, ctx.state.deviceId);
        var controllers = getDeviceActiveControllers(device);
        if (controllers.length > 0 && device && device.deviceId) {
          forceDisconnectRemoteController(ctx, device, null, null, dom.p1BannerDisconnect);
          if (
            typeof ctx.Bridge.forceDisconnectRemoteDevice === "function" &&
            ns.hasActiveSessionForDevice(ctx, device)
          ) {
            disconnectActiveSession(ctx, { silentSuccess: true, device: device });
          }
        } else {
          disconnectActiveSession(ctx, { device: device });
        }
      });
    }

    if (dom.p1BannerExpand) {
      dom.p1BannerExpand.addEventListener("click", function (e) {
        e.stopPropagation();
        var device = ns.findDevice(ctx, ctx.state.deviceId);
        var controllers = getDeviceActiveControllers(device);
        if (controllers.length === 0) return;
        ctx.runtime.p1ControllersExpanded = !ctx.runtime.p1ControllersExpanded;
        if (dom.p1ControllersPanel) {
          dom.p1ControllersPanel.hidden = !ctx.runtime.p1ControllersExpanded;
        }
        dom.p1BannerExpand.setAttribute(
          "aria-expanded",
          ctx.runtime.p1ControllersExpanded ? "true" : "false"
        );
      });
    }

    document.addEventListener(
      "pointerdown",
      function (e) {
        if (
          ctx.runtime.p1ControllersExpanded &&
          dom.p1BannerWrap &&
          !dom.p1BannerWrap.contains(e.target)
        ) {
          ctx.runtime.p1ControllersExpanded = false;
          if (dom.p1ControllersPanel) dom.p1ControllersPanel.hidden = true;
          if (dom.p1BannerExpand) dom.p1BannerExpand.setAttribute("aria-expanded", "false");
        }
      },
      true
    );

    if (dom.p1FocusSession) {
      dom.p1FocusSession.addEventListener("click", function (e) {
        e.stopPropagation();
        var device = ns.findDevice(ctx, ctx.state.deviceId);
        focusSessionWindow(ctx, device);
      });
    }

    if (dom.p1WolBtn) {
      dom.p1WolBtn.addEventListener("click", function (e) {
        e.stopPropagation();
        var dev = ns.findDevice(ctx, ctx.state.deviceId);
        if (dev) triggerDeviceWol(ctx, dev);
      });
      dom.p1WolBtn.addEventListener("keydown", function (e) {
        if (e.key === "Enter" || e.key === " ") {
          e.stopPropagation();
        }
      });
    }

    /* 工具条：文件传输 → W2 / 观看模式 → S1 只读 / 终端 → W3 / 端口映射 → W4 */
    var tools = document.querySelectorAll(".p1__tool[data-tool]");
    Array.prototype.forEach.call(tools, function (btn) {
      btn.addEventListener("click", function () {
        ns.openTool(ctx, btn.dataset.tool);
      });
    });
  }

  ns.setWolButtonBusy = setWolButtonBusy;
  ns.syncWolButtonsState = syncWolButtonsState;
  ns.triggerDeviceWol = triggerDeviceWol;
  ns.applyDeviceSnapshots = applyDeviceSnapshots;
  ns.applyActiveSessionState = applyActiveSessionState;
  ns.syncP1ToolPermissions = syncP1ToolPermissions;
  ns.focusSessionWindow = focusSessionWindow;
  ns.disconnectActiveSession = disconnectActiveSession;
  ns.getDeviceActiveControllers = getDeviceActiveControllers;
  ns.getSidebarControllerCount = getSidebarControllerCount;
  ns.controllerModeLabel = controllerModeLabel;
  ns.controllerOsLabel = controllerOsLabel;
  ns.controllerOsSymbol = controllerOsSymbol;
  ns.formatControlledBannerText = formatControlledBannerText;
  ns.forceDisconnectRemoteController = forceDisconnectRemoteController;
  ns.renderP1ControllersPanel = renderP1ControllersPanel;
  ns.renderP1Banner = renderP1Banner;
  ns.renderP1 = renderP1;
  ns.wireP1 = wireP1;
})();
