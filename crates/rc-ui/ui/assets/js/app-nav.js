/* app-nav.js —— 主窗口标题栏、侧栏、三页路由与我的设备实时同步 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  var MY_DEVICES_FOREGROUND_COOLDOWN_MS = 30 * 1000;
  var MY_DEVICES_DEBOUNCE_MS = 1000;

  /* ── 标题栏上下文（§5.1）─────────────────────────────────────── */
  function renderTitlebar(ctx) {
    var titlebarContext = ctx.dom.titlebarContext;
    var state = ctx.state;
    titlebarContext.textContent = "";

    if (state.route === "p1") {
      var device = ns.findDevice(ctx, state.deviceId);
      if (!device) {
        var fallbackTitle = ns.el("h1", "titlebar__page", "我的设备");
        fallbackTitle.setAttribute("data-tauri-drag-region", "");
        titlebarContext.appendChild(fallbackTitle);
        return;
      }
      /* 在线 Pill（PILL_ONLINE_BG 底白字 + 前置在线绿点/离线灰点） */
      var pill = ns.el("span", "pill pill--online");
      pill.setAttribute("data-tauri-drag-region", "");
      var dot = ns.el("span", "dot " + (device.online ? "dot--online" : "dot--offline"));
      dot.setAttribute("data-tauri-drag-region", "");
      pill.appendChild(dot);
      pill.appendChild(document.createTextNode(device.online ? "在线" : "离线"));
      titlebarContext.appendChild(pill);

      var name = ns.el("span", "titlebar__device", device.name);
      name.title = device.name;
      name.setAttribute("data-tauri-drag-region", "");
      titlebarContext.appendChild(name);

      if (device.appVersion) {
        var verBadge = ns.el("span", "titlebar__version", "v" + device.appVersion);
        verBadge.setAttribute("data-tauri-drag-region", "");
        titlebarContext.appendChild(verBadge);
      }

      var targetRel =
        typeof ns.getDeviceLatestRelease === "function"
          ? ns.getDeviceLatestRelease(ctx, device)
          : ctx.runtime.latestRelease;
      if (ns.hasDeviceUpdate(ctx, device) && targetRel && targetRel.version) {
        var updBtn = ns.el(
          "button",
          "titlebar__update-btn",
          "可升级至 v" + targetRel.version
        );
        updBtn.type = "button";
        updBtn.title = "点击确认后在后台升级此设备（不弹出远控桌面）";
        updBtn.addEventListener("click", function () {
          ns.openMainRemoteUpdateModal(ctx, device);
        });
        titlebarContext.appendChild(updBtn);
      }

      var more = ns.el("button", "rc-btn rc-btn--ghost titlebar__more");
      more.type = "button";
      more.setAttribute("aria-label", "更多");
      more.appendChild(ns.useIcon("ellipsis", 16));
      more.addEventListener("click", function () {
        if (ctx.Overlay) ctx.Overlay.openO1();
      });
      titlebarContext.appendChild(more);
      return;
    }

    var title = ns.el("h1", "titlebar__page", state.route === "p2" ? "远程协助" : "全部设备");
    title.setAttribute("data-tauri-drag-region", "");
    titlebarContext.appendChild(title);
  }

  /* ── 标题栏图标（§5.1：本机更新图标 / copy 多窗占位 / account / menu）──── */
  function wireTitlebar(ctx) {
    var btnLocalAppUpdate = ns.$("#btnLocalAppUpdate");
    if (btnLocalAppUpdate) {
      btnLocalAppUpdate.addEventListener("click", function () {
        ns.closeHistory(ctx);
        if (ctx.Overlay && typeof ctx.Overlay.openUpdateDialog === "function") {
          ctx.Overlay.openUpdateDialog();
        }
      });
    }
    if (ctx.IS_TAURI && typeof ctx.Bridge.getAppInfo === "function" && !ctx.runtime.localAppVersion) {
      ctx.Bridge.getAppInfo()
        .then(function (info) {
          if (info && info.version) {
            ctx.runtime.localAppVersion = String(info.version);
            if (typeof ns.updateLocalAppUpdateButton === "function") {
              ns.updateLocalAppUpdateButton(ctx);
            }
          }
        })
        .catch(function () {});
    }
    var btnCopyWindow = ns.$("#btnCopyWindow");
    if (btnCopyWindow) {
      btnCopyWindow.addEventListener("click", function () {
        ns.closeHistory(ctx);
        ns.toast(ctx, "功能开发中");
      });
    }

    /* O1 工具行出口由本页接管（§6 O1：行为同 P1 工具条） */
    if (ctx.Overlay) {
      ctx.Overlay.onOpenTool = function (tool) {
        ns.openTool(ctx, tool);
      };
      ctx.Overlay.onOpenSettings = function () {
        ns.openWindow(ctx, "settings");
      };
      ctx.Overlay.onOpenAbout = function () {
        if (ctx.IS_TAURI && typeof ctx.Bridge.getAppInfo === "function") {
          ctx.Bridge.getAppInfo()
            .then(function (info) {
              ctx.Overlay.openAbout(info);
            })
            .catch(function () {
              ctx.Overlay.openAbout(null);
            });
          return;
        }
        ctx.Overlay.openAbout(null);
      };
      ctx.Overlay.onChangePassword = function () {
        if (!ctx.IS_TAURI) {
          ns.toast(ctx, "功能开发中");
          return;
        }
        ns.openChangePasswordModal(ctx);
      };
      ctx.Overlay.onLogout = function () {
        if (!ctx.IS_TAURI || typeof ctx.Bridge.authLogout !== "function") {
          ns.toast(ctx, "已退出登录（mock）");
          return;
        }
        ctx.Bridge.authLogout()
          .then(function (snap) {
            ns.applyGateStatus(ctx, snap);
            ns.toast(ctx, "已退出登录");
          })
          .catch(function (err) {
            ns.toast(ctx, "退出登录失败：" + err);
          });
      };
      ctx.Overlay.onUpdateCheckResult = function (res) {
        if (!res) return;
        if (res.currentVersion) {
          ctx.runtime.localAppVersion = String(res.currentVersion);
        }
        if (res.release && res.release.version) {
          if (typeof ns.setCachedReleaseForOs === "function") {
            ns.setCachedReleaseForOs(ctx, "macos", res.release);
          } else {
            ctx.runtime.latestRelease = res.release;
          }
        }
        if (typeof ns.updateLocalAppUpdateButton === "function") {
          ns.updateLocalAppUpdateButton(ctx);
        }
      };
      ctx.Overlay.toastHost = document.body;
    }
  }

  /* ── 侧栏（§5.1 / §3.6）────────────────────────────────────── */
  function buildSidebarRow(opts) {
    var row = ns.el("button", "sidebar__row");
    row.type = "button";
    row.dataset.key = opts.key;

    var dot = ns.el("span", "dot " + (opts.dot ? "dot--" + opts.dot : "dot--none"));
    row.appendChild(dot);

    var icon = ns.el("span", "sidebar__icon");
    icon.appendChild(ns.useIcon(opts.icon, 14));
    row.appendChild(icon);

    var name = ns.el("span", "sidebar__name", opts.name);
    name.title = opts.name;
    row.appendChild(name);

    row.addEventListener("click", opts.onClick);
    return row;
  }

  function renderSidebar(ctx) {
    /* §7.2 首帧骨架：BG_HOVER R_ROW 高 36 ×3（真实数据同步可用时立即替换） */
    ctx.dom.sidebarDevices.textContent = "";
    for (var s = 0; s < 3; s++) {
      ctx.dom.sidebarDevices.appendChild(ns.el("div", "sidebar__skeleton"));
    }
    ctx.dom.sidebarAssist.textContent = "";

    /* 数据同步可得（本期 mock），立即落真实行；
     * `?loading=sidebar` 保留骨架 1.2s，便于单独验收 §7.2 加载态。 */
    var holdMs = /(?:^|[?&])loading=sidebar(?:&|$)/.test(window.location.search) ? 1200 : 0;
    if (holdMs) {
      window.setTimeout(function () {
        paintSidebarRows(ctx);
      }, holdMs);
    } else {
      paintSidebarRows(ctx);
    }
  }

  function paintSidebarRows(ctx) {
    var sidebarDevices = ctx.dom.sidebarDevices;
    var sidebarAssist = ctx.dom.sidebarAssist;
    sidebarDevices.textContent = "";
    sidebarAssist.textContent = "";

    var appendControlledBadge = function (row, d) {
      var count = ns.getSidebarControllerCount(ctx, d);
      if (count <= 0) return;
      var ctrlBadge = ns.el("span", "sidebar__ctrl-badge");
      ctrlBadge.setAttribute("aria-label", "被控中（" + count + "）");
      ctrlBadge.title = "当前有 " + count + " 台设备正在控制此电脑";
      ctrlBadge.appendChild(ns.useIcon("monitor", 11));
      ctrlBadge.appendChild(ns.el("span", null, String(count)));
      row.appendChild(ctrlBadge);
    };

    if (ctx.IS_TAURI) {
      ctx.state.myDevices.forEach(function (d) {
        if (!ns.canShowInSidebar(d)) return;
        var row = buildSidebarRow({
          key: "device:" + d.id,
          dot: d.online ? "online" : "offline",
          icon: d.icon,
          name: d.name,
          onClick: function () {
            selectDevice(ctx, d.id, "p1");
          }
        });
        var nameNode = row.querySelector(".sidebar__name");
        if (nameNode && d.formattedId) {
          nameNode.title = d.name + " (" + d.formattedId + ")" + (d.isLocal ? " · 本机" : "");
        }
        row.addEventListener("contextmenu", function (e) {
          e.preventDefault();
          ns.openDeviceContextMenu(ctx, e.clientX, e.clientY, d);
        });
        appendControlledBadge(row, d);
        sidebarDevices.appendChild(row);
      });
    } else {
      ctx.MOCK.devices.forEach(function (d) {
        var row = buildSidebarRow({
          key: "device:" + d.id,
          dot: d.online ? "online" : "offline",
          icon: d.icon,
          name: d.name,
          onClick: function () {
            selectDevice(ctx, d.id, "p1");
          }
        });
        appendControlledBadge(row, d);
        sidebarDevices.appendChild(row);
      });
    }

    sidebarDevices.appendChild(
      buildSidebarRow({
        key: "all",
        dot: null,
        icon: "layout-grid",
        name: "全部设备",
        onClick: function () {
          go(ctx, "p3", "all");
        }
      })
    );

    sidebarAssist.appendChild(
      buildSidebarRow({
        key: "assist",
        dot: null,
        icon: "handshake",
        name: "开始协助",
        onClick: function () {
          go(ctx, "p2", "assist");
        }
      })
    );

    sidebarAssist.appendChild(
      buildSidebarRow({
        key: "favorites",
        dot: null,
        icon: "bookmark",
        name: "收藏设备",
        onClick: function () {
          go(ctx, "p3", "favorites");
        }
      })
    );

    syncSidebarSelection(ctx);
  }

  function syncSidebarSelection(ctx) {
    var rows = document.querySelectorAll(".sidebar__row");
    Array.prototype.forEach.call(rows, function (row) {
      var on = row.dataset.key === ctx.state.sidebarKey;
      row.classList.toggle("is-selected", on);
      if (on) {
        row.setAttribute("aria-current", "page");
      } else {
        row.removeAttribute("aria-current");
      }
    });
  }

  /* 侧栏分组折叠 */
  function wireSidebarGroups() {
    var heads = document.querySelectorAll(".sidebar__head");
    Array.prototype.forEach.call(heads, function (head) {
      head.addEventListener("click", function () {
        var group = head.parentNode;
        var collapsed = group.classList.toggle("is-collapsed");
        head.setAttribute("aria-expanded", collapsed ? "false" : "true");
      });
    });
  }

  /* ── 路由 ───────────────────────────────────────────────────── */
  function go(ctx, route, sidebarKey) {
    if (route !== "p1") {
      ctx.runtime.p1ControllersExpanded = false;
    }
    ctx.state.route = route;
    if (sidebarKey) ctx.state.sidebarKey = sidebarKey;

    var pages = ctx.dom.pages;
    Object.keys(pages).forEach(function (key) {
      pages[key].classList.toggle("is-active", key === route);
    });

    if (route === "p1") ns.renderP1(ctx);
    if (route === "p3") ns.renderP3(ctx);
    if (typeof ns.syncPermBannerVisibility === "function") {
      ns.syncPermBannerVisibility(ctx);
      if (
        route === "p2" &&
        !ctx.runtime.lastPermSnapshot &&
        typeof ns.checkAndRenderPermBanner === "function"
      ) {
        ns.checkAndRenderPermBanner(ctx);
      }
    }
    renderTitlebar(ctx);
    syncSidebarSelection(ctx);

    if (ctx.dom.content) ctx.dom.content.scrollTop = 0;
  }

  /* 侧栏是否收录该设备（P3 独有的本机/手机不在侧栏，选中态保持原样） */
  function inSidebar(ctx, id) {
    if (ctx.IS_TAURI) {
      for (var m = 0; m < ctx.state.myDevices.length; m++) {
        if (ctx.state.myDevices[m].id === id && ns.canShowInSidebar(ctx.state.myDevices[m])) {
          return true;
        }
      }
      return false;
    }
    for (var i = 0; i < ctx.MOCK.devices.length; i++) {
      if (ctx.MOCK.devices[i].id === id) return true;
    }
    return false;
  }

  function selectDevice(ctx, id, route) {
    var target = ns.findDevice(ctx, id);
    if (target && target.id === id && !ns.canEnterDeviceControlPage(target)) {
      if (ns.isRemoteControlDisabled(target)) {
        ns.toast(ctx, "设备「" + target.name + "」未开启允许远程控制，请先在设备端开启");
      }
      return;
    }
    if (ctx.state.deviceId !== id) {
      ctx.runtime.p1ControllersExpanded = false;
      if (typeof ns.closeAppWindowPicker === "function") {
        ns.closeAppWindowPicker(ctx);
      }
    }
    ctx.state.deviceId = id;
    if (typeof ns.syncPrimaryActiveSession === "function") {
      ns.syncPrimaryActiveSession(ctx);
    }
    /* 侧栏无该设备行时保留原选中项（避免主窗出现「无任何高亮」的破态） */
    var key = inSidebar(ctx, id) ? "device:" + id : ctx.state.sidebarKey;
    go(ctx, route || "p1", key);
  }

  /* 直达预览：index.html#p1 / #p2 / #p3 / #favorites（file:// 直接打开亦可），
   * 便于逐屏验收；不带 hash 时按 §2 初始状态落到 P1。 */
  function applyHashRoute(ctx) {
    var h = (window.location.hash || "").replace(/^#/, "");
    if (h === "p1" || h === "device") {
      go(ctx, "p1");
      return true;
    }
    if (h === "p2" || h === "assist") {
      go(ctx, "p2", "assist");
      return true;
    }
    if (h === "p3" || h === "all") {
      go(ctx, "p3", "all");
      return true;
    }
    if (h === "favorites") {
      go(ctx, "p3", "favorites");
      return true;
    }
    return false;
  }

  /* ── 我的设备状态同步与刷新 ─────────────────────────────────── */
  function applyMyDevices(ctx, list) {
    var rawList = Array.isArray(list) ? list : [];
    ctx.state.myDevices = ns.sortMyDevices(rawList.map(ns.normalizeMyDevice));
    if (ctx.IS_TAURI) {
      var curExists = ctx.state.myDevices.some(function (d) {
        return d.id === ctx.state.deviceId && ns.canShowInSidebar(d);
      });
      if (!curExists) {
        if (typeof ns.closeAppWindowPicker === "function") {
          ns.closeAppWindowPicker(ctx);
        }
        var preferred = ns.findPreferredSidebarDevice(ctx);
        if (preferred) {
          ctx.state.deviceId = preferred.id;
          if (typeof ns.syncPrimaryActiveSession === "function") {
            ns.syncPrimaryActiveSession(ctx);
          }
          if (ctx.state.route === "p1") {
            go(ctx, "p1", "device:" + preferred.id);
          }
        } else {
          ctx.state.deviceId = null;
          if (typeof ns.syncPrimaryActiveSession === "function") {
            ns.syncPrimaryActiveSession(ctx);
          }
          if (ctx.state.route === "p1") {
            go(ctx, "p3", "all");
          }
        }
      }
    }
    paintSidebarRows(ctx);
    if (ctx.state.route === "p3") ns.renderP3(ctx);
    if (ctx.state.route === "p1") {
      ns.renderP1(ctx);
      renderTitlebar(ctx);
    }
    if (typeof ns.refreshOpenO1ToolStates === "function") {
      ns.refreshOpenO1ToolStates(ctx);
    }
    if (ctx.runtime.activeMainRemoteUpdate) {
      var tracked = ns.findMyDeviceById(ctx, ctx.runtime.activeMainRemoteUpdate.deviceId);
      if (tracked) {
        ns.notifyMainRemoteUpdateDeviceStatus(ctx, tracked);
      }
    }
  }

  function applyDeviceStatusChanged(ctx, ev) {
    if (!ev || typeof ev !== "object") return;
    var did = String(ev.device_id || ev.deviceId || "").replace(/\s+/g, "");
    if (!did) return;
    var found = false;
    var updatedDevice = null;
    var prevAllowRc = true;
    for (var i = 0; i < ctx.state.myDevices.length; i++) {
      var d = ctx.state.myDevices[i];
      if (d.id === did) {
        prevAllowRc = Boolean(d.allowRemoteControl);
        var prevOnline = Boolean(d.online);
        if (typeof ev.online === "boolean") {
          d.online = ev.online;
          if (!ev.online) {
            d.inSession = false;
            d.activeControllers = [];
            d.powerControlCapable = false;
          } else if (Array.isArray(d.activeControllers) && d.activeControllers.length > 0) {
            d.inSession = true;
          }
          if (typeof ns.handleDeviceOnlineTransition === "function") {
            ns.handleDeviceOnlineTransition(ctx, d, prevOnline, d.online);
          }
        }
        if (typeof ev.hostname === "string" && ev.hostname) d.hostname = ev.hostname;
        if (typeof ev.alias === "string") d.alias = ev.alias;
        if (typeof ev.os === "string" && ev.os) {
          d.os = ev.os;
          d.icon = ns.iconForOs(ev.os);
          d.group = ns.groupForOs(ev.os);
        }
        var evAppVer =
          typeof ev.app_version === "string"
            ? ev.app_version
            : typeof ev.appVersion === "string"
              ? ev.appVersion
              : "";
        if (evAppVer) d.appVersion = evAppVer;
        if (typeof ev.arch === "string" && ev.arch) d.arch = ev.arch;
        var evCpu =
          typeof ev.cpu_model === "string"
            ? ev.cpu_model
            : typeof ev.cpuModel === "string"
              ? ev.cpuModel
              : "";
        if (evCpu.trim()) d.cpuModel = evCpu.trim();
        var evMac =
          typeof ev.mac_address === "string"
            ? ev.mac_address
            : typeof ev.macAddress === "string"
              ? ev.macAddress
              : "";
        if (evMac.trim()) d.macAddress = evMac.trim();
        var evMem = ev.total_memory_mb != null ? ev.total_memory_mb : ev.totalMemoryMb;
        if (Number(evMem) > 0) d.totalMemoryMb = Number(evMem);
        var evOsVer =
          typeof ev.os_version === "string"
            ? ev.os_version
            : typeof ev.osVersion === "string"
              ? ev.osVersion
              : "";
        if (evOsVer.trim()) d.osVersion = evOsVer.trim();
        var evGpu =
          typeof ev.gpu_model === "string"
            ? ev.gpu_model
            : typeof ev.gpuModel === "string"
              ? ev.gpuModel
              : "";
        if (evGpu.trim()) d.gpuModel = evGpu.trim();
        if (typeof ev.allow_remote_assist === "boolean") {
          d.allowRemoteAssist = ev.allow_remote_assist;
        } else if (typeof ev.allowRemoteAssist === "boolean") {
          d.allowRemoteAssist = ev.allowRemoteAssist;
        }
        if (typeof ev.allow_remote_control === "boolean") {
          d.allowRemoteControl = ev.allow_remote_control;
        } else if (typeof ev.allowRemoteControl === "boolean") {
          d.allowRemoteControl = ev.allowRemoteControl;
        }
        if (typeof ev.wol_capable === "boolean") {
          d.wolCapable = ev.wol_capable;
        } else if (typeof ev.wolCapable === "boolean") {
          d.wolCapable = ev.wolCapable;
        }
        if (typeof ev.power_control_capable === "boolean") {
          d.powerControlCapable = Boolean(d.online && ev.power_control_capable);
        } else if (typeof ev.powerControlCapable === "boolean") {
          d.powerControlCapable = Boolean(d.online && ev.powerControlCapable);
        }
        d.name = d.alias.trim() || d.hostname.trim() || d.formattedId || did;
        ns.notifyMainRemoteUpdateDeviceStatus(ctx, d);
        updatedDevice = d;
        found = true;
        break;
      }
    }
    if (!found) {
      refreshMyDevices(ctx, true);
      return;
    }
    ns.sortMyDevices(ctx.state.myDevices);
    if (
      updatedDevice &&
      ctx.state.deviceId === updatedDevice.id &&
      !ns.canEnterDeviceControlPage(updatedDevice)
    ) {
      var nextPreferred = ns.findPreferredSidebarDevice(ctx);
      var disabledNow = !updatedDevice.isLocal && !updatedDevice.allowRemoteControl;
      if (ctx.state.route === "p1") {
        paintSidebarRows(ctx);
        if (nextPreferred) {
          selectDevice(ctx, nextPreferred.id, "p1");
        } else {
          ctx.state.deviceId = null;
          if (typeof ns.syncPrimaryActiveSession === "function") {
            ns.syncPrimaryActiveSession(ctx);
          }
          if (typeof ns.closeAppWindowPicker === "function") {
            ns.closeAppWindowPicker(ctx);
          }
          go(ctx, "p3", "all");
        }
        if (disabledNow) {
          ns.toast(ctx, "设备「" + updatedDevice.name + "」已关闭允许远程控制");
        }
        return;
      }
      ctx.state.deviceId = nextPreferred ? nextPreferred.id : null;
      if (typeof ns.syncPrimaryActiveSession === "function") {
        ns.syncPrimaryActiveSession(ctx);
      }
      if (typeof ns.closeAppWindowPicker === "function") {
        ns.closeAppWindowPicker(ctx);
      }
      if (disabledNow && prevAllowRc) {
        ns.toast(ctx, "设备「" + updatedDevice.name + "」已关闭允许远程控制");
      }
    }
    paintSidebarRows(ctx);
    if (ctx.state.route === "p3") ns.renderP3(ctx);
    if (ctx.state.route === "p1") {
      ns.renderP1(ctx);
      renderTitlebar(ctx);
    }
    if (typeof ns.refreshOpenO1ToolStates === "function") {
      ns.refreshOpenO1ToolStates(ctx);
    }
  }

  function applyDeviceWolChanged(ctx, ev) {
    if (!ev || typeof ev !== "object") return;
    var did = String(ev.device_id || ev.deviceId || "").replace(/\s+/g, "");
    if (!did) return;
    var changed = false;
    var onlineChanged = false;
    for (var i = 0; i < ctx.state.myDevices.length; i++) {
      var d = ctx.state.myDevices[i];
      if (d.id === did) {
        if (typeof ev.wolCapable === "boolean" && d.wolCapable !== ev.wolCapable) {
          d.wolCapable = ev.wolCapable;
          changed = true;
        } else if (typeof ev.wol_capable === "boolean" && d.wolCapable !== ev.wol_capable) {
          d.wolCapable = ev.wol_capable;
          changed = true;
        }
        if (typeof ev.online === "boolean" && d.online !== ev.online) {
          var prevOnline = Boolean(d.online);
          d.online = ev.online;
          if (!ev.online) {
            d.inSession = false;
            d.activeControllers = [];
            d.powerControlCapable = false;
          } else if (Array.isArray(d.activeControllers) && d.activeControllers.length > 0) {
            d.inSession = true;
          }
          if (typeof ns.handleDeviceOnlineTransition === "function") {
            ns.handleDeviceOnlineTransition(ctx, d, prevOnline, d.online);
          }
          changed = true;
          onlineChanged = true;
        }
        break;
      }
    }
    if (!changed) return;
    if (onlineChanged) {
      ns.sortMyDevices(ctx.state.myDevices);
      paintSidebarRows(ctx);
    }
    if (ctx.state.route === "p3") ns.renderP3(ctx);
    if (ctx.state.route === "p1") {
      ns.renderP1(ctx);
      renderTitlebar(ctx);
    }
    if (typeof ns.refreshOpenO1ToolStates === "function") {
      ns.refreshOpenO1ToolStates(ctx);
    }
  }

  function applyDeviceControlStateChanged(ctx, ev) {
    if (!ev || typeof ev !== "object") return;
    var did = ns.stripDeviceIdSep(ev.deviceId || ev.device_id || "");
    if (!did) return;
    var controllers = ns.normalizeActiveControllersList(
      ev.activeControllers !== undefined ? ev.activeControllers : ev.active_controllers
    );
    var updated = false;
    for (var i = 0; i < ctx.state.myDevices.length; i++) {
      var d = ctx.state.myDevices[i];
      if (ns.stripDeviceIdSep(d.deviceId || d.id) === did) {
        d.activeControllers = controllers;
        d.inSession = Boolean(d.online) && d.activeControllers.length > 0;
        updated = true;
        break;
      }
    }
    if (!updated) return;
    paintSidebarRows(ctx);
    if (ctx.state.route === "p3") ns.renderP3(ctx);
    if (ctx.state.route === "p1") {
      ns.renderP1(ctx);
      renderTitlebar(ctx);
    }
  }

  function refreshMyDevices(ctx, force) {
    if (!ctx.IS_TAURI || typeof ctx.Bridge.listMyDevices !== "function") {
      return Promise.resolve();
    }
    if (ctx.runtime.myDevicesRefreshInFlight && ctx.runtime.myDevicesRefreshPromise) {
      return ctx.runtime.myDevicesRefreshPromise;
    }
    var now = Date.now();
    if (
      !force &&
      ctx.runtime.lastMyDevicesRefreshAt > 0 &&
      now - ctx.runtime.lastMyDevicesRefreshAt < MY_DEVICES_DEBOUNCE_MS
    ) {
      return Promise.resolve();
    }
    ctx.runtime.myDevicesRefreshInFlight = true;
    ctx.runtime.myDevicesRefreshPromise = ctx.Bridge.listMyDevices()
      .then(function (list) {
        ctx.runtime.lastMyDevicesRefreshAt = Date.now();
        applyMyDevices(ctx, list);
        if (
          typeof ns.hasControllableRemoteDeviceForOs === "function" &&
          typeof ns.runSilentUpdateCheckForOs === "function" &&
          ns.hasControllableRemoteDeviceForOs(ctx, "windows")
        ) {
          ns.runSilentUpdateCheckForOs(ctx, "windows", false);
        }
      })
      .catch(function (err) {
        if (String(err || "").indexOf("登录") !== -1) {
          ns.refreshGateStatus(ctx);
        }
      })
      .then(function () {
        ctx.runtime.myDevicesRefreshInFlight = false;
        ctx.runtime.myDevicesRefreshPromise = null;
      });
    return ctx.runtime.myDevicesRefreshPromise;
  }

  function refreshMyDevicesIfStale(ctx, cooldownMs) {
    if (!ctx.IS_TAURI || typeof ctx.Bridge.listMyDevices !== "function") {
      return Promise.resolve();
    }
    if (ctx.runtime.myDevicesRefreshInFlight && ctx.runtime.myDevicesRefreshPromise) {
      return ctx.runtime.myDevicesRefreshPromise;
    }
    var ttl = typeof cooldownMs === "number" ? cooldownMs : MY_DEVICES_FOREGROUND_COOLDOWN_MS;
    if (
      ctx.runtime.lastMyDevicesRefreshAt > 0 &&
      Date.now() - ctx.runtime.lastMyDevicesRefreshAt < ttl
    ) {
      return Promise.resolve();
    }
    return refreshMyDevices(ctx, true);
  }

  ns.renderTitlebar = renderTitlebar;
  ns.wireTitlebar = wireTitlebar;
  ns.buildSidebarRow = buildSidebarRow;
  ns.renderSidebar = renderSidebar;
  ns.paintSidebarRows = paintSidebarRows;
  ns.syncSidebarSelection = syncSidebarSelection;
  ns.wireSidebarGroups = wireSidebarGroups;
  ns.go = go;
  ns.inSidebar = inSidebar;
  ns.selectDevice = selectDevice;
  ns.applyHashRoute = applyHashRoute;
  ns.applyMyDevices = applyMyDevices;
  ns.applyDeviceStatusChanged = applyDeviceStatusChanged;
  ns.applyDeviceWolChanged = applyDeviceWolChanged;
  ns.applyDeviceControlStateChanged = applyDeviceControlStateChanged;
  ns.refreshMyDevices = refreshMyDevices;
  ns.refreshMyDevicesIfStale = refreshMyDevicesIfStale;
})();
