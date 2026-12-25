/* app-state.js —— 主窗口共享状态、DOM 缓存、常量、通用弹窗/剪贴板工具与设备模型规范化 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  var WIN = {
    transfer: ["transfer.html", "rc-transfer", "width=1400,height=860"],
    terminal: ["terminal.html", "rc-terminal", "width=1200,height=760"],
    portmap: ["portmap.html", "rc-portmap", "width=1280,height=780"],
    settings: ["settings.html", "rc-settings", "width=660,height=640"]
  };

  /* ── 小工具 ─────────────────────────────────────────────────── */
  function $(sel, root) {
    return (root || document).querySelector(sel);
  }

  function el(tag, cls, text) {
    var node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text != null) node.textContent = text;
    return node;
  }

  /* sprite 引用（内联 Lucide，离线可用；§3.5） */
  function useIcon(name, size, filled) {
    var svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("class", "ic ic--" + (size || 16) + (filled ? " ic--fill" : ""));
    svg.setAttribute("aria-hidden", "true");
    svg.setAttribute("focusable", "false");
    var use = document.createElementNS("http://www.w3.org/2000/svg", "use");
    use.setAttribute("href", "#i-" + name);
    /* 兼容旧 WebKit：xlink:href */
    use.setAttributeNS("http://www.w3.org/1999/xlink", "xlink:href", "#i-" + name);
    svg.appendChild(use);
    return svg;
  }

  function toast(ctx, text) {
    if (ctx && ctx.Overlay && typeof ctx.Overlay.toast === "function") {
      ctx.Overlay.toast(text);
    }
  }

  function createPasswordField(opts) {
    var options = opts || {};
    var wrap = el("div", "rc-modal__input-wrap");
    var input = el("input", "rc-modal__input rc-modal__input--secret");
    input.type = "password";
    input.autocomplete = "new-password";
    input.spellcheck = false;
    input.autocapitalize = "off";
    if (options.value != null) input.value = options.value;
    if (options.placeholder) input.placeholder = options.placeholder;
    if (options.ariaLabel) input.setAttribute("aria-label", options.ariaLabel);

    var eyeBtn = el("button", "rc-modal__input-eye");
    eyeBtn.type = "button";
    var eyeSvg = useIcon("eye-off", 16);
    var useEl = eyeSvg.querySelector("use");
    eyeBtn.appendChild(eyeSvg);
    var visible = false;
    function syncEye() {
      input.type = visible ? "text" : "password";
      var href = visible ? "#i-eye" : "#i-eye-off";
      if (useEl) {
        useEl.setAttribute("href", href);
        useEl.setAttributeNS("http://www.w3.org/1999/xlink", "xlink:href", href);
      }
      var label = visible ? "隐藏验证码" : "显示验证码";
      eyeBtn.setAttribute("aria-pressed", visible ? "true" : "false");
      eyeBtn.setAttribute("aria-label", label);
      eyeBtn.title = label;
    }
    syncEye();
    eyeBtn.addEventListener("click", function (e) {
      e.preventDefault();
      visible = !visible;
      syncEye();
      input.focus();
    });

    wrap.appendChild(input);
    wrap.appendChild(eyeBtn);
    return { wrap: wrap, input: input };
  }

  /* 打开工具窗口：Tauri 内走 Rust 侧 WebviewWindowBuilder（§8.3，原生窗口、可聚焦复用），
   * 浏览器预览时回落到 window.open（便于逐屏比对设计稿）。 */
  function openWindow(ctx, kind, sessionId) {
    if (ctx.IS_TAURI && ctx.Bridge && typeof ctx.Bridge.openToolWindow === "function") {
      ctx.Bridge.openToolWindow(kind, sessionId).catch(function (err) {
        toast(ctx, "打开窗口失败：" + err);
      });
      return;
    }
    var internals = window.__TAURI_INTERNALS__;
    if (internals && typeof internals.invoke === "function") {
      var args = { kind: kind };
      if (Number.isInteger(Number(sessionId)) && Number(sessionId) > 0) {
        args.sessionId = Number(sessionId);
      }
      internals.invoke("open_tool_window", args).catch(function (err) {
        toast(ctx, "打开窗口失败：" + err);
      });
      return;
    }
    var spec = WIN[kind];
    if (spec) {
      window.open(spec[0], spec[1], spec[2]);
    }
  }

  function fallbackCopy(text) {
    var ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.top = "-1000px";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand("copy");
    } catch (err) {
      /* 忽略：file:// 无剪贴板权限时静默（Toast 仍提示已复制，属 mock） */
    }
    document.body.removeChild(ta);
  }

  function copyTextWithFeedback(ctx, text, doneMsg) {
    var done = function () {
      toast(ctx, doneMsg || "已复制");
    };
    var webCopy = function () {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done, function () {
          fallbackCopy(text);
          done();
        });
      } else {
        fallbackCopy(text);
        done();
      }
    };
    if (ctx.IS_TAURI && ctx.Bridge && typeof ctx.Bridge.copyText === "function") {
      ctx.Bridge.copyText(text).then(done, webCopy);
    } else {
      webCopy();
    }
  }

  /* ── 应用内轻量弹窗（Tauri 一体化：密码输入 / 验证码设置 / 连接审批）── */
  function closeModal(ctx, skipCancel) {
    if (!ctx.runtime.activeModal) return;
    var prev = ctx.runtime.activeModal;
    ctx.runtime.activeModal = null;
    ctx.runtime.activeApprovalGen = null;
    if (prev.onKeyDown) {
      document.removeEventListener("keydown", prev.onKeyDown, true);
    }
    if (prev.backdrop && prev.backdrop.parentNode) {
      prev.backdrop.parentNode.removeChild(prev.backdrop);
    }
    if (!skipCancel && typeof prev.onCancel === "function") {
      prev.onCancel();
    }
  }

  function showModal(ctx, opts) {
    closeModal(ctx);
    if (ctx.Overlay && typeof ctx.Overlay.closeAll === "function") ctx.Overlay.closeAll();
    if (typeof ns.closeHistory === "function") ns.closeHistory(ctx);

    var backdrop = el("div", "rc-modal-backdrop");
    var dialog = el("div", opts.modalClass ? "rc-modal " + opts.modalClass : "rc-modal");
    dialog.setAttribute("role", "dialog");
    dialog.setAttribute("aria-modal", "true");
    if (opts.title) {
      dialog.appendChild(el("h3", "rc-modal__title", opts.title));
    }
    if (opts.desc) {
      dialog.appendChild(el("p", "rc-modal__desc", opts.desc));
    }
    if (opts.content) {
      dialog.appendChild(opts.content);
    }
    if (opts.actions) {
      dialog.appendChild(opts.actions);
    }
    backdrop.appendChild(dialog);

    var dismissible = opts.dismissible !== false;
    var canDismiss = function () {
      if (!dismissible) return false;
      if (typeof opts.canDismiss === "function" && !opts.canDismiss()) return false;
      return true;
    };
    if (dismissible) {
      backdrop.addEventListener("click", function (e) {
        if (e.target === backdrop && canDismiss()) {
          closeModal(ctx);
        }
      });
    }

    var onKeyDown = function (e) {
      if (e.key === "Escape" && dismissible) {
        e.preventDefault();
        e.stopPropagation();
        if (canDismiss()) {
          closeModal(ctx);
        }
      }
    };
    document.addEventListener("keydown", onKeyDown, true);

    document.body.appendChild(backdrop);
    ctx.runtime.activeModal = {
      backdrop: backdrop,
      onKeyDown: onKeyDown,
      onCancel: typeof opts.onCancel === "function" ? opts.onCancel : null
    };
    ctx.runtime.activeApprovalGen = opts.approvalGeneration != null ? opts.approvalGeneration : null;

    if (opts.focusEl && typeof opts.focusEl.focus === "function") {
      opts.focusEl.focus();
    }
  }

  /* ── 设备模型、图标与权限规范化 ──────────────────────────────── */
  function stripDeviceIdSep(val) {
    return String(val || "").replace(/[\s-]+/g, "");
  }

  function parseDeviceIdInput(raw) {
    var digits = String(raw || "").trim().replace(/[\s-]+/g, "");
    if (!/^[1-9]\d{8}$/.test(digits)) {
      return null;
    }
    return digits;
  }

  function formatDeviceId(raw) {
    var digits = String(raw || "").replace(/[\s-]+/g, "");
    if (/^\d{9}$/.test(digits)) {
      return digits.slice(0, 3) + " " + digits.slice(3, 6) + " " + digits.slice(6, 9);
    }
    return String(raw || "");
  }

  function iconForOs(os) {
    var lower = String(os || "").toLowerCase();
    if (lower.indexOf("win") !== -1) return "app-window";
    if (lower.indexOf("ipad") !== -1 || lower.indexOf("tablet") !== -1) return "tablet";
    if (lower.indexOf("ios") !== -1 || lower.indexOf("android") !== -1 || lower.indexOf("phone") !== -1) {
      return "smartphone";
    }
    return "laptop";
  }

  function groupForOs(os) {
    var ic = iconForOs(os);
    return ic === "smartphone" || ic === "tablet" ? "mobiles" : "computers";
  }

  function isMobileOs(os) {
    var lower = String(os || "").toLowerCase();
    return (
      lower.indexOf("android") !== -1 ||
      lower.indexOf("ios") !== -1 ||
      lower.indexOf("ipad") !== -1 ||
      lower.indexOf("iphone") !== -1
    );
  }

  function p3IconSpec(device) {
    var os = String((device && device.os) || "").toLowerCase();
    var kind = String((device && device.kind) || "").toLowerCase();
    if (os.indexOf("win") !== -1 || kind === "windows") {
      return { name: "os-windows", filled: true };
    }
    if (os.indexOf("mac") !== -1 || os.indexOf("darwin") !== -1 || kind === "mac") {
      return { name: "os-macos", filled: true };
    }
    if (os.indexOf("android") !== -1) {
      return { name: "os-android", filled: true };
    }
    if (os.indexOf("ipad") !== -1 || kind === "tablet") {
      return { name: "tablet", filled: false };
    }
    if (
      os.indexOf("ios") !== -1 ||
      os.indexOf("iphone") !== -1 ||
      kind === "phone" ||
      (device && device.group === "mobiles")
    ) {
      return { name: "smartphone", filled: false };
    }
    return { name: "laptop", filled: false };
  }

  function defaultAllowRemoteControlForOs(os) {
    return !isMobileOs(os);
  }

  function isMobileDevice(device) {
    if (!device) return false;
    return Boolean(
      device.group === "mobiles" ||
        isMobileOs(device.os) ||
        device.kind === "phone" ||
        device.kind === "tablet"
    );
  }

  function isRemoteControlDisabled(device) {
    if (!device || device.isLocal) return false;
    if (typeof device.allowRemoteControl === "boolean") {
      return !device.allowRemoteControl;
    }
    return isMobileDevice(device);
  }

  function canEnterDeviceControlPage(device) {
    if (!device || device.isLocal) return false;
    if (isRemoteControlDisabled(device)) return false;
    return true;
  }

  function canShowInSidebar(d) {
    return canEnterDeviceControlPage(d);
  }

  function findPreferredSidebarDevice(ctx) {
    var list = ctx.state.myDevices;
    for (var i = 0; i < list.length; i++) {
      if (canShowInSidebar(list[i]) && list[i].online) {
        return list[i];
      }
    }
    for (var j = 0; j < list.length; j++) {
      if (canShowInSidebar(list[j])) {
        return list[j];
      }
    }
    return null;
  }

  function parseDeviceTimestamp(ts) {
    if (!ts) return 0;
    var parsed = Date.parse(ts);
    return Number.isFinite(parsed) ? parsed : 0;
  }

  function compareMyDevices(a, b) {
    var onlineDiff = (b && b.online ? 1 : 0) - (a && a.online ? 1 : 0);
    if (onlineDiff !== 0) return onlineDiff;
    var localDiff = (b && b.isLocal ? 1 : 0) - (a && a.isLocal ? 1 : 0);
    if (localDiff !== 0) return localDiff;
    var tsDiff = parseDeviceTimestamp(b && b.lastSeenAt) - parseDeviceTimestamp(a && a.lastSeenAt);
    if (tsDiff !== 0) return tsDiff;
    var idA = String((a && a.deviceId) || "");
    var idB = String((b && b.deviceId) || "");
    if (idA < idB) return -1;
    if (idA > idB) return 1;
    return 0;
  }

  function sortMyDevices(list) {
    if (!Array.isArray(list)) return [];
    return list.sort(compareMyDevices);
  }

  function normalizeActiveController(raw) {
    if (!raw || typeof raw !== "object") return null;
    var sessionId =
      raw.sessionId != null
        ? String(raw.sessionId)
        : raw.session_id != null
          ? String(raw.session_id)
          : "";
    var controllerDeviceId =
      raw.controllerDeviceId != null
        ? String(raw.controllerDeviceId)
        : raw.controller_device_id != null
          ? String(raw.controller_device_id)
          : "";
    var controllerDeviceName =
      raw.controllerDeviceName != null
        ? String(raw.controllerDeviceName)
        : raw.controller_device_name != null
          ? String(raw.controller_device_name)
          : "";
    var controllerOs =
      raw.controllerOs != null
        ? String(raw.controllerOs)
        : raw.controller_os != null
          ? String(raw.controller_os)
          : "";
    var isOwner =
      raw.isOwner !== undefined ? Boolean(raw.isOwner) : Boolean(raw.is_owner);
    var mode = raw.mode != null ? String(raw.mode) : "remote_control";
    var connectedAtMs = Number(
      raw.connectedAtMs !== undefined ? raw.connectedAtMs : raw.connected_at_ms
    );
    return {
      sessionId: sessionId,
      controllerDeviceId: controllerDeviceId,
      controllerDeviceName:
        controllerDeviceName || formatDeviceId(controllerDeviceId) || "远端控制设备",
      controllerOs: controllerOs,
      isOwner: isOwner,
      mode: mode,
      connectedAtMs: isFinite(connectedAtMs) && connectedAtMs > 0 ? connectedAtMs : 0
    };
  }

  function normalizeActiveControllersList(rawList) {
    if (!Array.isArray(rawList)) return [];
    var out = [];
    for (var i = 0; i < rawList.length; i += 1) {
      var item = normalizeActiveController(rawList[i]);
      if (item) out.push(item);
    }
    return out;
  }

  function normalizeMyDevice(raw) {
    var did = String((raw && (raw.deviceId || raw.device_id)) || "");
    var formattedId = String((raw && (raw.formattedId || raw.formatted_id)) || formatDeviceId(did));
    var alias = String((raw && raw.alias) || "");
    var hostname = String((raw && raw.hostname) || "");
    var displayName = String(
      (raw && (raw.displayName || raw.display_name)) ||
        alias.trim() ||
        hostname.trim() ||
        formattedId ||
        did
    );
    var os = String((raw && raw.os) || "");
    var allowRemoteControl =
      raw && typeof raw.allowRemoteControl === "boolean"
        ? raw.allowRemoteControl
        : raw && typeof raw.allow_remote_control === "boolean"
          ? raw.allow_remote_control
          : defaultAllowRemoteControlForOs(os);
    var online = Boolean(raw && raw.online);
    var activeControllers = online
      ? normalizeActiveControllersList(
          raw && (raw.activeControllers !== undefined ? raw.activeControllers : raw.active_controllers)
        )
      : [];
    var wolReachable =
      raw && typeof raw.wolReachable === "boolean"
        ? raw.wolReachable
        : raw && typeof raw.wol_reachable === "boolean"
          ? raw.wol_reachable
          : null;
    var wolReachabilityReason = String(
      (raw && (raw.wolReachabilityReason || raw.wol_reachability_reason)) || ""
    );
    var powerControlCapable = Boolean(
      online &&
        raw &&
        (raw.powerControlCapable !== undefined
          ? raw.powerControlCapable
          : raw.power_control_capable)
    );
    var rawLastLan = raw && (raw.lastLanAddrs || raw.last_lan_addrs);
    var lastLanAddrs = Array.isArray(rawLastLan)
      ? rawLastLan.map(function (item) {
          return String(item || "").trim();
        }).filter(Boolean)
      : [];
    return {
      id: did,
      deviceId: did,
      formattedId: formattedId,
      hostname: hostname,
      alias: alias,
      name: displayName,
      os: os,
      appVersion: String((raw && (raw.appVersion || raw.app_version)) || ""),
      arch: String((raw && raw.arch) || ""),
      cpuModel: String((raw && (raw.cpuModel || raw.cpu_model)) || "").trim(),
      macAddress: String((raw && (raw.macAddress || raw.mac_address)) || "").trim(),
      totalMemoryMb:
        Number((raw && (raw.totalMemoryMb != null ? raw.totalMemoryMb : raw.total_memory_mb)) || 0) || 0,
      osVersion: String((raw && (raw.osVersion || raw.os_version)) || "").trim(),
      gpuModel: String((raw && (raw.gpuModel || raw.gpu_model)) || "").trim(),
      icon: iconForOs(os),
      group: groupForOs(os),
      online: online,
      inSession: Boolean(raw && (raw.inSession || raw.in_session)) || activeControllers.length > 0,
      activeControllers: activeControllers,
      isLocal: Boolean(raw && (raw.isLocal || raw.is_local)),
      wolCapable: Boolean(raw && (raw.wolCapable || raw.wol_capable)),
      wolReachable: wolReachable,
      wolReachabilityReason: wolReachabilityReason,
      powerControlCapable: powerControlCapable,
      lastLanAddrs: lastLanAddrs,
      allowRemoteAssist: Boolean(raw && (raw.allowRemoteAssist || raw.allow_remote_assist)),
      allowRemoteControl: allowRemoteControl,
      lastSeenAt: String((raw && (raw.lastSeenAt || raw.last_seen_at)) || ""),
      isMine: true
    };
  }

  function findDevice(ctx, id) {
    var state = ctx.state;
    var MOCK = ctx.MOCK;
    if (ctx.IS_TAURI) {
      for (var m = 0; m < state.myDevices.length; m++) {
        if (state.myDevices[m].id === id) return state.myDevices[m];
      }
      for (var s = 0; s < state.myDevices.length; s++) {
        if (canShowInSidebar(state.myDevices[s])) return state.myDevices[s];
      }
      return null;
    }
    for (var i = 0; i < MOCK.devices.length; i++) {
      if (MOCK.devices[i].id === id) return MOCK.devices[i];
    }
    /* P3 独有设备（本机 / 手机）也需支持路由回 P1 */
    var groups = [MOCK.p3.computers, MOCK.p3.mobiles];
    for (var g = 0; g < groups.length; g++) {
      for (var j = 0; j < groups[g].length; j++) {
        if (groups[g][j].id === id) return groups[g][j];
      }
    }
    return MOCK.devices[1];
  }

  function findMyDeviceById(ctx, deviceId) {
    if (!deviceId || !Array.isArray(ctx.state.myDevices)) return null;
    var norm = String(deviceId).replace(/[\s-]+/g, "");
    for (var i = 0; i < ctx.state.myDevices.length; i++) {
      var d = ctx.state.myDevices[i];
      var did = d && (d.deviceId || d.id);
      if (did && String(did).replace(/[\s-]+/g, "") === norm) {
        return d;
      }
    }
    return null;
  }

  function findDeviceSnapshot(ctx, device) {
    if (!device || !ctx.state.deviceSnapshots) return null;
    var candidates = [];
    if (device.id) {
      candidates.push(String(device.id));
      if (String(device.id).indexOf("lan:") === 0) {
        candidates.push(String(device.id).slice(4));
      }
    }
    if (device.addr) candidates.push(String(device.addr));
    if (device.deviceId) candidates.push(String(device.deviceId));
    if (device.name) candidates.push(String(device.name));
    for (var i = 0; i < candidates.length; i++) {
      var k = candidates[i].trim();
      if (k && ctx.state.deviceSnapshots[k]) return ctx.state.deviceSnapshots[k];
    }
    return null;
  }

  function hasActiveSessionForDevice(ctx, device) {
    if (!device) return false;
    if (typeof ns.findActiveSessionForDevice === "function") {
      return Boolean(ns.findActiveSessionForDevice(ctx, device));
    }
    var active = ctx.state.activeSession;
    return Boolean(active && active.active && ns.sessionMatchesDevice && ns.sessionMatchesDevice(active, device));
  }

  function isDesktopControlled(ctx, device) {
    if (!device) return false;
    var sess =
      typeof ns.findActiveSessionForDevice === "function"
        ? ns.findActiveSessionForDevice(ctx, device)
        : ctx.state.activeSession;
    return Boolean(sess && sess.active && sess.mediaActive);
  }

  function normalizeToolPermissions(raw) {
    if (!raw || typeof raw !== "object") {
      return {
        allowFileTransfer: true,
        allowTerminal: true,
        allowPortMap: true
      };
    }
    return {
      allowFileTransfer:
        typeof raw.allowFileTransfer === "boolean"
          ? raw.allowFileTransfer
          : typeof raw.allow_file_transfer === "boolean"
            ? raw.allow_file_transfer
            : true,
      allowTerminal:
        typeof raw.allowTerminal === "boolean"
          ? raw.allowTerminal
          : typeof raw.allow_terminal === "boolean"
            ? raw.allow_terminal
            : true,
      allowPortMap:
        typeof raw.allowPortMap === "boolean"
          ? raw.allowPortMap
          : typeof raw.allow_port_map === "boolean"
            ? raw.allow_port_map
            : true
    };
  }

  function isActiveToolForbiddenForDevice(ctx, tool, device) {
    var active =
      typeof ns.findActiveSessionForDevice === "function"
        ? ns.findActiveSessionForDevice(ctx, device)
        : ctx.state.activeSession;
    if (!active || !active.active) return false;
    var perms = active.toolPermissions;
    if (!perms) return false;
    if (tool === "transfer") return perms.allowFileTransfer === false;
    if (tool === "terminal") return perms.allowTerminal === false;
    if (tool === "portmap") return perms.allowPortMap === false;
    return false;
  }

  function isActiveFileTransferForbiddenForDevice(ctx, device) {
    return isActiveToolForbiddenForDevice(ctx, "transfer", device);
  }

  function guardRemoteControlTarget(ctx, device, localMsg) {
    if (!device || canEnterDeviceControlPage(device)) return true;
    if (device.isLocal) {
      toast(ctx, localMsg || "当前为本机设备，请选择其他在线设备连接");
    } else if (isRemoteControlDisabled(device)) {
      toast(
        ctx,
        isMobileDevice(device)
          ? "设备「" + device.name + "」未开启允许被远控，请先在手机端开启"
          : "设备「" + device.name + "」未开启允许远程控制，请先在设备端开启"
      );
    }
    return false;
  }

  function normalizeFailureToastKey(key) {
    var k = key == null ? "" : String(key).trim();
    return k || "__global__";
  }

  function markFailureToastShown(ctx, key) {
    var now = Date.now();
    var map = ctx.runtime.lastFailureToastByKey || (ctx.runtime.lastFailureToastByKey = {});
    Object.keys(map).forEach(function (existing) {
      if (now - map[existing] > 5000) delete map[existing];
    });
    map[normalizeFailureToastKey(key)] = now;
    if (!key) ctx.runtime.lastFailureToastAt = now;
  }

  function clearFailureToast(ctx, key) {
    var map = ctx.runtime.lastFailureToastByKey;
    if (map) delete map[normalizeFailureToastKey(key)];
  }

  function hasRecentFailureToast(ctx, key) {
    var now = Date.now();
    var map = ctx.runtime.lastFailureToastByKey || {};
    var ts = map[normalizeFailureToastKey(key)] || 0;
    return ts > 0 && now - ts < 1500;
  }

  /* ── 上下文工厂（由 app.js boot() 创建并注入各领域模块）────────── */
  function createAppContext() {
    var MOCK = window.RCMock;
    var Overlay = window.RCOverlay;
    var Bridge = window.RCBridge;
    var IS_TAURI = Boolean(Bridge && Bridge.isTauri);
    var p2PeerInput = $("#p2PeerInput");

    return {
      MOCK: MOCK,
      Overlay: Overlay,
      Bridge: Bridge,
      IS_TAURI: IS_TAURI,
      WIN: WIN,
      state: {
        /* route: 'p1' | 'p2' | 'p3' */
        route: "p1",
        /* 当前选中设备 id（P1 使用；P3 行点击也会更新它） */
        deviceId: MOCK ? MOCK.defaultDeviceId : null,
        /* 侧栏选中项 key：device:<id> / all / assist / favorites */
        sidebarKey: MOCK ? "device:" + MOCK.defaultDeviceId : "all",
        /* P2 状态（桌面端默认关闭远程协助，浏览器静态预览保持开启） */
        allowAssist: !IS_TAURI,
        codeVisible: true,
        verifyMode: 0,
        /* Tauri 一体化真实状态（非 Tauri 下保持空，不影响 mock） */
        hostStatus: null,
        serverStatus: null,
        lastDeviceCode: null,
        myDevices: [],
        gateStatus: null,
        permBannerDismissed: false,
        lanPeers: [],
        deviceSnapshots: {},
        activeSessions: [],
        activeSession: {
          sessionId: 0,
          active: false,
          target: "",
          deviceKey: "",
          deviceName: "",
          watchOnly: false,
          connected: false,
          mediaActive: false,
          phase: "",
          connectionMode: "auto",
          transport: null
        },
        /* P3 折叠状态 */
        p3Collapsed: { lan: false, computers: false, mobiles: false }
      },
      dom: {
        titlebarContext: $("#titlebarContext"),
        sidebarDevices: $("#sidebarDevices"),
        sidebarAssist: $("#sidebarAssist"),
        content: $("#content"),
        pages: {
          p1: $("#page-p1"),
          p2: $("#page-p2"),
          p3: $("#page-p3")
        },
        p1Card: $("#p1Card"),
        p1Watermark: $("#p1Watermark"),
        p1Preview: $("#p1Preview"),
        p1PreviewName: $("#p1PreviewName"),
        p1PreviewHint: $("#p1PreviewHint"),
        p1Wallpaper: $("#p1Wallpaper"),
        p1BannerWrap: $("#p1BannerWrap"),
        p1SessionBanner: $("#p1SessionBanner"),
        p1BannerTag: $("#p1BannerTag"),
        p1BannerText: $("#p1BannerText"),
        p1BannerDisconnect: $("#p1BannerDisconnect"),
        p1BannerExpand: $("#p1BannerExpand"),
        p1ControllersPanel: $("#p1ControllersPanel"),
        p1ActiveOverlay: $("#p1ActiveOverlay"),
        p1FocusSession: $("#p1FocusSession"),
        p1WolBtn: $("#p1WolBtn"),
        p2Allow: $("#p2Allow"),
        p2Body: $("#p2Body"),
        p2DeviceId: $("#p2DeviceId"),
        p2RefreshId: $("#p2RefreshId"),
        p2DeviceSub: $("#p2DeviceSub"),
        p2SessionBar: $("#p2SessionBar"),
        p2SessionList: $("#p2SessionList"),
        p2SessionText: $("#p2SessionText"),
        p2FocusSession: $("#p2FocusSession"),
        p2DisconnectSession: $("#p2DisconnectSession"),
        p2OpenAppWindows: $("#p2OpenAppWindows"),
        p2OpenTransfer: $("#p2OpenTransfer"),
        p2OpenTerminal: $("#p2OpenTerminal"),
        p2OpenPortmap: $("#p2OpenPortmap"),
        p2VerifyMode: $("#p2VerifyMode"),
        p2Code: $("#p2Code"),
        p2Eye: $("#p2Eye"),
        p2CodeSettings: $("#p2CodeSettings"),
        p2Copy: $("#p2Copy"),
        p2Refresh: $(".p2__refresh"),
        p2PeerInput: p2PeerInput,
        p2Connect: $("#p2Connect"),
        p2HistoryBtn: $("#p2HistoryBtn"),
        p2InputWrap: p2PeerInput ? p2PeerInput.parentNode : null,
        p3Groups: $("#p3Groups"),
        p3Empty: $("#p3Empty"),
        p3EmptyAssist: $("#p3EmptyAssist"),
        permBanner: $("#permBanner"),
        permBannerText: $("#permBannerText"),
        btnGrantPerms: $("#btnGrantPerms"),
        btnRecheckPerms: $("#btnRecheckPerms"),
        btnDismissPerms: $("#btnDismissPerms"),
        updateRestartBanner: $("#updateRestartBanner"),
        updateRestartBannerText: $("#updateRestartBannerText"),
        btnRestartForUpdate: $("#btnRestartForUpdate"),
        btnDismissUpdateRestart: $("#btnDismissUpdateRestart"),
        powerCountdownBanner: $("#powerCountdownBanner"),
        powerCountdownText: $("#powerCountdownText"),
        btnCancelPowerAction: $("#btnCancelPowerAction"),
        gateOverlay: $("#gateOverlay"),
        gateTitle: $("#gateTitle"),
        gateSubtitle: $("#gateSubtitle"),
        gateStepLoading: $("#gateStepLoading"),
        gateStepServer: $("#gateStepServer"),
        gateStepAuth: $("#gateStepAuth"),
        gateStepPasswordChange: $("#gateStepPasswordChange"),
        gateServerHost: $("#gateServerHost"),
        gateAdvToggle: $("#gateAdvToggle"),
        gateAdvPanel: $("#gateAdvPanel"),
        gateUseHttps: $("#gateUseHttps"),
        gateApiPort: $("#gateApiPort"),
        gateSignalPort: $("#gateSignalPort"),
        gateRelayPort: $("#gateRelayPort"),
        gateProbeResult: $("#gateProbeResult"),
        gateProbeBadge: $("#gateProbeBadge"),
        gateProbeMeta: $("#gateProbeMeta"),
        gateCaFingerprint: $("#gateCaFingerprint"),
        gateProbeReg: $("#gateProbeReg"),
        gateServerError: $("#gateServerError"),
        gateBackToLoginBtn: $("#gateBackToLoginBtn"),
        gateProbeBtn: $("#gateProbeBtn"),
        gateConfirmServerBtn: $("#gateConfirmServerBtn"),
        gateServerSummary: $("#gateServerSummary"),
        gateChangeServerBtn: $("#gateChangeServerBtn"),
        gateTabLogin: $("#gateTabLogin"),
        gateTabRegister: $("#gateTabRegister"),
        gateRegDisabledNotice: $("#gateRegDisabledNotice"),
        gateLoginForm: $("#gateLoginForm"),
        gateLoginEmail: $("#gateLoginEmail"),
        gateLoginPassword: $("#gateLoginPassword"),
        gateLoginError: $("#gateLoginError"),
        gateLoginBtn: $("#gateLoginBtn"),
        gateRegForm: $("#gateRegForm"),
        gateRegEmail: $("#gateRegEmail"),
        gateRegName: $("#gateRegName"),
        gateRegPassword: $("#gateRegPassword"),
        gateRegConfirm: $("#gateRegConfirm"),
        gateRegError: $("#gateRegError"),
        gateRegBtn: $("#gateRegBtn"),
        gateCpForm: $("#gateCpForm"),
        gateCpCurrent: $("#gateCpCurrent"),
        gateCpNew: $("#gateCpNew"),
        gateCpConfirm: $("#gateCpConfirm"),
        gateCpError: $("#gateCpError"),
        gateCpLogoutBtn: $("#gateCpLogoutBtn"),
        gateCpSubmitBtn: $("#gateCpSubmitBtn")
      },
      runtime: {
        p1ControllersExpanded: false,
        wolInflightIds: {},
        powerInflightIds: {},
        activePowerAction: null,
        lastActiveWasDesktop: false,
        lastActiveWasDesktopBySid: {},
        endedDesktopConsumedBySid: {},
        lastFailureToastAt: 0,
        lastFailureToastByKey: {},
        p2History: null,
        refreshingDeviceId: false,
        activeModal: null,
        activeApprovalGen: null,
        lastServerRev: -1,
        sessionLaunching: false,
        sessionLaunchSeq: 0,
        launchingTargets: {},
        permModalOpen: false,
        startupPermCheckedThisLaunch: false,
        lastMyDevicesRefreshAt: 0,
        myDevicesRefreshInFlight: false,
        myDevicesRefreshPromise: null,
        latestRelease: null,
        latestReleasesByOs: {},
        lastSilentUpdateCheckAt: 0,
        lastSilentUpdateAttemptAt: 0,
        silentUpdateCheckInFlight: false,
        silentUpdateStateByOs: {},
        activeMainRemoteUpdate: null,
        activeCtxMenu: null,
        lastPermSnapshot: null,
        gateLastProbe: null,
        gateLastProbeFormKey: null,
        gateProbeGen: 0,
        gateServerReqId: 0,
        gateServerSaving: false,
        gateServerViewOverride: false,
        gateAuthedInitialized: false
      }
    };
  }

  ns.WIN = WIN;
  ns.$ = $;
  ns.el = el;
  ns.useIcon = useIcon;
  ns.toast = toast;
  ns.createPasswordField = createPasswordField;
  ns.openWindow = openWindow;
  ns.fallbackCopy = fallbackCopy;
  ns.copyTextWithFeedback = copyTextWithFeedback;
  ns.closeModal = closeModal;
  ns.showModal = showModal;
  ns.stripDeviceIdSep = stripDeviceIdSep;
  ns.parseDeviceIdInput = parseDeviceIdInput;
  ns.formatDeviceId = formatDeviceId;
  ns.iconForOs = iconForOs;
  ns.groupForOs = groupForOs;
  ns.isMobileOs = isMobileOs;
  ns.p3IconSpec = p3IconSpec;
  ns.defaultAllowRemoteControlForOs = defaultAllowRemoteControlForOs;
  ns.isMobileDevice = isMobileDevice;
  ns.isRemoteControlDisabled = isRemoteControlDisabled;
  ns.canEnterDeviceControlPage = canEnterDeviceControlPage;
  ns.canShowInSidebar = canShowInSidebar;
  ns.findPreferredSidebarDevice = findPreferredSidebarDevice;
  ns.parseDeviceTimestamp = parseDeviceTimestamp;
  ns.compareMyDevices = compareMyDevices;
  ns.sortMyDevices = sortMyDevices;
  ns.normalizeActiveController = normalizeActiveController;
  ns.normalizeActiveControllersList = normalizeActiveControllersList;
  ns.normalizeMyDevice = normalizeMyDevice;
  ns.findDevice = findDevice;
  ns.findMyDeviceById = findMyDeviceById;
  ns.findDeviceSnapshot = findDeviceSnapshot;
  ns.hasActiveSessionForDevice = hasActiveSessionForDevice;
  ns.isDesktopControlled = isDesktopControlled;
  ns.normalizeToolPermissions = normalizeToolPermissions;
  ns.isActiveToolForbiddenForDevice = isActiveToolForbiddenForDevice;
  ns.isActiveFileTransferForbiddenForDevice = isActiveFileTransferForbiddenForDevice;
  ns.guardRemoteControlTarget = guardRemoteControlTarget;
  ns.markFailureToastShown = markFailureToastShown;
  ns.clearFailureToast = clearFailureToast;
  ns.hasRecentFailureToast = hasRecentFailureToast;
  ns.createAppContext = createAppContext;
})();
