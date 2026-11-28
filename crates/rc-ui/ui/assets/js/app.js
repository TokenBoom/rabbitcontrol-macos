/* app.js —— 主窗口 P1 / P2 / P3：侧栏路由 + 页面交互
 *
 * 唯一依据：docs/reference/design/08-ui-design.md
 *   §2 初始状态：默认选中 yii's MacBook Pro → P1、侧栏两组展开、无浮层
 *   §2 导航状态机：[我的设备] 设备行 → P1；全部设备行 → P3；
 *                  [远程协助] 开始协助 → P2；收藏设备 → P3（本期同 P3）
 *   §5.1 标题栏上下文 / 侧栏折叠
 *   §6 P1 / P2 / P3 逐屏交互
 *   §7.2 侧栏加载骨架、P3 空态
 *   §7.4 Toast 统一出口；Esc 关闭浮层（浮层本身由 overlay.js 管理）
 *
 * mock 数据统一从 window.RCMock（assets/js/mock.js，§6.0 单一数据源）取，
 * 本文件不内联任何展示数据。
 */
(function () {
  "use strict";

  var MOCK = window.RCMock;
  var Overlay = window.RCOverlay;
  var Bridge = window.RCBridge;
  var IS_TAURI = Boolean(Bridge && Bridge.isTauri);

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

  function toast(text) {
    if (Overlay && typeof Overlay.toast === "function") {
      Overlay.toast(text);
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
  function openWindow(kind) {
    if (IS_TAURI && Bridge && typeof Bridge.openToolWindow === "function") {
      Bridge.openToolWindow(kind).catch(function (err) {
        toast("打开窗口失败：" + err);
      });
      return;
    }
    var internals = window.__TAURI_INTERNALS__;
    if (internals && typeof internals.invoke === "function") {
      internals.invoke("open_tool_window", { kind: kind }).catch(function (err) {
        toast("打开窗口失败：" + err);
      });
      return;
    }
    var spec = WIN[kind];
    if (spec) {
      window.open(spec[0], spec[1], spec[2]);
    }
  }

  var WIN = {
    transfer: ["transfer.html", "rc-transfer", "width=1400,height=860"],
    terminal: ["terminal.html", "rc-terminal", "width=1200,height=760"],
    portmap: ["portmap.html", "rc-portmap", "width=1280,height=780"],
    settings: ["settings.html", "rc-settings", "width=660,height=640"]
  };

  /* ── 路由状态 ───────────────────────────────────────────────── */
  var state = {
    /* route: 'p1' | 'p2' | 'p3' */
    route: "p1",
    /* 当前选中设备 id（P1 使用；P3 行点击也会更新它） */
    deviceId: MOCK.defaultDeviceId,
    /* 侧栏选中项 key：device:<id> / all / assist / favorites */
    sidebarKey: "device:" + MOCK.defaultDeviceId,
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
    activeSession: {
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
  };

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
    return lower.indexOf("android") !== -1 || lower.indexOf("ios") !== -1 || lower.indexOf("ipad") !== -1 || lower.indexOf("iphone") !== -1;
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
    if (os.indexOf("ios") !== -1 || os.indexOf("iphone") !== -1 || kind === "phone" || (device && device.group === "mobiles")) {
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

  function canEnterDeviceControlPage(device) {
    if (!device || device.isLocal) return false;
    if (isRemoteControlDisabled(device)) return false;
    return true;
  }

  function canShowInSidebar(d) {
    return canEnterDeviceControlPage(d);
  }

  function findPreferredSidebarDevice() {
    for (var i = 0; i < state.myDevices.length; i++) {
      if (canShowInSidebar(state.myDevices[i]) && state.myDevices[i].online) {
        return state.myDevices[i];
      }
    }
    for (var j = 0; j < state.myDevices.length; j++) {
      if (canShowInSidebar(state.myDevices[j])) {
        return state.myDevices[j];
      }
    }
    return null;
  }

  function isRemoteControlDisabled(device) {
    if (!device || device.isLocal) return false;
    if (typeof device.allowRemoteControl === "boolean") {
      return !device.allowRemoteControl;
    }
    return isMobileDevice(device);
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
      totalMemoryMb: Number((raw && (raw.totalMemoryMb != null ? raw.totalMemoryMb : raw.total_memory_mb)) || 0) || 0,
      osVersion: String((raw && (raw.osVersion || raw.os_version)) || "").trim(),
      gpuModel: String((raw && (raw.gpuModel || raw.gpu_model)) || "").trim(),
      icon: iconForOs(os),
      group: groupForOs(os),
      online: online,
      inSession: Boolean(raw && (raw.inSession || raw.in_session)) || activeControllers.length > 0,
      activeControllers: activeControllers,
      isLocal: Boolean(raw && (raw.isLocal || raw.is_local)),
      wolCapable: Boolean(raw && (raw.wolCapable || raw.wol_capable)),
      allowRemoteAssist: Boolean(raw && (raw.allowRemoteAssist || raw.allow_remote_assist)),
      allowRemoteControl: allowRemoteControl,
      lastSeenAt: String((raw && (raw.lastSeenAt || raw.last_seen_at)) || ""),
      isMine: true
    };
  }

  function findDevice(id) {
    if (IS_TAURI) {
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

  /* ── 标题栏上下文（§5.1）─────────────────────────────────────── */
  var titlebarContext = $("#titlebarContext");

  function renderTitlebar() {
    titlebarContext.textContent = "";

    if (state.route === "p1") {
      var device = findDevice(state.deviceId);
      if (!device) {
        var fallbackTitle = el("h1", "titlebar__page", "我的设备");
        fallbackTitle.setAttribute("data-tauri-drag-region", "");
        titlebarContext.appendChild(fallbackTitle);
        return;
      }
      /* 在线 Pill（PILL_ONLINE_BG 底白字 + 前置在线绿点/离线灰点） */
      var pill = el("span", "pill pill--online");
      pill.setAttribute("data-tauri-drag-region", "");
      var dot = el("span", "dot " + (device.online ? "dot--online" : "dot--offline"));
      dot.setAttribute("data-tauri-drag-region", "");
      pill.appendChild(dot);
      pill.appendChild(document.createTextNode(device.online ? "在线" : "离线"));
      titlebarContext.appendChild(pill);

      var name = el("span", "titlebar__device", device.name);
      name.title = device.name;
      name.setAttribute("data-tauri-drag-region", "");
      titlebarContext.appendChild(name);

      if (device.appVersion) {
        var verBadge = el("span", "titlebar__version", "v" + device.appVersion);
        verBadge.setAttribute("data-tauri-drag-region", "");
        titlebarContext.appendChild(verBadge);
      }

      if (hasDeviceUpdate(device)) {
        var updBtn = el(
          "button",
          "titlebar__update-btn",
          "可升级至 v" + latestRelease.version
        );
        updBtn.type = "button";
        updBtn.title = "点击确认后在后台升级此设备（不弹出远控桌面）";
        updBtn.addEventListener("click", function () {
          openMainRemoteUpdateModal(device);
        });
        titlebarContext.appendChild(updBtn);
      }

      var more = el("button", "rc-btn rc-btn--ghost titlebar__more");
      more.type = "button";
      more.setAttribute("aria-label", "更多");
      more.appendChild(useIcon("ellipsis", 16));
      more.addEventListener("click", function () {
        if (Overlay) Overlay.openO1();
      });
      titlebarContext.appendChild(more);
      return;
    }

    var title = el("h1", "titlebar__page", state.route === "p2" ? "远程协助" : "全部设备");
    title.setAttribute("data-tauri-drag-region", "");
    titlebarContext.appendChild(title);
  }

  /* ── 侧栏（§5.1 / §3.6）────────────────────────────────────── */
  var sidebarDevices = $("#sidebarDevices");
  var sidebarAssist = $("#sidebarAssist");

  function buildSidebarRow(opts) {
    var row = el("button", "sidebar__row");
    row.type = "button";
    row.dataset.key = opts.key;

    var dot = el("span", "dot " + (opts.dot ? "dot--" + opts.dot : "dot--none"));
    row.appendChild(dot);

    var icon = el("span", "sidebar__icon");
    icon.appendChild(useIcon(opts.icon, 14));
    row.appendChild(icon);

    var name = el("span", "sidebar__name", opts.name);
    name.title = opts.name;
    row.appendChild(name);

    row.addEventListener("click", opts.onClick);
    return row;
  }

  function renderSidebar() {
    /* §7.2 首帧骨架：BG_HOVER R_ROW 高 36 ×3（真实数据同步可用时立即替换） */
    sidebarDevices.textContent = "";
    for (var s = 0; s < 3; s++) {
      sidebarDevices.appendChild(el("div", "sidebar__skeleton"));
    }
    sidebarAssist.textContent = "";

    /* 数据同步可得（本期 mock），立即落真实行；
     * `?loading=sidebar` 保留骨架 1.2s，便于单独验收 §7.2 加载态。 */
    var holdMs = /(?:^|[?&])loading=sidebar(?:&|$)/.test(window.location.search) ? 1200 : 0;
    if (holdMs) {
      window.setTimeout(paintSidebarRows, holdMs);
    } else {
      paintSidebarRows();
    }
  }

  function paintSidebarRows() {
    sidebarDevices.textContent = "";
    sidebarAssist.textContent = "";

    var appendControlledBadge = function (row, d) {
      var count = getSidebarControllerCount(d);
      if (count <= 0) return;
      var ctrlBadge = el("span", "sidebar__ctrl-badge");
      ctrlBadge.setAttribute("aria-label", "被控中（" + count + "）");
      ctrlBadge.title = "当前有 " + count + " 台设备正在控制此电脑";
      ctrlBadge.appendChild(useIcon("monitor", 11));
      ctrlBadge.appendChild(el("span", null, String(count)));
      row.appendChild(ctrlBadge);
    };

    if (IS_TAURI) {
      state.myDevices.forEach(function (d) {
        if (!canShowInSidebar(d)) return;
        var row = buildSidebarRow({
          key: "device:" + d.id,
          dot: d.online ? "online" : "offline",
          icon: d.icon,
          name: d.name,
          onClick: function () {
            selectDevice(d.id, "p1");
          }
        });
        var nameNode = row.querySelector(".sidebar__name");
        if (nameNode && d.formattedId) {
          nameNode.title = d.name + " (" + d.formattedId + ")" + (d.isLocal ? " · 本机" : "");
        }
        row.addEventListener("contextmenu", function (e) {
          e.preventDefault();
          openDeviceContextMenu(e.clientX, e.clientY, d);
        });
        appendControlledBadge(row, d);
        sidebarDevices.appendChild(row);
      });
    } else {
      MOCK.devices.forEach(function (d) {
        var row = buildSidebarRow({
          key: "device:" + d.id,
          dot: d.online ? "online" : "offline",
          icon: d.icon,
          name: d.name,
          onClick: function () {
            selectDevice(d.id, "p1");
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
          go("p3", "all");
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
          go("p2", "assist");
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
          go("p3", "favorites");
        }
      })
    );

    syncSidebarSelection();
  }

  function syncSidebarSelection() {
    var rows = document.querySelectorAll(".sidebar__row");
    Array.prototype.forEach.call(rows, function (row) {
      var on = row.dataset.key === state.sidebarKey;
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
  var pages = {
    p1: $("#page-p1"),
    p2: $("#page-p2"),
    p3: $("#page-p3")
  };

  function go(route, sidebarKey) {
    if (route !== "p1") {
      p1ControllersExpanded = false;
    }
    state.route = route;
    if (sidebarKey) state.sidebarKey = sidebarKey;

    Object.keys(pages).forEach(function (key) {
      pages[key].classList.toggle("is-active", key === route);
    });

    if (route === "p1") renderP1();
    if (route === "p3") renderP3();
    renderTitlebar();
    syncSidebarSelection();

    $("#content").scrollTop = 0;
  }

  /* 侧栏是否收录该设备（P3 独有的本机/手机不在侧栏，选中态保持原样） */
  function inSidebar(id) {
    if (IS_TAURI) {
      for (var m = 0; m < state.myDevices.length; m++) {
        if (state.myDevices[m].id === id && canShowInSidebar(state.myDevices[m])) return true;
      }
      return false;
    }
    for (var i = 0; i < MOCK.devices.length; i++) {
      if (MOCK.devices[i].id === id) return true;
    }
    return false;
  }

  function selectDevice(id, route) {
    var target = findDevice(id);
    if (target && target.id === id && !canEnterDeviceControlPage(target)) {
      if (isRemoteControlDisabled(target)) {
        toast("设备「" + target.name + "」未开启允许远程控制，请先在设备端开启");
      }
      return;
    }
    if (state.deviceId !== id) {
      p1ControllersExpanded = false;
    }
    state.deviceId = id;
    /* 侧栏无该设备行时保留原选中项（避免主窗出现「无任何高亮」的破态） */
    var key = inSidebar(id) ? "device:" + id : state.sidebarKey;
    go(route || "p1", key);
  }

  /* ── P1 设备主页（§6 P1）───────────────────────────────────── */
  var p1Card = $("#p1Card");
  var p1Watermark = $("#p1Watermark");
  var p1Preview = $("#p1Preview");
  var p1PreviewName = $("#p1PreviewName");
  var p1PreviewHint = $("#p1PreviewHint");
  var p1Wallpaper = $("#p1Wallpaper");
  var p1BannerWrap = $("#p1BannerWrap");
  var p1SessionBanner = $("#p1SessionBanner");
  var p1BannerTag = $("#p1BannerTag");
  var p1BannerText = $("#p1BannerText");
  var p1BannerDisconnect = $("#p1BannerDisconnect");
  var p1BannerExpand = $("#p1BannerExpand");
  var p1ControllersPanel = $("#p1ControllersPanel");
  var p1ControllersExpanded = false;
  var p1ActiveOverlay = $("#p1ActiveOverlay");
  var p1FocusSession = $("#p1FocusSession");
  var p1WolBtn = $("#p1WolBtn");
  var wolInflightIds = {};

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

  function syncWolButtonsState() {
    if (p1WolBtn) {
      var cur = findDevice(state.deviceId);
      var curDid = cur && cur.deviceId ? String(cur.deviceId) : "";
      setWolButtonBusy(p1WolBtn, Boolean(curDid && wolInflightIds[curDid]));
    }
    var liveP3Btns = document.querySelectorAll(".p3__wol-btn[data-wol-device-id]");
    Array.prototype.forEach.call(liveP3Btns, function (btn) {
      var btnDid = btn.getAttribute("data-wol-device-id") || "";
      setWolButtonBusy(btn, Boolean(btnDid && wolInflightIds[btnDid]));
    });
  }

  function triggerDeviceWol(device) {
    if (!device || !device.deviceId) return;
    var did = String(device.deviceId);
    if (wolInflightIds[did]) return;
    if (!IS_TAURI || typeof Bridge.requestDeviceWol !== "function") {
      toast("浏览器预览模式，请在桌面端发送远程开机指令");
      return;
    }
    wolInflightIds[did] = true;
    syncWolButtonsState();
    Bridge.requestDeviceWol(did)
      .then(function (ack) {
        if (ack && ack.ok) {
          var method = String(ack.method || "").toLowerCase();
          if (method === "already_online") {
            toast("设备「" + device.name + "」当前已在线，无需唤醒");
            refreshMyDevices(true);
          } else if (method === "lan_peer") {
            toast("已通过同局域网在线设备向「" + device.name + "」发送远程开机魔术包");
          } else if (method === "server") {
            toast("已通过服务器向「" + device.name + "」发送远程开机魔术包");
          } else {
            toast(
              (ack.message && String(ack.message).trim()) ||
                "已向「" + device.name + "」发送远程开机指令"
            );
          }
          return;
        }
        var ackUiErr = ack && (ack.uiError || ack.ui_error);
        if (window.RCErrorDisplay && ackUiErr) {
          window.RCErrorDisplay.showToast(ackUiErr, { toastFn: toast });
        } else {
          var failMsg =
            (ack && ack.message && String(ack.message).trim()) ||
            "目标设备暂不支持或无法完成远程开机";
          toast("远程开机失败：" + failMsg);
        }
      })
      .catch(function (err) {
        if (window.RCErrorDisplay && window.RCErrorDisplay.extractUiError(err)) {
          window.RCErrorDisplay.showToast(err, { toastFn: toast });
        } else {
          toast("远程开机失败：" + String(err || "未知错误"));
        }
      })
      .then(function () {
        delete wolInflightIds[did];
        syncWolButtonsState();
      });
  }

  function stripDeviceIdSep(val) {
    return String(val || "").replace(/[\s-]+/g, "");
  }

  function applyDeviceSnapshots(raw) {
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
    state.deviceSnapshots = map;
    if (state.route === "p1") renderP1();
  }

  function findDeviceSnapshot(device) {
    if (!device || !state.deviceSnapshots) return null;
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
      if (k && state.deviceSnapshots[k]) return state.deviceSnapshots[k];
    }
    return null;
  }

  function hasActiveSessionForDevice(device) {
    if (!device || !state.activeSession || !state.activeSession.active) return false;
    var target = state.activeSession.target;
    var deviceKey = state.activeSession.deviceKey;
    var deviceName = state.activeSession.deviceName;
    if (target && device.addr && device.addr === target) return true;
    if (deviceKey && device.addr && device.addr === deviceKey) return true;
    var devId = device.deviceId || device.id;
    if (devId) {
      if (target && devId === target) return true;
      if (deviceKey && devId === deviceKey) return true;
      var strippedDev = stripDeviceIdSep(devId);
      if (strippedDev) {
        if (target && strippedDev === stripDeviceIdSep(target)) return true;
        if (deviceKey && strippedDev === stripDeviceIdSep(deviceKey)) return true;
      }
    }
    if (deviceName && device.name && device.name === deviceName) return true;
    return false;
  }

  function isDesktopControlled(device) {
    return hasActiveSessionForDevice(device) && Boolean(state.activeSession && state.activeSession.mediaActive);
  }

  var lastActiveWasDesktop = false;
  var lastFailureToastAt = 0;

  function markFailureToastShown() {
    lastFailureToastAt = Date.now();
  }

  function hasRecentFailureToast() {
    return lastFailureToastAt > 0 && Date.now() - lastFailureToastAt < 1500;
  }

  function applyActiveSessionState(raw) {
    var s = raw && typeof raw === "object" ? raw : {};
    var prev = state.activeSession;
    var nextActive = Boolean(s.active);
    var nextMediaActive = Boolean(s.mediaActive !== undefined ? s.mediaActive : s.media_active);
    if (nextActive) {
      lastActiveWasDesktop = nextMediaActive;
    } else if (prev && prev.active) {
      lastActiveWasDesktop = Boolean(prev.mediaActive);
    }
    state.activeSession = {
      active: nextActive,
      target: s.target ? String(s.target) : "",
      deviceKey: s.deviceKey
        ? String(s.deviceKey)
        : s.device_key
          ? String(s.device_key)
          : "",
      deviceName: s.deviceName
        ? String(s.deviceName)
        : s.device_name
          ? String(s.device_name)
          : "",
      watchOnly: Boolean(s.watchOnly !== undefined ? s.watchOnly : s.watch_only),
      connected: Boolean(s.connected),
      mediaActive: nextMediaActive,
      phase: s.phase ? String(s.phase) : "",
      connectionMode: s.connectionMode
        ? String(s.connectionMode)
        : s.connection_mode
          ? String(s.connection_mode)
          : "auto",
      transport: s.transport ? String(s.transport) : null,
      toolPermissions: normalizeToolPermissions(
        nextActive ? (s.toolPermissions || s.tool_permissions) : null
      )
    };
    paintSidebarRows();
    if (state.route === "p1") renderP1();
    syncP1ToolPermissions();
    renderP2SessionBar();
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

  function isActiveToolForbiddenForDevice(tool, device) {
    var active = state.activeSession;
    if (!active || !active.active) return false;
    var perms = active.toolPermissions;
    if (!perms) return false;
    var matchesDevice = !device || hasActiveSessionForDevice(device);
    if (!matchesDevice) return false;
    if (tool === "transfer") return perms.allowFileTransfer === false;
    if (tool === "terminal") return perms.allowTerminal === false;
    if (tool === "portmap") return perms.allowPortMap === false;
    return false;
  }

  function isActiveFileTransferForbiddenForDevice(device) {
    return isActiveToolForbiddenForDevice("transfer", device);
  }

  function syncP1ToolPermissions() {
    var device = findDevice(state.deviceId);
    var specs = [
      { tool: "transfer", titleOk: "文件传输", titleDenied: "被控端已禁止本次远程协助使用文件传输" },
      { tool: "terminal", titleOk: "远程终端", titleDenied: "远程终端仅限本人账号使用" },
      { tool: "portmap", titleOk: "端口映射", titleDenied: "端口映射仅限本人账号使用" }
    ];
    specs.forEach(function (spec) {
      var forbidden = isActiveToolForbiddenForDevice(spec.tool, device);
      var btns = document.querySelectorAll('.p1__tool[data-tool="' + spec.tool + '"]');
      Array.prototype.forEach.call(btns, function (btn) {
        btn.disabled = forbidden;
        btn.classList.toggle("is-disabled", forbidden);
        btn.setAttribute("aria-disabled", forbidden ? "true" : "false");
        btn.title = forbidden ? spec.titleDenied : spec.titleOk;
      });
    });
  }

  function focusSessionWindow() {
    if (IS_TAURI && typeof Bridge.focusSessionWindow === "function") {
      Bridge.focusSessionWindow().catch(function (err) {
        toast("显示远控窗口失败：" + err);
      });
      return;
    }
    if (IS_TAURI && typeof Bridge.openSessionWindow === "function") {
      Bridge.openSessionWindow(Boolean(state.activeSession && state.activeSession.watchOnly)).catch(function (err) {
        toast("显示远控窗口失败：" + err);
      });
      return;
    }
    toast("已切换至远控窗口");
  }

  function disconnectActiveSession() {
    if (IS_TAURI && typeof Bridge.sessionCommand === "function") {
      Bridge.sessionCommand({ type: "disconnect" })
        .then(function () {
          toast("已断开远程控制");
        })
        .catch(function (err) {
          toast("断开失败：" + err);
        });
      return;
    }
    applyActiveSessionState({ active: false });
    toast("已断开远程控制");
  }

  function getDeviceActiveControllers(device) {
    if (!device || !device.online) return [];
    return Array.isArray(device.activeControllers) ? device.activeControllers : [];
  }

  function getSidebarControllerCount(device) {
    if (!device || !device.online) return 0;
    var ctrls = getDeviceActiveControllers(device);
    if (ctrls.length > 0) return ctrls.length;
    return hasActiveSessionForDevice(device) ? 1 : 0;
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
    if (lower.indexOf("ios") !== -1 || lower.indexOf("iphone") !== -1 || lower.indexOf("ipad") !== -1) {
      return "iOS";
    }
    if (lower.indexOf("mac") !== -1 || lower.indexOf("darwin") !== -1 || lower.indexOf("apple") !== -1) {
      return "macOS";
    }
    if (lower.indexOf("linux") !== -1) return "Linux";
    return os ? String(os) : "未知系统";
  }

  function controllerOsSymbol(os) {
    var lower = String(os || "").toLowerCase();
    if (lower.indexOf("win") !== -1) return "i-os-windows";
    if (lower.indexOf("android") !== -1) return "i-os-android";
    if (lower.indexOf("ios") !== -1 || lower.indexOf("iphone") !== -1 || lower.indexOf("ipad") !== -1) {
      return "i-smartphone";
    }
    if (lower.indexOf("mac") !== -1 || lower.indexOf("darwin") !== -1 || lower.indexOf("apple") !== -1) {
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

  function forceDisconnectRemoteController(device, controllerDeviceId, sessionId, triggerBtn) {
    if (!device) return;
    if (!device.deviceId || typeof Bridge.forceDisconnectRemoteDevice !== "function") {
      if (hasActiveSessionForDevice(device)) {
        disconnectActiveSession();
      }
      return;
    }
    if (triggerBtn) triggerBtn.disabled = true;
    Bridge.forceDisconnectRemoteDevice(
      device.deviceId,
      controllerDeviceId || null,
      sessionId || null
    )
      .then(function () {
        toast(sessionId || controllerDeviceId ? "已发送断开该控制端指令" : "已发送断开所有远控指令");
        refreshMyDevices(true);
      })
      .catch(function (err) {
        toast("断开远控失败：" + err);
      })
      .then(function () {
        if (triggerBtn) triggerBtn.disabled = false;
      });
  }

  function renderP1ControllersPanel(device, controllers) {
    if (!p1ControllersPanel) return;
    p1ControllersPanel.textContent = "";
    if (!controllers || controllers.length === 0) {
      p1ControllersExpanded = false;
      p1ControllersPanel.hidden = true;
      if (p1BannerExpand) p1BannerExpand.setAttribute("aria-expanded", "false");
      return;
    }
    for (var i = 0; i < controllers.length; i += 1) {
      (function (ctrl) {
        var row = el("div", "p1__ctrl-item");

        var osWrap = el("span", "p1__ctrl-os");
        osWrap.appendChild(useIcon(controllerOsSymbol(ctrl.controllerOs).slice(2), 15));
        row.appendChild(osWrap);

        var info = el("div", "p1__ctrl-info");
        var nameRow = el("div", "p1__ctrl-name-row");
        var nameEl = el("span", "p1__ctrl-name", ctrl.controllerDeviceName);
        nameEl.title = ctrl.controllerDeviceName;
        nameRow.appendChild(nameEl);

        var rolePill = el(
          "span",
          ctrl.isOwner ? "p1__ctrl-pill" : "p1__ctrl-pill p1__ctrl-pill--guest",
          ctrl.isOwner ? "本账号" : "访客"
        );
        nameRow.appendChild(rolePill);
        info.appendChild(nameRow);

        var metaParts = [controllerOsLabel(ctrl.controllerOs), controllerModeLabel(ctrl.mode)];
        if (ctrl.controllerDeviceId) {
          metaParts.push(formatDeviceId(ctrl.controllerDeviceId));
        }
        info.appendChild(el("div", "p1__ctrl-meta", metaParts.join(" · ")));
        row.appendChild(info);

        var discBtn = el("button", "rc-btn rc-btn--secondary p1__ctrl-disconnect", "断开");
        discBtn.type = "button";
        discBtn.addEventListener("click", function (e) {
          e.stopPropagation();
          forceDisconnectRemoteController(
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
    p1ControllersPanel.hidden = !p1ControllersExpanded;
    if (p1BannerExpand) {
      p1BannerExpand.setAttribute("aria-expanded", p1ControllersExpanded ? "true" : "false");
    }
  }

  function renderP1Banner(device) {
    var controllers = device ? getDeviceActiveControllers(device) : [];
    var hasRemoteControllers = controllers.length > 0;
    var hasLocalSession = device ? hasActiveSessionForDevice(device) : false;
    var visible = Boolean(device && (hasRemoteControllers || hasLocalSession));

    if (!visible) {
      p1ControllersExpanded = false;
      if (p1BannerWrap) p1BannerWrap.hidden = true;
      if (p1SessionBanner) p1SessionBanner.hidden = true;
      if (p1BannerExpand) {
        p1BannerExpand.hidden = true;
        p1BannerExpand.setAttribute("aria-expanded", "false");
      }
      if (p1ControllersPanel) {
        p1ControllersPanel.hidden = true;
        p1ControllersPanel.textContent = "";
      }
      return;
    }

    if (p1BannerWrap) p1BannerWrap.hidden = false;
    if (p1SessionBanner) p1SessionBanner.hidden = false;

    if (hasRemoteControllers) {
      if (p1BannerTag) p1BannerTag.textContent = "被控中";
      if (p1BannerText) p1BannerText.textContent = formatControlledBannerText(controllers);
      if (p1BannerDisconnect) p1BannerDisconnect.textContent = "断开所有远控";
      if (p1BannerExpand) p1BannerExpand.hidden = false;
      renderP1ControllersPanel(device, controllers);
    } else {
      p1ControllersExpanded = false;
      if (p1BannerTag) p1BannerTag.textContent = "被控中";
      if (p1BannerText) p1BannerText.textContent = "本机正在控制此电脑";
      if (p1BannerDisconnect) p1BannerDisconnect.textContent = "断开远控";
      if (p1BannerExpand) {
        p1BannerExpand.hidden = true;
        p1BannerExpand.setAttribute("aria-expanded", "false");
      }
      if (p1ControllersPanel) {
        p1ControllersPanel.hidden = true;
        p1ControllersPanel.textContent = "";
      }
    }
  }

  function renderP1() {
    var device = findDevice(state.deviceId);
    if (!device) {
      p1Watermark.textContent = "RabbitControl";
      p1Card.setAttribute("aria-label", "暂无选中设备");
      p1Card.classList.remove("is-controlling");
      p1Card.classList.remove("is-wol-ready");
      renderP1Banner(null);
      if (p1ActiveOverlay) p1ActiveOverlay.hidden = true;
      if (p1WolBtn) p1WolBtn.hidden = true;
      if (p1PreviewName) p1PreviewName.textContent = "暂无绑定设备";
      if (p1PreviewHint) p1PreviewHint.textContent = "请在「远程协助」输入设备码，或在其他设备登录同一账号";
      if (p1Wallpaper) {
        p1Wallpaper.hidden = true;
        p1Wallpaper.removeAttribute("src");
      }
      if (p1Preview) {
        p1Preview.classList.remove("has-wallpaper");
        p1Preview.classList.add("p1__preview--empty");
        p1Preview.classList.add("p1__preview--offline");
      }
      return;
    }
    p1Watermark.textContent = device.name;

    var snap = findDeviceSnapshot(device);
    var wallpaperUrl =
      snap && snap.wallpaperDataUrl
        ? String(snap.wallpaperDataUrl)
        : device.snapshotUrl && String(device.snapshotUrl).length
          ? String(device.snapshotUrl)
          : "";
    var hasWallpaper = Boolean(wallpaperUrl);
    var offline = !device.online;

    if (p1PreviewName) p1PreviewName.textContent = device.name;
    if (p1Preview) {
      var iconUse = p1Preview.querySelector(".p1__preview-icon use");
      if (iconUse && device.icon) {
        var iconHref = "#i-" + device.icon;
        iconUse.setAttribute("href", iconHref);
        iconUse.setAttributeNS("http://www.w3.org/1999/xlink", "xlink:href", iconHref);
      }
      if (p1Wallpaper) {
        if (hasWallpaper) {
          p1Wallpaper.src = wallpaperUrl;
          p1Wallpaper.hidden = false;
        } else {
          p1Wallpaper.hidden = true;
          p1Wallpaper.removeAttribute("src");
        }
      }
      p1Preview.classList.toggle("has-wallpaper", hasWallpaper);
      p1Preview.classList.toggle("p1__preview--empty", !hasWallpaper);
      p1Preview.classList.toggle("p1__preview--offline", offline);
      if (!hasWallpaper && p1PreviewHint) {
        p1PreviewHint.textContent =
          snap && Number(snap.lastConnectedTs) > 0 ? "最近已连接" : "尚未连接过该设备";
      }
    }

    var hasSession = hasActiveSessionForDevice(device);
    var desktopControlled = isDesktopControlled(device);
    var canWol = Boolean(
      device.isMine && !device.isLocal && !device.online && device.wolCapable && !desktopControlled
    );
    p1Card.classList.toggle("is-controlling", desktopControlled);
    p1Card.classList.toggle("is-wol-ready", canWol);
    p1Card.setAttribute(
      "aria-label",
      (desktopControlled ? "显示远控窗口：" : canWol ? "远程开机：" : "进入桌面：") + device.name
    );
    renderP1Banner(device);
    if (p1ActiveOverlay) p1ActiveOverlay.hidden = !desktopControlled;
    if (p1WolBtn) {
      p1WolBtn.hidden = !canWol;
      setWolButtonBusy(p1WolBtn, Boolean(wolInflightIds[String(device.deviceId || "")]));
    }
    syncP1ToolPermissions();
  }

  function guardRemoteControlTarget(device, localMsg) {
    if (!device || canEnterDeviceControlPage(device)) return true;
    if (device.isLocal) {
      toast(localMsg || "当前为本机设备，请选择其他在线设备连接");
    } else if (isRemoteControlDisabled(device)) {
      toast(
        isMobileDevice(device)
          ? "设备「" + device.name + "」未开启允许被远控，请先在手机端开启"
          : "设备「" + device.name + "」未开启允许远程控制，请先在设备端开启"
      );
    }
    return false;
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

  function openTakeoverConfirmModal(opts) {
    var options = opts || {};
    var bodyWrap = el("div", "rc-takeover-modal__body");
    var iconCircle = el("div", "rc-takeover-modal__icon");
    iconCircle.setAttribute("aria-hidden", "true");
    iconCircle.appendChild(useIcon("exclamation", 24));
    bodyWrap.appendChild(iconCircle);
    bodyWrap.appendChild(el("h3", "rc-takeover-modal__title", "接管当前设备"));
    bodyWrap.appendChild(
      el(
        "p",
        "rc-takeover-modal__desc",
        "当前设备正在被控中，接管设备后可进行远控。"
      )
    );

    var actions = el("div", "rc-modal__actions rc-modal__actions--takeover");
    var cancelBtn = el(
      "button",
      "rc-btn rc-btn--secondary rc-takeover-modal__cancel",
      "取消"
    );
    cancelBtn.type = "button";
    var confirmBtn = el(
      "button",
      "rc-btn rc-btn--primary rc-takeover-modal__confirm",
      "接管设备"
    );
    confirmBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(confirmBtn);

    cancelBtn.addEventListener("click", function () {
      closeModal();
    });
    confirmBtn.addEventListener("click", function () {
      closeModal(true);
      if (typeof options.onConfirm === "function") {
        options.onConfirm();
      }
    });

    showModal({
      modalClass: "rc-modal--takeover",
      content: bodyWrap,
      actions: actions,
      focusEl: confirmBtn,
      onCancel: options.onCancel
    });
  }

  function shouldPromptTakeoverForDevice(device, extraOpts) {
    if (!device || (extraOpts && extraOpts.takeover)) return false;
    if (device.isLocal || !device.online) return false;
    if (hasActiveSessionForDevice(device)) return false;
    return getDeviceActiveControllers(device).length > 0;
  }

  function openSession(watchOnly, targetDevice, extraOpts) {
    var extra = extraOpts || {};
    var device = targetDevice || findDevice(state.deviceId);
    if (!guardRemoteControlTarget(device, "当前为本机设备，请选择其他在线设备连接")) {
      return;
    }
    if (!extra.headless && device && isDesktopControlled(device)) {
      focusSessionWindow();
      return;
    }
    if (IS_TAURI && shouldPromptTakeoverForDevice(device, extra)) {
      openTakeoverConfirmModal({
        onConfirm: function () {
          openSession(watchOnly, device, {
            headless: Boolean(extra.headless),
            openToolKind: extra.openToolKind,
            takeover: true
          });
        }
      });
      return;
    }
    if (IS_TAURI) {
      if (
        !extra.headless &&
        device &&
        hasActiveSessionForDevice(device) &&
        !(state.activeSession && state.activeSession.mediaActive)
      ) {
        var hotTarget =
          (device.isMine && device.deviceId) ||
          (device.isLan && device.addr) ||
          (state.activeSession && state.activeSession.target) ||
          device.deviceId ||
          device.addr ||
          "";
        if (hotTarget) {
          launchSessionWithTarget(
            hotTarget,
            Boolean(watchOnly),
            null,
            device.name || (state.activeSession && state.activeSession.deviceName) || null,
            false,
            Boolean(extra.takeover)
          );
          return;
        }
      }
      if (device && device.isMine) {
        if (device.isLocal) {
          toast("当前为本机设备，请选择其他在线设备连接");
          return;
        }
        if (!device.online) {
          toast("设备「" + device.name + "」当前离线");
          return;
        }
        connectToTarget(device.deviceId, {
          watchOnly: Boolean(watchOnly),
          promptPassword: false,
          displayName: device.name,
          headless: Boolean(extra.headless),
          openToolKind: extra.openToolKind,
          takeover: Boolean(extra.takeover)
        });
        return;
      }
      if (device && device.isLan && device.addr) {
        connectToTarget(device.addr, {
          watchOnly: Boolean(watchOnly),
          promptPassword: Boolean(device.requiresPassword && !hasActiveSessionForDevice(device)),
          displayName: device.name,
          headless: Boolean(extra.headless),
          openToolKind: extra.openToolKind,
          takeover: Boolean(extra.takeover)
        });
        return;
      }
      if (!extra.headless && !watchOnly && device && hasActiveSessionForDevice(device)) {
        focusSessionWindow();
        return;
      }
      toast("请先选择在线设备或在「远程协助」输入 9 位设备码连接");
      go("p2", "assist");
      return;
    }
    var params = [];
    params.push("device=" + encodeURIComponent((device && device.name) || ""));
    if (watchOnly) params.push("watch=1");
    window.open("session.html?" + params.join("&"), "rc-session", "width=1280,height=800");
  }

  function openTool(tool, targetDevice) {
    var device = targetDevice || findDevice(state.deviceId);
    if (!guardRemoteControlTarget(device, "当前为本机设备，请选择其他在线设备")) {
      return;
    }
    if (tool === "watch") return openSession(true, targetDevice);
    if (tool === "transfer" || tool === "terminal" || tool === "portmap") {
      if (!IS_TAURI) return openWindow(tool);
      var active = state.activeSession;
      if (active && active.active && (!device || hasActiveSessionForDevice(device))) {
        if (active.watchOnly) {
          toast("观看模式为只读，请切换完整控制模式后再使用工具");
          return;
        }
        if (tool === "transfer" && isActiveFileTransferForbiddenForDevice(device)) {
          toast("被控端已禁止本次远程协助使用文件传输");
          return;
        }
        if (tool === "terminal" && isActiveToolForbiddenForDevice("terminal", device)) {
          toast("远程终端仅限本人账号使用");
          return;
        }
        if (tool === "portmap" && isActiveToolForbiddenForDevice("portmap", device)) {
          toast("端口映射仅限本人账号使用");
          return;
        }
        return openWindow(tool);
      }
      if (!device) {
        toast("请先选择在线设备或在「远程协助」连接后再打开工具");
        go("p2", "assist");
        return;
      }
      if (device.isLocal) {
        toast("当前为本机设备，请选择其他在线设备");
        return;
      }
      if (!device.online) {
        toast("设备「" + device.name + "」当前离线");
        return;
      }
      if (shouldPromptTakeoverForDevice(device, null)) {
        openTakeoverConfirmModal({
          onConfirm: function () {
            openSession(false, device, {
              headless: true,
              takeover: true,
              openToolKind: tool
            });
          }
        });
        return;
      }
      openSession(false, device, { headless: true, openToolKind: tool });
      return;
    }
    toast("功能开发中");
  }

  function wireP1() {
    /* 预览卡整体可点击 → S1 会话（若当前正在远控此设备则直接聚焦远控窗） */
    p1Card.addEventListener("click", function () {
      openSession(false);
    });
    p1Card.addEventListener("keydown", function (e) {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        openSession(false);
      }
    });

    if (p1BannerDisconnect) {
      p1BannerDisconnect.addEventListener("click", function (e) {
        e.stopPropagation();
        var device = findDevice(state.deviceId);
        var controllers = getDeviceActiveControllers(device);
        if (controllers.length > 0 && device && device.deviceId) {
          forceDisconnectRemoteController(device, null, null, p1BannerDisconnect);
        } else {
          disconnectActiveSession();
        }
      });
    }

    if (p1BannerExpand) {
      p1BannerExpand.addEventListener("click", function (e) {
        e.stopPropagation();
        var device = findDevice(state.deviceId);
        var controllers = getDeviceActiveControllers(device);
        if (controllers.length === 0) return;
        p1ControllersExpanded = !p1ControllersExpanded;
        if (p1ControllersPanel) {
          p1ControllersPanel.hidden = !p1ControllersExpanded;
        }
        p1BannerExpand.setAttribute("aria-expanded", p1ControllersExpanded ? "true" : "false");
      });
    }

    document.addEventListener("pointerdown", function (e) {
      if (
        p1ControllersExpanded &&
        p1BannerWrap &&
        !p1BannerWrap.contains(e.target)
      ) {
        p1ControllersExpanded = false;
        if (p1ControllersPanel) p1ControllersPanel.hidden = true;
        if (p1BannerExpand) p1BannerExpand.setAttribute("aria-expanded", "false");
      }
    }, true);

    if (p1FocusSession) {
      p1FocusSession.addEventListener("click", function (e) {
        e.stopPropagation();
        focusSessionWindow();
      });
    }

    if (p1WolBtn) {
      p1WolBtn.addEventListener("click", function (e) {
        e.stopPropagation();
        var dev = findDevice(state.deviceId);
        if (dev) triggerDeviceWol(dev);
      });
      p1WolBtn.addEventListener("keydown", function (e) {
        if (e.key === "Enter" || e.key === " ") {
          e.stopPropagation();
        }
      });
    }

    /* 工具条：文件传输 → W2 / 观看模式 → S1 只读 / 终端 → W3 / 端口映射 → W4 */
    var tools = document.querySelectorAll(".p1__tool[data-tool]");
    Array.prototype.forEach.call(tools, function (btn) {
      btn.addEventListener("click", function () {
        openTool(btn.dataset.tool);
      });
    });
  }

  /* ── P2 远程协助（§6 P2）───────────────────────────────────── */
  var p2Allow = $("#p2Allow");
  var p2Body = $("#p2Body");
  var p2DeviceId = $("#p2DeviceId");
  var p2RefreshId = $("#p2RefreshId");
  var p2DeviceSub = $("#p2DeviceSub");
  var p2SessionBar = $("#p2SessionBar");
  var p2SessionText = $("#p2SessionText");
  var p2FocusSession = $("#p2FocusSession");
  var p2DisconnectSession = $("#p2DisconnectSession");
  var p2OpenTransfer = $("#p2OpenTransfer");
  var p2OpenTerminal = $("#p2OpenTerminal");
  var p2OpenPortmap = $("#p2OpenPortmap");
  var p2VerifyMode = $("#p2VerifyMode");
  var p2Code = $("#p2Code");
  var p2Eye = $("#p2Eye");
  var p2Copy = $("#p2Copy");
  var p2Refresh = $(".p2__refresh");
  var p2PeerInput = $("#p2PeerInput");
  var p2Connect = $("#p2Connect");
  var p2HistoryBtn = $("#p2HistoryBtn");
  var p2InputWrap = p2PeerInput.parentNode;
  var p2History = null;
  var refreshingDeviceId = false;

  /* ── 应用内轻量弹窗（Tauri 一体化：密码输入 / 验证码设置 / 连接审批）── */
  var activeModal = null;
  var activeApprovalGen = null;

  function closeModal(skipCancel) {
    if (!activeModal) return;
    var prev = activeModal;
    activeModal = null;
    activeApprovalGen = null;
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

  function showModal(opts) {
    closeModal();
    if (Overlay && typeof Overlay.closeAll === "function") Overlay.closeAll();
    closeHistory();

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
    if (dismissible) {
      backdrop.addEventListener("click", function (e) {
        if (e.target === backdrop) {
          closeModal();
        }
      });
    }

    var onKeyDown = function (e) {
      if (e.key === "Escape" && dismissible) {
        e.preventDefault();
        e.stopPropagation();
        closeModal();
      }
    };
    document.addEventListener("keydown", onKeyDown, true);

    document.body.appendChild(backdrop);
    activeModal = {
      backdrop: backdrop,
      onKeyDown: onKeyDown,
      onCancel: typeof opts.onCancel === "function" ? opts.onCancel : null
    };
    activeApprovalGen = opts.approvalGeneration != null ? opts.approvalGeneration : null;

    if (opts.focusEl && typeof opts.focusEl.focus === "function") {
      opts.focusEl.focus();
    }
  }

  function parseDeviceIdInput(raw) {
    var digits = String(raw || "").trim().replace(/[\s-]+/g, "");
    if (!/^[1-9]\d{8}$/.test(digits)) {
      return null;
    }
    return digits;
  }

  function findMyDeviceById(deviceId) {
    if (!deviceId || !Array.isArray(state.myDevices)) return null;
    var norm = String(deviceId).replace(/[\s-]+/g, "");
    for (var i = 0; i < state.myDevices.length; i++) {
      var d = state.myDevices[i];
      var did = d && (d.deviceId || d.id);
      if (did && String(did).replace(/[\s-]+/g, "") === norm) {
        return d;
      }
    }
    return null;
  }

  function formatDeviceId(raw) {
    var digits = String(raw || "").replace(/[\s-]+/g, "");
    if (/^\d{9}$/.test(digits)) {
      return digits.slice(0, 3) + " " + digits.slice(3, 6) + " " + digits.slice(6, 9);
    }
    return String(raw || "");
  }

  function getConnectedDeviceCode() {
    var srv = state.serverStatus;
    if (srv && srv.state === "connected") {
      if (srv.deviceIdFormatted) return String(srv.deviceIdFormatted);
      if (srv.deviceId) return formatDeviceId(srv.deviceId);
    }
    return null;
  }

  function getCachedDeviceCode() {
    var srv = state.serverStatus;
    if (srv) {
      if (srv.deviceIdFormatted) return String(srv.deviceIdFormatted);
      if (srv.deviceId) return formatDeviceId(srv.deviceId);
    }
    return state.lastDeviceCode || null;
  }

  function renderP2DeviceId() {
    if (!p2DeviceId || !IS_TAURI) return;
    var srv = state.serverStatus;
    var srvState = srv && srv.state ? String(srv.state) : "disabled";
    var connectedCode = getConnectedDeviceCode();
    var cachedCode = getCachedDeviceCode();

    if (srvState === "connected" && connectedCode) {
      p2DeviceId.textContent = connectedCode;
      p2DeviceId.classList.remove("p2__bigid--muted", "p2__bigid--addr");
      p2DeviceId.title = connectedCode;
    } else if (srvState === "connecting") {
      if (cachedCode) {
        p2DeviceId.textContent = cachedCode;
        p2DeviceId.classList.remove("p2__bigid--muted", "p2__bigid--addr");
        p2DeviceId.title = cachedCode + "（连接服务器中…）";
      } else {
        p2DeviceId.textContent = "连接服务器中…";
        p2DeviceId.classList.add("p2__bigid--muted");
        p2DeviceId.classList.remove("p2__bigid--addr");
        p2DeviceId.title = "正在连接服务器";
      }
    } else {
      p2DeviceId.textContent = "未连接服务器";
      p2DeviceId.classList.add("p2__bigid--muted");
      p2DeviceId.classList.remove("p2__bigid--addr");
      p2DeviceId.title =
        srv && srv.errorMessage ? "服务器连接失败：" + srv.errorMessage : "尚未连接服务器";
    }

    if (!p2DeviceSub) return;
    p2DeviceSub.textContent = "";
    var hasSub = false;

    if (srvState !== "connected" && srvState !== "connecting") {
      var cfgRow = el("div", "p2__id-sub-row");
      cfgRow.appendChild(el("span", null, "配置服务器以获取设备 ID"));
      var cfgBtn = el("button", "p2__id-sub-link", "去配置");
      cfgBtn.type = "button";
      cfgBtn.addEventListener("click", function () {
        openWindow("settings");
      });
      cfgRow.appendChild(cfgBtn);
      p2DeviceSub.appendChild(cfgRow);
      hasSub = true;
    } else if (srvState === "connecting" && cachedCode) {
      p2DeviceSub.appendChild(el("div", "p2__id-sub-row", "正在连接服务器…"));
      hasSub = true;
    }

    var lanAddr =
      state.hostStatus && state.hostStatus.enabled && state.hostStatus.displayAddr
        ? String(state.hostStatus.displayAddr)
        : "";
    if (lanAddr) {
      var lanRow = el("div", "p2__id-sub-row");
      lanRow.appendChild(el("span", "p2__id-sub-lan", "局域网：" + lanAddr));
      p2DeviceSub.appendChild(lanRow);
      hasSub = true;
    }

    p2DeviceSub.hidden = !hasSub;
  }

  var lastServerRev = -1;
  var sessionLaunching = false;

  function applyServerStatus(snap) {
    if (!snap) return;
    if (typeof snap.revision === "number" && snap.revision > 0 && snap.revision < lastServerRev) {
      return;
    }
    if (typeof snap.revision === "number" && snap.revision > lastServerRev) {
      lastServerRev = snap.revision;
    }
    var prevState = state.serverStatus && state.serverStatus.state;
    var prevDeviceId = state.serverStatus && state.serverStatus.deviceId;
    var code = snap.deviceIdFormatted
      ? String(snap.deviceIdFormatted)
      : snap.deviceId
        ? formatDeviceId(snap.deviceId)
        : null;
    if (code) state.lastDeviceCode = code;
    state.serverStatus = snap;
    renderP2DeviceId();
    if (
      snap.state === "connected" &&
      (prevState !== "connected" || (snap.deviceId && snap.deviceId !== prevDeviceId))
    ) {
      refreshMyDevices();
    }
  }

  var sessionLaunchSeq = 0;

  function launchSessionWithTarget(
    addr,
    watchOnly,
    password,
    deviceName,
    headless,
    takeover,
    extraMeta
  ) {
    sessionLaunchSeq += 1;
    var myLaunchSeq = sessionLaunchSeq;
    var cfg = {
      target: addr,
      watchOnly: Boolean(watchOnly),
      password: password && password.length > 0 ? password : null,
      deviceName: deviceName || null,
      headless: Boolean(headless),
      takeover: Boolean(takeover)
    };
    var isDeviceCode = Boolean(parseDeviceIdInput(addr));
    var isHotUpgrade = Boolean(
      !headless &&
        state.activeSession &&
        state.activeSession.active &&
        state.activeSession.connected &&
        !state.activeSession.mediaActive &&
        hasActiveSessionForDevice({ deviceId: addr, addr: addr, name: deviceName })
    );
    lastActiveWasDesktop = !cfg.headless;
    lastFailureToastAt = 0;
    sessionLaunching = true;
    updateConnectState();
    if (isDeviceCode && !headless && !isHotUpgrade) {
      toast("正在连接目标设备…");
    }
    return Bridge.openSession(cfg)
      .then(function () {
        if (myLaunchSeq === sessionLaunchSeq && extraMeta && extraMeta.openToolKind) {
          openWindow(extraMeta.openToolKind);
        }
      })
      .catch(function (err) {
        if (state.activeSession && state.activeSession.active) {
          lastActiveWasDesktop = Boolean(state.activeSession.mediaActive);
        }
        if (!cfg.takeover && isTargetInSessionError(err)) {
          markFailureToastShown();
          openTakeoverConfirmModal({
            onConfirm: function () {
              launchSessionWithTarget(
                addr,
                watchOnly,
                password,
                deviceName,
                headless,
                true,
                extraMeta
              );
            }
          });
          return;
        }
        if (!hasRecentFailureToast()) {
          markFailureToastShown();
          toast("发起连接失败：" + err);
        }
      })
      .then(function () {
        sessionLaunching = false;
        updateConnectState();
      });
  }

  function promptAndLaunchSession(target, displayTarget, targetKindLabel, options) {
    if (options.promptPassword === false) {
      return launchSessionWithTarget(
        target,
        options.watchOnly,
        null,
        options.displayName,
        options.headless,
        options.takeover,
        options.openToolKind ? { openToolKind: options.openToolKind } : null
      );
    }
    var field = createPasswordField({
      placeholder: options.placeholder || "请输入对方验证码（无密码可留空）",
      ariaLabel: "对方验证码"
    });
    var input = field.input;

    var actions = el("div", "rc-modal__actions");
    var cancelBtn = el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var okBtn = el("button", "rc-btn rc-btn--primary", options.watchOnly ? "观看连接" : "连接");
    okBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(okBtn);

    var submit = function () {
      var pw = input.value.trim();
      closeModal(true);
      launchSessionWithTarget(
        target,
        options.watchOnly,
        pw,
        options.displayName,
        options.headless,
        options.takeover,
        options.openToolKind ? { openToolKind: options.openToolKind } : null
      );
    };

    cancelBtn.addEventListener("click", function () {
      closeModal();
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
    showModal({
      title: title,
      content: field.wrap,
      actions: actions,
      focusEl: input
    });
  }

  function connectToTarget(rawTarget, opts) {
    var options = opts || {};
    var trimmed = String(rawTarget || "").trim();
    if (!trimmed) {
      toast("请输入 9 位设备码或 IP:端口");
      return;
    }
    var deviceId = parseDeviceIdInput(trimmed);
    if (deviceId) {
      var ownDev = findMyDeviceById(deviceId);
      var targetProbe = ownDev || {
        deviceId: deviceId,
        id: deviceId,
        name: options.displayName || ""
      };
      if (
        !options.headless &&
        hasActiveSessionForDevice(targetProbe) &&
        !(state.activeSession && state.activeSession.mediaActive)
      ) {
        if (ownDev && !ownDev.allowRemoteControl) {
          toast("设备「" + ownDev.name + "」未开启允许远程控制，请先在设备端开启");
          return;
        }
        launchSessionWithTarget(
          deviceId,
          Boolean(options.watchOnly),
          null,
          options.displayName ||
            (ownDev && ownDev.name) ||
            (state.activeSession && state.activeSession.deviceName) ||
            null,
          false
        );
        return;
      }
      if (!state.serverStatus || state.serverStatus.state !== "connected") {
        toast("请先在「设置 → 网络」配置并连接服务器");
        return;
      }
      if (ownDev) {
        if (ownDev.isLocal) {
          toast("当前为本机设备，请选择其他在线设备连接");
          return;
        }
        if (!ownDev.allowRemoteControl) {
          toast("设备「" + ownDev.name + "」未开启允许远程控制，请先在设备端开启");
          return;
        }
        if (shouldPromptTakeoverForDevice(ownDev, options)) {
          openTakeoverConfirmModal({
            onConfirm: function () {
              connectToTarget(rawTarget, {
                watchOnly: options.watchOnly,
                promptPassword: false,
                displayName: options.displayName || ownDev.name,
                headless: Boolean(options.headless),
                openToolKind: options.openToolKind,
                takeover: true
              });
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
          takeover: Boolean(options.takeover)
        };
      }
      promptAndLaunchSession(deviceId, formatDeviceId(deviceId), "目标设备码", options);
      return;
    }
    Bridge.parseConnectTarget(trimmed)
      .then(function (addr) {
        if (
          !options.headless &&
          hasActiveSessionForDevice({
            addr: addr,
            deviceId: addr,
            name: options.displayName || ""
          }) &&
          !(state.activeSession && state.activeSession.mediaActive)
        ) {
          launchSessionWithTarget(
            addr,
            Boolean(options.watchOnly),
            null,
            options.displayName ||
              (state.activeSession && state.activeSession.deviceName) ||
              null,
            false
          );
          return;
        }
        promptAndLaunchSession(addr, addr, "目标地址", options);
      })
      .catch(function (err) {
        var msg = String(err || "");
        if (!msg || msg.indexOf("暂仅支持 IP:端口直连") !== -1) {
          msg = "请输入 9 位设备码（如 604 928 235）或 IP:端口（如 192.168.1.20:9901）";
        }
        toast(msg);
      });
  }

  function openCodeSettingsModal(opts) {
    var options = opts || {};
    var curPw = (state.hostStatus && state.hostStatus.customPassword && state.hostStatus.password) || "";
    var field = createPasswordField({
      value: curPw,
      placeholder: "输入自定义验证码（留空则关闭密码）",
      ariaLabel: "自定义验证码"
    });
    var input = field.input;

    var actions = el("div", "rc-modal__actions rc-modal__actions--split");
    var regenBtn = el("button", "rc-btn rc-btn--secondary", "刷新临时验证码");
    regenBtn.type = "button";

    var right = el("div", "rc-modal__actions-right");
    var cancelBtn = el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var saveBtn = el("button", "rc-btn rc-btn--primary", "保存自定义");
    saveBtn.type = "button";
    right.appendChild(cancelBtn);
    right.appendChild(saveBtn);

    actions.appendChild(regenBtn);
    actions.appendChild(right);

    var handleCancel = function () {
      closeModal();
      if (typeof options.onCancel === "function") options.onCancel();
    };

    regenBtn.addEventListener("click", function () {
      closeModal();
      Bridge.setHostPassword(null, true)
        .then(function (snap) {
          applyHostStatus(snap);
          toast("已生成新的临时验证码");
        })
        .catch(function (err) {
          toast("刷新验证码失败：" + err);
        });
    });

    var saveCustom = function () {
      var val = input.value.trim();
      closeModal();
      Bridge.setHostPassword(val.length > 0 ? val : null, false)
        .then(function (snap) {
          applyHostStatus(snap);
          toast(val.length > 0 ? "已保存自定义验证码" : "已关闭密码（仅机主审批）");
        })
        .catch(function (err) {
          toast("保存验证码失败：" + err);
        });
    };

    cancelBtn.addEventListener("click", handleCancel);
    saveBtn.addEventListener("click", saveCustom);
    input.addEventListener("keydown", function (e) {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter") {
        e.preventDefault();
        saveCustom();
      }
    });

    showModal({
      title: "验证码设置",
      desc: "可重新生成 8 位临时验证码，或设置固定自定义验证码。",
      content: field.wrap,
      actions: actions,
      focusEl: input,
      onCancel: options.onCancel
    });
  }

  function openApprovalModal(prompt) {
    if (!prompt || prompt.generation == null) return;
    if (activeApprovalGen === prompt.generation) return;

    var meta = el("div", "rc-modal__meta");
    var rows = [
      ["来源地址", prompt.remote_addr || "未知"],
      [
        "请求规格",
        (prompt.requested_res || "--") +
          (prompt.requested_fps ? " @ " + prompt.requested_fps + " fps" : "")
      ],
      ["密码校验", prompt.password_verified ? "已通过" : "未启用密码"]
    ];
    rows.forEach(function (pair) {
      var r = el("div", "rc-modal__meta-row");
      r.appendChild(el("span", "rc-modal__meta-label", pair[0]));
      r.appendChild(el("span", "rc-modal__meta-val", pair[1]));
      meta.appendChild(r);
    });

    var actions = el("div", "rc-modal__actions");
    var rejectBtn = el("button", "rc-btn rc-btn--secondary", "拒绝");
    rejectBtn.type = "button";
    var acceptBtn = el("button", "rc-btn rc-btn--primary", "接受");
    acceptBtn.type = "button";
    actions.appendChild(rejectBtn);
    actions.appendChild(acceptBtn);

    var gen = prompt.generation;
    var respond = function (accepted) {
      closeModal();
      Bridge.respondApproval(gen, accepted)
        .then(function () {
          toast(accepted ? "已同意远程控制请求" : "已拒绝远程控制请求");
        })
        .catch(function (err) {
          toast("审批提交失败：" + err);
        });
    };

    rejectBtn.addEventListener("click", function () {
      respond(false);
    });
    acceptBtn.addEventListener("click", function () {
      respond(true);
    });

    showModal({
      title: "收到远程控制请求",
      desc: "是否允许对方控制本机屏幕与输入？",
      content: meta,
      actions: actions,
      dismissible: false,
      approvalGeneration: gen,
      focusEl: acceptBtn
    });
  }

  function enableHostService() {
    if (p2Allow) p2Allow.disabled = true;
    return Bridge.setHostEnabled(true)
      .then(function (snap) {
        applyHostStatus(snap);
        toast(snap && snap.enabled ? "已开启本机被控服务" : "已关闭本机被控服务");
      })
      .catch(function (err) {
        if (p2Allow) p2Allow.checked = false;
        state.allowAssist = false;
        renderP2Body();
        toast("开启被控服务失败：" + err);
      })
      .then(function () {
        if (p2Allow) p2Allow.disabled = false;
      });
  }

  var permModalOpen = false;
  var startupPermCheckedThisLaunch = false;

  function openPermissionModal(initialPerms, opts) {
    if (permModalOpen) return;
    permModalOpen = true;
    var modalOpts = opts || {};
    var enableHostOnReady = modalOpts.enableHostOnReady !== false;
    var isStartup = Boolean(modalOpts.startup);
    var closed = false;
    var body = el("div", "rc-perm-body");
    var listEl = el("div", "rc-perm-list");
    var hintEl = el("p", "rc-perm-hint");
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
        var row = el("div", "rc-perm-row");
        var info = el("div", "rc-perm-row__info");
        info.appendChild(el("span", "rc-perm-row__name", item.name));

        var pillCls = item.granted
          ? "rc-perm-pill rc-perm-pill--ok"
          : item.required
            ? "rc-perm-pill rc-perm-pill--missing"
            : "rc-perm-pill rc-perm-pill--optional";
        info.appendChild(el("span", pillCls, item.granted ? "已授权" : "未授权"));
        row.appendChild(info);

        if (!item.granted) {
          var rowActions = el("div", "rc-perm-row__actions");
          if (item.canRequest) {
            var reqBtn = el("button", "rc-btn rc-btn--secondary rc-perm-btn", "请求授权");
            reqBtn.type = "button";
            reqBtn.addEventListener("click", function () {
              reqBtn.disabled = true;
              Bridge.requestScreenRecordingPermission()
                .then(function () {
                  if (closed) return null;
                  return Bridge.checkPermissions();
                })
                .then(function (latest) {
                  if (closed || !latest) return;
                  renderPermContent(latest);
                })
                .catch(function (err) {
                  toast("请求屏幕录制授权失败：" + err);
                })
                .then(function () {
                  reqBtn.disabled = false;
                });
            });
            rowActions.appendChild(reqBtn);
          }

          var openBtn = el("button", "rc-btn rc-btn--secondary rc-perm-btn", "系统设置");
          openBtn.type = "button";
          openBtn.addEventListener("click", function () {
            Bridge.openPermissionSettings(item.kind).catch(function (err) {
              toast("打开系统设置失败：" + err);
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

    var actions = el("div", "rc-modal__actions");
    var cancelBtn = el(
      "button",
      "rc-btn rc-btn--secondary",
      isStartup ? "跳过，先使用控制端" : "取消"
    );
    cancelBtn.type = "button";
    var recheckBtn = el(
      "button",
      "rc-btn rc-btn--primary",
      enableHostOnReady ? "重新检测并开启" : "重新检测"
    );
    recheckBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(recheckBtn);

    cancelBtn.addEventListener("click", function () {
      closeModal();
    });

    recheckBtn.addEventListener("click", function () {
      if (recheckBtn.disabled) return;
      recheckBtn.disabled = true;
      recheckBtn.textContent = "检测中…";
      Bridge.checkPermissions()
        .then(function (latest) {
          if (closed) return;
          if (!latest || !latest.platformSupported || latest.hostReady) {
            closed = true;
            permModalOpen = false;
            closeModal(true);
            if (enableHostOnReady) {
              enableHostService();
            } else {
              checkAndRenderPermBanner();
              toast("系统权限已就绪");
            }
            return;
          }
          renderPermContent(latest);
          recheckBtn.disabled = false;
          recheckBtn.textContent = enableHostOnReady ? "重新检测并开启" : "重新检测";
          toast("仍有必需权限未授权，请完成授权后再试");
        })
        .catch(function (err) {
          if (closed) return;
          recheckBtn.disabled = false;
          recheckBtn.textContent = enableHostOnReady ? "重新检测并开启" : "重新检测";
          toast("检测系统权限失败：" + err);
        });
    });

    showModal({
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
        permModalOpen = false;
      }
    });
  }

  function runStartupPermissionCheckOnce() {
    if (!IS_TAURI) return;
    if (typeof Bridge.checkPermissions !== "function") return;
    var consumePromise =
      typeof Bridge.consumeTrayPermCheck === "function"
        ? Bridge.consumeTrayPermCheck().catch(function () {
            return false;
          })
        : Promise.resolve(false);
    consumePromise
      .then(function (fromTray) {
        if (fromTray) {
          startupPermCheckedThisLaunch = true;
          return Bridge.checkPermissions().then(function (perms) {
            if (!perms || !perms.platformSupported || perms.allGranted) {
              toast("macOS 系统权限已全部授权");
              checkAndRenderPermBanner();
              return;
            }
            openPermissionModal(perms, { enableHostOnReady: false, startup: false });
          });
        }
        if (startupPermCheckedThisLaunch) return null;
        startupPermCheckedThisLaunch = true;
        return Bridge.checkPermissions().then(function (perms) {
          if (!perms || !perms.platformSupported || perms.hostReady) return;
          openPermissionModal(perms, { enableHostOnReady: false, startup: true });
        });
      })
      .catch(function () {});
  }

  function applyHostStatus(snap) {
    if (!snap) return;
    state.hostStatus = snap;
    state.allowAssist = Boolean(snap.enabled);
    if (p2Allow) p2Allow.checked = state.allowAssist;

    renderP2DeviceId();

    if (p2VerifyMode) {
      var idx = snap.customPassword ? 1 : 0;
      p2VerifyMode.selectedIndex = idx;
      state.verifyMode = idx;
    }

    if (p2Refresh) {
      p2Refresh.textContent = "";
      if (snap.connectedPeer) {
        var wrap = el("span", "p2__refresh-row");
        wrap.appendChild(document.createTextNode("已连接：" + snap.connectedPeer));
        var discBtn = el("button", "rc-btn rc-btn--secondary p2__disconnect-btn", "断开");
        discBtn.type = "button";
        discBtn.addEventListener("click", function () {
          Bridge.disconnectHostClient()
            .then(function () {
              toast("已断开当前控制端");
            })
            .catch(function (err) {
              toast("断开失败：" + err);
            });
        });
        wrap.appendChild(discBtn);
        p2Refresh.appendChild(wrap);
      } else if (snap.customPassword) {
        p2Refresh.textContent = snap.password ? "已启用自定义验证码" : "当前未设置密码（仅机主审批）";
      } else {
        p2Refresh.textContent = "每次远控结束刷新";
      }
    }

    renderP2Body();
    renderP2Code();

    if (snap.pendingApproval) {
      openApprovalModal(snap.pendingApproval);
    } else if (activeApprovalGen != null) {
      closeModal();
    }
  }

  function refreshHostStatus() {
    if (!IS_TAURI || typeof Bridge.getHostStatus !== "function") {
      return Promise.resolve();
    }
    return Bridge.getHostStatus()
      .then(applyHostStatus)
      .catch(function () {});
  }

  function handleHostUpdate(ev) {
    if (!ev || !ev.kind) return;
    if (ev.kind === "approval_requested") {
      openApprovalModal(ev);
      return;
    }
    if (ev.kind === "approval_cancelled") {
      if (activeApprovalGen === ev.generation) {
        closeModal();
        toast("连接审批已取消或超时");
      }
      return;
    }
    if (ev.kind === "client_connected") {
      if (activeApprovalGen != null) closeModal();
      toast("控制端已连接" + (ev.remote_addr ? "：" + ev.remote_addr : ""));
      refreshHostStatus();
      return;
    }
    if (ev.kind === "owner_connected") {
      if (activeApprovalGen != null) closeModal();
      toast("我的设备（" + (ev.caller_device_id || "--") + "）已通过免密自控接入");
      refreshHostStatus();
      return;
    }
    if (ev.kind === "client_disconnected") {
      toast("控制端已断开" + (ev.reason ? "：" + ev.reason : ""));
      refreshHostStatus();
      return;
    }
    if (ev.kind === "password_rotated") {
      if (state.hostStatus && typeof ev.password === "string") {
        state.hostStatus.password = ev.password;
        renderP2Code();
      }
      refreshHostStatus();
      return;
    }
    if (ev.kind === "listening" || ev.kind === "stopped") {
      refreshHostStatus();
      return;
    }
    if (ev.kind === "error") {
      var hostUiErr = ev.ui_error || ev.uiError || null;
      if (window.RCErrorDisplay && hostUiErr) {
        window.RCErrorDisplay.present(hostUiErr, {
          toastFn: toast,
          onAction: function (action) {
            if (action === "open_permissions" && typeof Bridge.checkPermissions === "function") {
              Bridge.checkPermissions()
                .then(function (perms) {
                  if (perms && perms.platformSupported) {
                    openPermissionModal(perms, { enableHostOnReady: false, startup: false });
                  }
                })
                .catch(function () {});
            } else if (action === "open_settings") {
              openWindow("settings");
            }
          }
        });
      } else {
        toast("被控端错误：" + (ev.message || "未知错误"));
      }
    }
  }

  function applyMyDevices(list) {
    var rawList = Array.isArray(list) ? list : [];
    state.myDevices = sortMyDevices(rawList.map(normalizeMyDevice));
    if (IS_TAURI) {
      var curExists = state.myDevices.some(function (d) {
        return d.id === state.deviceId && canShowInSidebar(d);
      });
      if (!curExists) {
        var preferred = findPreferredSidebarDevice();
        if (preferred) {
          state.deviceId = preferred.id;
          if (state.route === "p1") {
            go("p1", "device:" + preferred.id);
          }
        } else {
          state.deviceId = null;
          if (state.route === "p1") {
            go("p3", "all");
          }
        }
      }
    }
    paintSidebarRows();
    if (state.route === "p3") renderP3();
    if (state.route === "p1") {
      renderP1();
      renderTitlebar();
    }
    if (activeMainRemoteUpdate) {
      var tracked = findMyDeviceById(activeMainRemoteUpdate.deviceId);
      if (tracked) {
        notifyMainRemoteUpdateDeviceStatus(tracked);
      }
    }
  }

  function applyDeviceStatusChanged(ev) {
    if (!ev || typeof ev !== "object") return;
    var did = String(ev.device_id || ev.deviceId || "").replace(/\s+/g, "");
    if (!did) return;
    var found = false;
    var updatedDevice = null;
    var prevAllowRc = true;
    for (var i = 0; i < state.myDevices.length; i++) {
      var d = state.myDevices[i];
      if (d.id === did) {
        prevAllowRc = Boolean(d.allowRemoteControl);
        if (typeof ev.online === "boolean") {
          d.online = ev.online;
          if (!ev.online) {
            d.inSession = false;
            d.activeControllers = [];
          } else if (Array.isArray(d.activeControllers) && d.activeControllers.length > 0) {
            d.inSession = true;
          }
        }
        if (typeof ev.hostname === "string" && ev.hostname) d.hostname = ev.hostname;
        if (typeof ev.alias === "string") d.alias = ev.alias;
        if (typeof ev.os === "string" && ev.os) {
          d.os = ev.os;
          d.icon = iconForOs(ev.os);
          d.group = groupForOs(ev.os);
        }
        var evAppVer =
          typeof ev.app_version === "string"
            ? ev.app_version
            : typeof ev.appVersion === "string"
              ? ev.appVersion
              : "";
        if (evAppVer) d.appVersion = evAppVer;
        if (typeof ev.arch === "string" && ev.arch) d.arch = ev.arch;
        var evCpu = typeof ev.cpu_model === "string" ? ev.cpu_model : typeof ev.cpuModel === "string" ? ev.cpuModel : "";
        if (evCpu.trim()) d.cpuModel = evCpu.trim();
        var evMac = typeof ev.mac_address === "string" ? ev.mac_address : typeof ev.macAddress === "string" ? ev.macAddress : "";
        if (evMac.trim()) d.macAddress = evMac.trim();
        var evMem = ev.total_memory_mb != null ? ev.total_memory_mb : ev.totalMemoryMb;
        if (Number(evMem) > 0) d.totalMemoryMb = Number(evMem);
        var evOsVer = typeof ev.os_version === "string" ? ev.os_version : typeof ev.osVersion === "string" ? ev.osVersion : "";
        if (evOsVer.trim()) d.osVersion = evOsVer.trim();
        var evGpu = typeof ev.gpu_model === "string" ? ev.gpu_model : typeof ev.gpuModel === "string" ? ev.gpuModel : "";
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
        d.name = d.alias.trim() || d.hostname.trim() || d.formattedId || did;
        notifyMainRemoteUpdateDeviceStatus(d);
        updatedDevice = d;
        found = true;
        break;
      }
    }
    if (!found) {
      refreshMyDevices(true);
      return;
    }
    sortMyDevices(state.myDevices);
    if (
      updatedDevice &&
      state.deviceId === updatedDevice.id &&
      !canEnterDeviceControlPage(updatedDevice)
    ) {
      var nextPreferred = findPreferredSidebarDevice();
      var disabledNow = !updatedDevice.isLocal && !updatedDevice.allowRemoteControl;
      if (state.route === "p1") {
        paintSidebarRows();
        if (nextPreferred) {
          selectDevice(nextPreferred.id, "p1");
        } else {
          state.deviceId = null;
          go("p3", "all");
        }
        if (disabledNow) {
          toast("设备「" + updatedDevice.name + "」已关闭允许远程控制");
        }
        return;
      }
      state.deviceId = nextPreferred ? nextPreferred.id : null;
      if (disabledNow && prevAllowRc) {
        toast("设备「" + updatedDevice.name + "」已关闭允许远程控制");
      }
    }
    paintSidebarRows();
    if (state.route === "p3") renderP3();
    if (state.route === "p1") {
      renderP1();
      renderTitlebar();
    }
  }

  function applyDeviceWolChanged(ev) {
    if (!ev || typeof ev !== "object") return;
    var did = String(ev.device_id || ev.deviceId || "").replace(/\s+/g, "");
    if (!did) return;
    var changed = false;
    var onlineChanged = false;
    for (var i = 0; i < state.myDevices.length; i++) {
      var d = state.myDevices[i];
      if (d.id === did) {
        if (typeof ev.wolCapable === "boolean" && d.wolCapable !== ev.wolCapable) {
          d.wolCapable = ev.wolCapable;
          changed = true;
        } else if (typeof ev.wol_capable === "boolean" && d.wolCapable !== ev.wol_capable) {
          d.wolCapable = ev.wol_capable;
          changed = true;
        }
        if (typeof ev.online === "boolean" && d.online !== ev.online) {
          d.online = ev.online;
          if (!ev.online) {
            d.inSession = false;
            d.activeControllers = [];
          } else if (Array.isArray(d.activeControllers) && d.activeControllers.length > 0) {
            d.inSession = true;
          }
          changed = true;
          onlineChanged = true;
        }
        break;
      }
    }
    if (!changed) return;
    if (onlineChanged) {
      sortMyDevices(state.myDevices);
      paintSidebarRows();
    }
    if (state.route === "p3") renderP3();
    if (state.route === "p1") {
      renderP1();
      renderTitlebar();
    }
  }

  function applyDeviceControlStateChanged(ev) {
    if (!ev || typeof ev !== "object") return;
    var did = stripDeviceIdSep(ev.deviceId || ev.device_id || "");
    if (!did) return;
    var controllers = normalizeActiveControllersList(
      ev.activeControllers !== undefined ? ev.activeControllers : ev.active_controllers
    );
    var updated = false;
    for (var i = 0; i < state.myDevices.length; i++) {
      var d = state.myDevices[i];
      if (stripDeviceIdSep(d.deviceId || d.id) === did) {
        d.activeControllers = controllers;
        d.inSession = Boolean(d.online) && d.activeControllers.length > 0;
        updated = true;
        break;
      }
    }
    if (!updated) return;
    paintSidebarRows();
    if (state.route === "p3") renderP3();
    if (state.route === "p1") {
      renderP1();
      renderTitlebar();
    }
  }

  var MY_DEVICES_FOREGROUND_COOLDOWN_MS = 30 * 1000;
  var MY_DEVICES_DEBOUNCE_MS = 1000;
  var lastMyDevicesRefreshAt = 0;
  var myDevicesRefreshInFlight = false;
  var myDevicesRefreshPromise = null;

  function refreshMyDevices(force) {
    if (!IS_TAURI || typeof Bridge.listMyDevices !== "function") {
      return Promise.resolve();
    }
    if (myDevicesRefreshInFlight && myDevicesRefreshPromise) {
      return myDevicesRefreshPromise;
    }
    var now = Date.now();
    if (!force && lastMyDevicesRefreshAt > 0 && now - lastMyDevicesRefreshAt < MY_DEVICES_DEBOUNCE_MS) {
      return Promise.resolve();
    }
    myDevicesRefreshInFlight = true;
    myDevicesRefreshPromise = Bridge.listMyDevices()
      .then(function (list) {
        lastMyDevicesRefreshAt = Date.now();
        applyMyDevices(list);
      })
      .catch(function (err) {
        if (String(err || "").indexOf("登录") !== -1) {
          refreshGateStatus();
        }
      })
      .then(function () {
        myDevicesRefreshInFlight = false;
        myDevicesRefreshPromise = null;
      });
    return myDevicesRefreshPromise;
  }

  function refreshMyDevicesIfStale(cooldownMs) {
    if (!IS_TAURI || typeof Bridge.listMyDevices !== "function") {
      return Promise.resolve();
    }
    if (myDevicesRefreshInFlight && myDevicesRefreshPromise) {
      return myDevicesRefreshPromise;
    }
    var ttl = typeof cooldownMs === "number" ? cooldownMs : MY_DEVICES_FOREGROUND_COOLDOWN_MS;
    if (lastMyDevicesRefreshAt > 0 && Date.now() - lastMyDevicesRefreshAt < ttl) {
      return Promise.resolve();
    }
    return refreshMyDevices(true);
  }

  /* ── 自动更新版本缓存与主窗无头远程升级控制器（A1 + A3）────── */
  var SILENT_UPDATE_CHECK_TTL_MS = 10 * 60 * 1000;
  var SILENT_UPDATE_RETRY_BACKOFF_MS = 60 * 1000;
  var latestRelease = null;
  var lastSilentUpdateCheckAt = 0;
  var lastSilentUpdateAttemptAt = 0;
  var silentUpdateCheckInFlight = false;
  var activeMainRemoteUpdate = null;

  function isNewerSemver(candidate, current) {
    if (Overlay && typeof Overlay.isNewerVersion === "function") {
      return Overlay.isNewerVersion(candidate, current);
    }
    return false;
  }

  function isVersionAtLeast(current, target) {
    var cur = String(current || "").trim();
    var tgt = String(target || "").trim();
    var semverRe = /^v?\d+\.\d+\.\d+/i;
    if (!semverRe.test(cur) || !semverRe.test(tgt)) {
      return false;
    }
    return !isNewerSemver(tgt, cur);
  }

  function formatBytesHuman(bytes) {
    if (Overlay && typeof Overlay.formatUpdateBytes === "function") {
      return Overlay.formatUpdateBytes(bytes);
    }
    return String(bytes || 0) + " B";
  }

  function hasDeviceUpdate(device) {
    if (
      !IS_TAURI ||
      !device ||
      !device.isMine ||
      device.isLocal ||
      !device.online ||
      !device.allowRemoteControl
    ) {
      return false;
    }
    if (!latestRelease || !latestRelease.version) return false;
    if (device.os && String(device.os).toLowerCase() !== "macos") return false;
    if (!device.appVersion) return false;
    return isNewerSemver(latestRelease.version, device.appVersion);
  }

  function runSilentUpdateCheckIfStale(force) {
    if (!IS_TAURI || typeof Bridge.checkForUpdates !== "function") return;
    if (silentUpdateCheckInFlight) return;
    var now = Date.now();
    if (!force) {
      if (lastSilentUpdateCheckAt > 0 && now - lastSilentUpdateCheckAt < SILENT_UPDATE_CHECK_TTL_MS) {
        return;
      }
      if (
        lastSilentUpdateAttemptAt > 0 &&
        now - lastSilentUpdateAttemptAt < SILENT_UPDATE_RETRY_BACKOFF_MS
      ) {
        return;
      }
    }
    silentUpdateCheckInFlight = true;
    lastSilentUpdateAttemptAt = now;
    Bridge.checkForUpdates()
      .then(function (res) {
        lastSilentUpdateCheckAt = Date.now();
        if (res && res.release && res.release.version) {
          latestRelease = res.release;
          if (state.route === "p3") renderP3();
          if (state.route === "p1") {
            renderP1();
            renderTitlebar();
          }
        }
      })
      .catch(function () {})
      .then(function () {
        silentUpdateCheckInFlight = false;
      });
  }

  function runSilentUpdateCheckOnce() {
    runSilentUpdateCheckIfStale(false);
  }

  function cleanupMainRemoteUpdate(disconnectHeadless) {
    var ctx = activeMainRemoteUpdate;
    if (!ctx) return;
    ctx.cancelled = true;
    activeMainRemoteUpdate = null;
    if (ctx.waitTimer) {
      window.clearTimeout(ctx.waitTimer);
      ctx.waitTimer = 0;
    }
    if (ctx.pollTimer) {
      window.clearInterval(ctx.pollTimer);
      ctx.pollTimer = 0;
    }
    if (ctx.restartTimeoutTimer) {
      window.clearTimeout(ctx.restartTimeoutTimer);
      ctx.restartTimeoutTimer = 0;
    }
    if (typeof ctx.unlisten === "function") {
      try {
        ctx.unlisten();
      } catch (err) {
        /* ignore */
      }
      ctx.unlisten = null;
    }
    if (
      disconnectHeadless &&
      ctx.openedHeadless &&
      ctx.openResolved &&
      ctx.launchSeq === sessionLaunchSeq &&
      state.activeSession &&
      state.activeSession.active &&
      hasActiveSessionForDevice(ctx.device) &&
      IS_TAURI &&
      typeof Bridge.sessionCommand === "function"
    ) {
      Bridge.sessionCommand({ kind: "disconnect" }).catch(function () {});
    }
  }

  function notifyMainRemoteUpdateDeviceStatus(device) {
    var ctx = activeMainRemoteUpdate;
    if (!ctx || !device || ctx.deviceId !== device.id) return;
    if (
      (ctx.stage === "restarting" || ctx.stage === "restarting_timeout") &&
      device.online &&
      device.appVersion &&
      isVersionAtLeast(device.appVersion, ctx.targetVersion)
    ) {
      if (ctx.complete) ctx.complete(device.appVersion);
    }
  }

  function openMainRemoteUpdateModal(device) {
    if (!IS_TAURI || !device || !device.deviceId || device.isLocal) return;
    if (!canEnterDeviceControlPage(device)) {
      if (isRemoteControlDisabled(device)) {
        toast("设备「" + device.name + "」未开启允许远程控制，请先在设备端开启");
      }
      return;
    }
    if (!device.online) {
      toast("设备「" + device.name + "」当前离线，无法远程更新");
      return;
    }
    if (state.activeSession && state.activeSession.active && !hasActiveSessionForDevice(device)) {
      toast("当前正在远程控制其他设备，请先断开当前会话后再在后台升级「" + device.name + "」");
      return;
    }

    var wrap = el("div", "rc-modal__update-wrap");
    var verBadge = el("div", "rc-modal__ver-badge", "正在获取最新版本信息…");
    var descEl = el(
      "p",
      "rc-modal__desc",
      "升级完成后被控端将自动重启并恢复在线，整个过程在后台完成，不会弹出远控桌面窗口。"
    );
    var notesEl = el("div", "rc-modal__notes rc-md");
    notesEl.hidden = true;

    var progWrap = el("div", "rc-modal__progress");
    progWrap.hidden = true;
    var track = el("div", "rc-modal__bar-track");
    var fill = el("div", "rc-modal__bar-fill");
    track.appendChild(fill);
    var meta = el("div", "rc-modal__progress-meta");
    var stageEl = el("span", null, "准备连接被控端…");
    var bytesEl = el("span", null, "");
    meta.appendChild(stageEl);
    meta.appendChild(bytesEl);
    progWrap.appendChild(track);
    progWrap.appendChild(meta);

    var errEl = el("div", "rc-modal__error");
    errEl.hidden = true;

    wrap.appendChild(verBadge);
    wrap.appendChild(descEl);
    wrap.appendChild(notesEl);
    wrap.appendChild(progWrap);
    wrap.appendChild(errEl);

    var actions = el("div", "rc-modal__actions");
    var cancelBtn = el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var okBtn = el("button", "rc-btn rc-btn--primary", "确认升级");
    okBtn.type = "button";
    okBtn.disabled = true;
    actions.appendChild(cancelBtn);
    actions.appendChild(okBtn);

    var resolvedRelease = null;
    var modalClosed = false;

    function showErr(msg) {
      if (modalClosed) return;
      errEl.hidden = false;
      errEl.textContent = String(msg || "远程更新失败");
      okBtn.hidden = false;
      okBtn.disabled = false;
      okBtn.textContent = "重试";
      cancelBtn.disabled = false;
      cancelBtn.textContent = "关闭";
    }

    function applyRelease(rel) {
      if (modalClosed) return;
      resolvedRelease = rel;
      latestRelease = rel;
      errEl.hidden = true;
      var curLabel = device.appVersion ? "v" + device.appVersion : "当前版本";
      verBadge.textContent = curLabel + " → v" + rel.version;
      if (rel.notes && String(rel.notes).trim()) {
        notesEl.hidden = false;
        var notesText = String(rel.notes).trim();
        if (window.RCMarkdown && typeof window.RCMarkdown.renderTo === "function") {
          window.RCMarkdown.renderTo(notesEl, notesText);
        } else {
          notesEl.textContent = notesText;
        }
      } else {
        notesEl.hidden = true;
        notesEl.textContent = "";
      }
      if (device.appVersion && !isNewerSemver(rel.version, device.appVersion)) {
        descEl.textContent =
          "设备「" + device.name + "」当前已是最新版本（v" + device.appVersion + "），无需升级。";
        okBtn.hidden = true;
        cancelBtn.textContent = "关闭";
        return;
      }
      okBtn.hidden = false;
      okBtn.disabled = false;
      okBtn.textContent = "确认升级";
    }

    function loadLatestRelease() {
      if (modalClosed || typeof Bridge.checkForUpdates !== "function") return;
      errEl.hidden = true;
      verBadge.textContent = "正在获取最新版本信息…";
      okBtn.disabled = true;
      okBtn.textContent = "检查中…";
      Bridge.checkForUpdates()
        .then(function (res) {
          if (modalClosed) return;
          if (res && res.release && res.release.version) {
            applyRelease(res.release);
          } else {
            showErr("未获取到有效的最新版本信息");
          }
        })
        .catch(function (err) {
          showErr("检查更新失败：" + String(err));
        });
    }

    function abortAndCleanupModal() {
      if (modalClosed) return;
      modalClosed = true;
      if (
        activeMainRemoteUpdate &&
        activeMainRemoteUpdate.stage !== "restarting" &&
        activeMainRemoteUpdate.stage !== "restarting_timeout" &&
        activeMainRemoteUpdate.stage !== "succeeded" &&
        activeMainRemoteUpdate.stage !== "installing"
      ) {
        if (typeof Bridge.cancelRemoteUpdate === "function") {
          Bridge.cancelRemoteUpdate().catch(function () {});
        }
        cleanupMainRemoteUpdate(true);
      } else {
        cleanupMainRemoteUpdate(false);
      }
    }

    cancelBtn.addEventListener("click", function () {
      abortAndCleanupModal();
      closeModal();
    });

    okBtn.addEventListener("click", function () {
      if (activeMainRemoteUpdate && activeMainRemoteUpdate.stage === "restarting_timeout") {
        activeMainRemoteUpdate.stage = "restarting";
        okBtn.disabled = true;
        okBtn.textContent = "检查中…";
        stageEl.textContent = "正在重新检查被控端版本与在线状态…";
        if (activeMainRemoteUpdate.restartCheck) {
          activeMainRemoteUpdate.restartCheck();
        }
        return;
      }
      if (!resolvedRelease || !resolvedRelease.version) {
        loadLatestRelease();
        return;
      }
      var latestDevice = findMyDeviceById(device.deviceId) || device;
      if (isRemoteControlDisabled(latestDevice)) {
        showErr("设备「" + latestDevice.name + "」已关闭允许远程控制，请先在设备端开启");
        return;
      }
      if (state.activeSession && state.activeSession.active && !hasActiveSessionForDevice(device)) {
        showErr("当前正在远程控制其他设备，请先断开当前会话后再升级此设备");
        return;
      }
      cleanupMainRemoteUpdate(false);
      errEl.hidden = true;
      progWrap.hidden = false;
      fill.style.width = "0%";
      stageEl.textContent = "正在静默建立加密控制通道…";
      bytesEl.textContent = "";
      okBtn.disabled = true;
      okBtn.textContent = "升级中…";
      cancelBtn.textContent = "取消升级";

      var targetVer = String(resolvedRelease.version);
      var alreadyConnected = hasActiveSessionForDevice(device);
      var ctx = {
        deviceId: device.id,
        device: device,
        launchSeq: 0,
        targetVersion: targetVer,
        openedHeadless: !alreadyConnected,
        openResolved: alreadyConnected,
        cancelled: false,
        triggered: false,
        stage: "connecting",
        waitTimer: 0,
        pollTimer: 0,
        pollInFlight: false,
        restartTimeoutTimer: 0,
        restartCheck: null,
        unlisten: null,
        complete: function (newVer) {
          if (modalClosed || ctx.cancelled || activeMainRemoteUpdate !== ctx || ctx.stage === "succeeded") {
            return;
          }
          var cleanVer = String(newVer || ctx.targetVersion || "").replace(/^v/i, "");
          ctx.stage = "succeeded";
          if (cleanVer) {
            device.appVersion = cleanVer;
            device.online = true;
            var listed = findMyDeviceById(device.deviceId || device.id);
            if (listed) {
              listed.appVersion = cleanVer;
              listed.online = true;
            }
          }
          paintSidebarRows();
          if (state.route === "p3") renderP3();
          if (state.route === "p1") {
            renderP1();
            renderTitlebar();
          }
          progWrap.hidden = false;
          errEl.hidden = true;
          fill.style.width = "100%";
          stageEl.textContent = "升级完成，设备已上线（v" + cleanVer + "）";
          bytesEl.textContent = "100%";
          okBtn.hidden = true;
          cancelBtn.disabled = false;
          cancelBtn.textContent = "完成";
          cleanupMainRemoteUpdate(true);
          refreshMyDevices(true);
          toast("设备「" + device.name + "」已升级至 v" + cleanVer);
        }
      };
      activeMainRemoteUpdate = ctx;

      function checkPostRestartStatus() {
        if (
          modalClosed ||
          ctx.cancelled ||
          activeMainRemoteUpdate !== ctx ||
          (ctx.stage !== "restarting" && ctx.stage !== "restarting_timeout")
        ) {
          return;
        }
        var latest = findMyDeviceById(ctx.deviceId);
        if (
          latest &&
          latest.online &&
          latest.appVersion &&
          isVersionAtLeast(latest.appVersion, ctx.targetVersion)
        ) {
          ctx.complete(latest.appVersion);
          return;
        }
        if (ctx.pollInFlight) return;
        ctx.pollInFlight = true;
        var hvPromise =
          typeof Bridge.getSessionHostVersion === "function" && hasActiveSessionForDevice(device)
            ? Bridge.getSessionHostVersion().catch(function () {
                return null;
              })
            : Promise.resolve(null);
        Promise.all([
          hvPromise,
          refreshMyDevices(true).catch(function () {
            return null;
          })
        ])
          .then(function (results) {
            ctx.pollInFlight = false;
            if (
              modalClosed ||
              ctx.cancelled ||
              activeMainRemoteUpdate !== ctx ||
              ctx.stage === "succeeded"
            ) {
              return;
            }
            var hv = results[0];
            if (hv && hv.version && isVersionAtLeast(hv.version, ctx.targetVersion)) {
              ctx.complete(hv.version);
            }
          })
          .catch(function () {
            ctx.pollInFlight = false;
          });
      }

      function startRestartPolling() {
        if (modalClosed || ctx.cancelled || activeMainRemoteUpdate !== ctx) return;
        checkPostRestartStatus();
        if (!ctx.pollTimer) {
          ctx.pollTimer = window.setInterval(checkPostRestartStatus, 3000);
        }
        if (!ctx.restartTimeoutTimer) {
          ctx.restartTimeoutTimer = window.setTimeout(function () {
            ctx.restartTimeoutTimer = 0;
            if (
              modalClosed ||
              ctx.cancelled ||
              activeMainRemoteUpdate !== ctx ||
              ctx.stage !== "restarting"
            ) {
              return;
            }
            if (ctx.pollTimer) {
              window.clearInterval(ctx.pollTimer);
              ctx.pollTimer = 0;
            }
            ctx.stage = "restarting_timeout";
            stageEl.textContent = "等待被控端恢复在线超时，若目标已重启可点击「刷新状态」或关闭弹窗";
            cancelBtn.disabled = false;
            cancelBtn.textContent = "关闭";
            okBtn.hidden = false;
            okBtn.disabled = false;
            okBtn.textContent = "刷新状态";
          }, 120000);
        }
      }
      ctx.restartCheck = startRestartPolling;

      function tryTriggerWithHostVersion(hv) {
        if (modalClosed || ctx.cancelled || activeMainRemoteUpdate !== ctx || ctx.triggered) return;
        if (!hv || typeof hv !== "object") return;
        ctx.triggered = true;
        if (ctx.waitTimer) {
          window.clearTimeout(ctx.waitTimer);
          ctx.waitTimer = 0;
        }
        if (!hv.isOwnerSession) {
          cleanupMainRemoteUpdate(true);
          showErr("安全限制：仅本人同账号自控会话允许远程升级被控端");
          return;
        }
        if (!hv.updateCapable) {
          cleanupMainRemoteUpdate(true);
          showErr("目标设备当前环境暂不支持自动安装更新");
          return;
        }
        if (hv.version && !isNewerSemver(targetVer, hv.version)) {
          cleanupMainRemoteUpdate(true);
          stageEl.textContent = "目标设备已是最新版本（v" + hv.version + "）";
          fill.style.width = "100%";
          okBtn.hidden = true;
          cancelBtn.textContent = "关闭";
          return;
        }
        stageEl.textContent = "已校验机主权限，正在下发升级指令…";
        Bridge.triggerRemoteUpdate(targetVer).catch(function (err) {
          if (activeMainRemoteUpdate !== ctx || ctx.cancelled) return;
          cleanupMainRemoteUpdate(true);
          showErr(err);
        });
      }

      function onUpdateEvent(upd) {
        if (modalClosed || ctx.cancelled || activeMainRemoteUpdate !== ctx || !upd || !upd.kind) return;
        if (!ctx.openResolved && upd.kind === "ended") return;
        var data = upd.data || upd;
        if (upd.kind === "host_version") {
          if (ctx.stage === "restarting" || ctx.stage === "restarting_timeout") {
            if (data && data.version && isVersionAtLeast(data.version, ctx.targetVersion)) {
              ctx.complete(data.version);
            }
            return;
          }
          tryTriggerWithHostVersion(data);
          return;
        }
        if (upd.kind === "negotiated") {
          if (
            (ctx.stage === "restarting" || ctx.stage === "restarting_timeout") &&
            typeof Bridge.getSessionHostVersion === "function"
          ) {
            Bridge.getSessionHostVersion()
              .then(function (hv) {
                if (hv && hv.version && isVersionAtLeast(hv.version, ctx.targetVersion)) {
                  ctx.complete(hv.version);
                }
              })
              .catch(function () {});
          }
          return;
        }
        if (upd.kind === "remote_update_status") {
          var st = String(data.stage || "");
          ctx.stage = st;
          var pct = Math.max(0, Math.min(100, Number(data.progressPct || 0)));
          fill.style.width = pct + "%";
          stageEl.textContent = String(data.message || "处理中…");
          if (data.totalBytes && Number(data.totalBytes) > 0) {
            bytesEl.textContent =
              formatBytesHuman(data.downloadedBytes) +
              " / " +
              formatBytesHuman(data.totalBytes) +
              " (" +
              pct +
              "%)";
          } else if (pct > 0) {
            bytesEl.textContent = pct + "%";
          }
          if (st === "installing" || st === "restarting") {
            cancelBtn.textContent = st === "restarting" ? "后台等待" : "安装中…";
            cancelBtn.disabled = st === "installing";
            if (st === "restarting") {
              startRestartPolling();
            }
          } else if (st === "succeeded") {
            ctx.complete(data.targetVersion || ctx.targetVersion);
          } else if (st === "failed") {
            cleanupMainRemoteUpdate(true);
            showErr(data.error || data.message || "被控端更新失败");
          }
          return;
        }
        if (upd.kind === "ended") {
          if (ctx.stage === "restarting") {
            startRestartPolling();
            return;
          }
          if (ctx.stage !== "restarting_timeout" && ctx.stage !== "succeeded") {
            cleanupMainRemoteUpdate(false);
            showErr("远程连接已断开：" + String(data.reason || "请稍后重试"));
          }
        }
      }

      Bridge.onSessionUpdate(onUpdateEvent)
        .then(function (unlisten) {
          if (modalClosed || ctx.cancelled || activeMainRemoteUpdate !== ctx) {
            if (typeof unlisten === "function") unlisten();
            return;
          }
          ctx.unlisten = unlisten;

          ctx.waitTimer = window.setTimeout(function () {
            if (activeMainRemoteUpdate === ctx && !ctx.triggered) {
              cleanupMainRemoteUpdate(true);
              showErr("等待被控端上报版本超时（目标设备可能为旧版本，请先手动升级一次）");
            }
          }, 15000);

          if (alreadyConnected) {
            Bridge.getSessionHostVersion()
              .then(function (hv) {
                if (hv) tryTriggerWithHostVersion(hv);
              })
              .catch(function () {});
          } else {
            var myLaunchSeq = ++sessionLaunchSeq;
            ctx.launchSeq = myLaunchSeq;
            Bridge.openSession({
              target: device.deviceId,
              watchOnly: false,
              preferHardware: true,
              clipboardEnabled: false,
              audioEnabled: false,
              deviceName: device.name,
              headless: true
            })
              .then(function () {
                ctx.openResolved = true;
                if (modalClosed || ctx.cancelled || activeMainRemoteUpdate !== ctx) {
                  if (
                    sessionLaunchSeq === myLaunchSeq &&
                    (!state.activeSession || !state.activeSession.active || hasActiveSessionForDevice(device)) &&
                    typeof Bridge.sessionCommand === "function"
                  ) {
                    Bridge.sessionCommand({ kind: "disconnect" }).catch(function () {});
                  }
                  return null;
                }
                return Bridge.getSessionHostVersion();
              })
              .then(function (hv) {
                if (hv) tryTriggerWithHostVersion(hv);
              })
              .catch(function (err) {
                if (modalClosed || ctx.cancelled || activeMainRemoteUpdate !== ctx) return;
                cleanupMainRemoteUpdate(false);
                showErr("静默连接被控端失败：" + String(err));
              });
          }
        })
        .catch(function (err) {
          if (modalClosed || ctx.cancelled || activeMainRemoteUpdate !== ctx) return;
          cleanupMainRemoteUpdate(false);
          showErr(err);
        });
    });

    showModal({
      title: "远程升级「" + device.name + "」",
      content: wrap,
      actions: actions,
      dismissible: false,
      onCancel: abortAndCleanupModal
    });

    if (latestRelease && latestRelease.version) {
      applyRelease(latestRelease);
    } else {
      loadLatestRelease();
    }
  }

  /* ── 设备上下文菜单 / 重命名 / 移除 / 改密弹窗 ───────────────── */
  var activeCtxMenu = null;

  function closeDeviceContextMenu() {
    if (activeCtxMenu && activeCtxMenu.parentNode) {
      activeCtxMenu.parentNode.removeChild(activeCtxMenu);
    }
    activeCtxMenu = null;
  }

  function formatDeviceField(value) {
    var s = value == null ? "" : String(value).trim();
    return s ? s : "—";
  }

  function formatDeviceMemoryMb(mb) {
    var n = Number(mb);
    if (!Number.isFinite(n) || n <= 0) return "—";
    return String(Math.floor(n)) + " MB";
  }

  function openDeviceInfoModal(device) {
    if (!device) return;
    var wrap = el("div", "rc-device-info");

    var topCard = el("div", "rc-device-info__card");
    var nameRow = el("div", "rc-device-info__row");
    nameRow.appendChild(el("span", "rc-device-info__label", "名称"));
    var nameVal = el("span", "rc-device-info__val", formatDeviceField(device.name));
    if (device.name) nameVal.title = device.name;
    nameRow.appendChild(nameVal);
    topCard.appendChild(nameRow);

    var renameRow = el("div", "rc-device-info__rename-row");
    var renameBtn = el("button", "rc-device-info__rename-btn", "重命名");
    renameBtn.type = "button";
    renameBtn.addEventListener("click", function () {
      openRenameDeviceModal(device);
    });
    renameRow.appendChild(renameBtn);
    topCard.appendChild(renameRow);
    wrap.appendChild(topCard);

    var specsCard = el("div", "rc-device-info__card rc-device-info__card--specs");
    var specs = [
      ["处理器", formatDeviceField(device.cpuModel), false],
      ["网卡", formatDeviceField(device.macAddress), true],
      ["总内存", formatDeviceMemoryMb(device.totalMemoryMb), false],
      ["系统版本", formatDeviceField(device.osVersion), false],
      ["显卡", formatDeviceField(device.gpuModel), false]
    ];
    specs.forEach(function (pair) {
      var r = el("div", "rc-device-info__row");
      r.appendChild(el("span", "rc-device-info__label", pair[0]));
      var valCls = pair[2]
        ? "rc-device-info__val rc-device-info__val--mono"
        : "rc-device-info__val";
      var valEl = el("span", valCls, pair[1]);
      if (pair[1] !== "—") valEl.title = pair[1];
      r.appendChild(valEl);
      specsCard.appendChild(r);
    });
    wrap.appendChild(specsCard);

    var canRemove = Boolean(!device.isLocal && (device.isMine || !IS_TAURI));
    var actions = el(
      "div",
      canRemove
        ? "rc-modal__actions rc-modal__actions--split rc-device-info__footer"
        : "rc-modal__actions rc-device-info__footer"
    );
    if (canRemove) {
      var removeBtn = el(
        "button",
        "rc-btn rc-btn--secondary rc-device-info__remove-btn",
        "移除设备"
      );
      removeBtn.type = "button";
      removeBtn.addEventListener("click", function () {
        openRemoveDeviceModal(device);
      });
      actions.appendChild(removeBtn);
    }

    var doneBtn = el("button", "rc-btn rc-btn--primary rc-device-info__done-btn", "完成");
    doneBtn.type = "button";
    doneBtn.addEventListener("click", function () {
      closeModal();
    });
    actions.appendChild(doneBtn);

    showModal({
      modalClass: "rc-modal--device-info",
      content: wrap,
      actions: actions,
      focusEl: doneBtn
    });
  }

  function openRenameDeviceModal(device) {
    var targetId = device && (device.deviceId || device.id);
    if (!device || !targetId) return;
    var input = el("input", "rc-modal__input");
    input.type = "text";
    input.value = device.alias || device.name || "";
    input.placeholder = "请输入设备备注名称";
    input.setAttribute("aria-label", "设备备注");

    var actions = el("div", "rc-modal__actions");
    var cancelBtn = el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var saveBtn = el("button", "rc-btn rc-btn--primary", "保存");
    saveBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(saveBtn);

    var submit = function () {
      var nextAlias = input.value.trim();
      if (!IS_TAURI) {
        if (!device._baseName) device._baseName = device.name;
        device.alias = nextAlias;
        device.name = nextAlias || device.hostname || device._baseName || device.name;
        closeModal();
        toast("已更新设备备注");
        paintSidebarRows();
        if (state.route === "p3") renderP3();
        if (state.route === "p1") {
          renderP1();
          renderTitlebar();
        }
        return;
      }
      saveBtn.disabled = true;
      Bridge.renameMyDevice(device.deviceId, nextAlias)
        .then(function () {
          closeModal();
          toast("已更新设备备注");
          refreshMyDevices(true);
        })
        .catch(function (err) {
          saveBtn.disabled = false;
          toast("修改备注失败：" + err);
          if (String(err || "").indexOf("登录") !== -1) {
            closeModal(true);
            refreshGateStatus();
          }
        });
    };

    cancelBtn.addEventListener("click", closeModal);
    saveBtn.addEventListener("click", submit);
    input.addEventListener("keydown", function (e) {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter") {
        e.preventDefault();
        submit();
      }
    });

    showModal({
      title: "修改设备备注",
      desc: device.formattedId || device.deviceId ? "设备码：" + (device.formattedId || device.deviceId) : "",
      content: input,
      actions: actions,
      focusEl: input
    });
  }

  function openRemoveDeviceModal(device) {
    var targetId = device && (device.deviceId || device.id);
    if (!device || !targetId || device.isLocal) return;
    var actions = el("div", "rc-modal__actions");
    var cancelBtn = el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var delBtn = el("button", "rc-btn rc-btn--danger", "移除设备");
    delBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(delBtn);

    cancelBtn.addEventListener("click", closeModal);
    delBtn.addEventListener("click", function () {
      if (!IS_TAURI) {
        MOCK.p3.computers = MOCK.p3.computers.filter(function (item) {
          return item.id !== targetId;
        });
        MOCK.p3.mobiles = MOCK.p3.mobiles.filter(function (item) {
          return item.id !== targetId;
        });
        MOCK.devices = MOCK.devices.filter(function (item) {
          return item.id !== targetId;
        });
        if (state.deviceId === targetId) {
          state.deviceId = MOCK.devices[0] ? MOCK.devices[0].id : null;
        }
        closeModal();
        toast("已移除设备「" + device.name + "」");
        paintSidebarRows();
        if (state.route === "p3") renderP3();
        if (state.route === "p1") {
          renderP1();
          renderTitlebar();
        }
        return;
      }
      delBtn.disabled = true;
      Bridge.removeMyDevice(device.deviceId)
        .then(function () {
          closeModal();
          toast("已移除设备「" + device.name + "」");
          refreshMyDevices(true);
        })
        .catch(function (err) {
          delBtn.disabled = false;
          toast("移除设备失败：" + err);
          if (String(err || "").indexOf("登录") !== -1) {
            closeModal(true);
            refreshGateStatus();
          }
        });
    });

    showModal({
      title: "确认移除设备",
      desc: "移除后「" + device.name + "」将从您的账号设备列表解绑，如需再次使用请重新登录绑定。",
      actions: actions,
      focusEl: cancelBtn
    });
  }

  function openChangePasswordModal() {
    var wrap = el("div", "gate-form");
    var curField = createPasswordField({ placeholder: "当前密码", ariaLabel: "当前密码" });
    var newField = createPasswordField({ placeholder: "新密码（至少 8 位）", ariaLabel: "新密码" });
    var confField = createPasswordField({ placeholder: "再次输入新密码", ariaLabel: "确认新密码" });
    wrap.appendChild(curField.wrap);
    wrap.appendChild(newField.wrap);
    wrap.appendChild(confField.wrap);

    var actions = el("div", "rc-modal__actions");
    var cancelBtn = el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var okBtn = el("button", "rc-btn rc-btn--primary", "确认修改");
    okBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(okBtn);

    cancelBtn.addEventListener("click", closeModal);
    okBtn.addEventListener("click", function () {
      var curPw = curField.input.value;
      var newPw = newField.input.value;
      var confPw = confField.input.value;
      if (!curPw || !newPw) {
        toast("请填写当前密码与新密码");
        return;
      }
      if (newPw.length < 8) {
        toast("新密码至少需要 8 位字符");
        return;
      }
      if (newPw !== confPw) {
        toast("两次输入的新密码不一致");
        return;
      }
      okBtn.disabled = true;
      Bridge.authChangePassword({ currentPassword: curPw, newPassword: newPw })
        .then(function (snap) {
          closeModal();
          applyGateStatus(snap);
          toast("账号密码已修改");
        })
        .catch(function (err) {
          okBtn.disabled = false;
          toast("修改密码失败：" + err);
        });
    });

    showModal({
      title: "修改账号密码",
      desc: "修改成功后将自动轮换当前登录令牌。",
      content: wrap,
      actions: actions,
      focusEl: curField.input
    });
  }

  function copyTextWithFeedback(text, doneMsg) {
    var done = function () {
      toast(doneMsg || "已复制");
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
    if (IS_TAURI && Bridge && typeof Bridge.copyText === "function") {
      Bridge.copyText(text).then(done, webCopy);
    } else {
      webCopy();
    }
  }

  function openDeviceContextMenu(x, y, device) {
    closeDeviceContextMenu();
    if (!IS_TAURI || !device || !device.isMine) return;
    var menu = el("div", "rc-ctx-menu");
    menu.setAttribute("role", "menu");
    var canControl = canEnterDeviceControlPage(device);

    if (canControl) {
      var connBtn = el("button", "rc-ctx-menu__item", "连接桌面");
      connBtn.type = "button";
      connBtn.disabled = Boolean(device.isLocal || !device.online);
      connBtn.addEventListener("click", function () {
        closeDeviceContextMenu();
        openSession(false, device);
      });

      var transferBtn = el("button", "rc-ctx-menu__item", "文件传输");
      transferBtn.type = "button";
      transferBtn.disabled = Boolean(
        device.isLocal || !device.online || isActiveFileTransferForbiddenForDevice(device)
      );
      if (isActiveFileTransferForbiddenForDevice(device)) {
        transferBtn.title = "被控端已禁止本次远程协助使用文件传输";
      }
      transferBtn.addEventListener("click", function () {
        closeDeviceContextMenu();
        openTool("transfer", device);
      });

      var terminalBtn = el("button", "rc-ctx-menu__item", "远程终端");
      terminalBtn.type = "button";
      terminalBtn.disabled = Boolean(
        device.isLocal || !device.online || isActiveToolForbiddenForDevice("terminal", device)
      );
      if (isActiveToolForbiddenForDevice("terminal", device)) {
        terminalBtn.title = "远程终端仅限本人账号使用";
      }
      terminalBtn.addEventListener("click", function () {
        closeDeviceContextMenu();
        openTool("terminal", device);
      });

      var portmapBtn = el("button", "rc-ctx-menu__item", "端口映射");
      portmapBtn.type = "button";
      portmapBtn.disabled = Boolean(
        device.isLocal || !device.online || isActiveToolForbiddenForDevice("portmap", device)
      );
      if (isActiveToolForbiddenForDevice("portmap", device)) {
        portmapBtn.title = "端口映射仅限本人账号使用";
      }
      portmapBtn.addEventListener("click", function () {
        closeDeviceContextMenu();
        openTool("portmap", device);
      });

      menu.appendChild(connBtn);
      menu.appendChild(transferBtn);
      menu.appendChild(terminalBtn);
      menu.appendChild(portmapBtn);
      if (String(device.os || "").toLowerCase() === "macos") {
        var updateBtn = el("button", "rc-ctx-menu__item", "检查并更新此设备");
        updateBtn.type = "button";
        updateBtn.disabled = Boolean(device.isLocal || !device.online);
        updateBtn.addEventListener("click", function () {
          closeDeviceContextMenu();
          openMainRemoteUpdateModal(device);
        });
        menu.appendChild(updateBtn);
      }
    }

    var codeToCopy = device.formattedId || device.deviceId;
    if (codeToCopy) {
      var copyIdBtn = el("button", "rc-ctx-menu__item", "复制设备码");
      copyIdBtn.type = "button";
      copyIdBtn.addEventListener("click", function () {
        closeDeviceContextMenu();
        copyTextWithFeedback(codeToCopy, "已复制设备码");
      });
      menu.appendChild(copyIdBtn);
    }

    var renameBtn = el("button", "rc-ctx-menu__item", "修改备注");
    renameBtn.type = "button";
    renameBtn.addEventListener("click", function () {
      closeDeviceContextMenu();
      openRenameDeviceModal(device);
    });

    menu.appendChild(renameBtn);
    if (!device.isLocal) {
      var removeBtn = el("button", "rc-ctx-menu__item rc-ctx-menu__item--danger", "移除设备");
      removeBtn.type = "button";
      removeBtn.addEventListener("click", function () {
        closeDeviceContextMenu();
        openRemoveDeviceModal(device);
      });
      menu.appendChild(removeBtn);
    }
    document.body.appendChild(menu);

    var vw = window.innerWidth || document.documentElement.clientWidth;
    var vh = window.innerHeight || document.documentElement.clientHeight;
    var left = Math.max(8, Math.min(x, vw - menu.offsetWidth - 8));
    var top = Math.max(8, Math.min(y, vh - menu.offsetHeight - 8));
    menu.style.left = left + "px";
    menu.style.top = top + "px";
    activeCtxMenu = menu;
  }

  document.addEventListener("pointerdown", function (e) {
    if (activeCtxMenu && !activeCtxMenu.contains(e.target)) {
      closeDeviceContextMenu();
    }
  }, true);

  /* 掩码字符数 = 明文长度（等宽显示下不跳动） */
  function maskedCode(code) {
    return new Array(code.length + 1).join("•");
  }

  function renderP2Body() {
    p2Body.classList.toggle("is-disabled", !state.allowAssist);
    /* 关闭时右侧验证码区不可交互；#p2DeviceSub 内的「去配置」及 #p2RefreshId 始终保持可点击 */
    var controls = p2Body.querySelectorAll("button, input, select");
    Array.prototype.forEach.call(controls, function (c) {
      if (p2DeviceSub && p2DeviceSub.contains(c)) {
        c.disabled = false;
        return;
      }
      if (p2RefreshId && c === p2RefreshId) {
        c.disabled = refreshingDeviceId;
        return;
      }
      c.disabled = !state.allowAssist;
    });
    p2Body.setAttribute("aria-disabled", state.allowAssist ? "false" : "true");
  }

  function renderP2SessionBar() {
    if (!p2SessionBar) return;
    var active = Boolean(state.activeSession && state.activeSession.active);
    p2SessionBar.hidden = !active;
    if (!active) return;
    var label = state.activeSession.deviceName || state.activeSession.target || "远端设备";
    if (p2SessionText) {
      if (state.activeSession.phase === "reconnecting") {
        p2SessionText.textContent = "正在自动重连 " + label + "…";
      } else if (!state.activeSession.connected) {
        p2SessionText.textContent = "正在连接 " + label + "…";
      } else {
        p2SessionText.textContent = "正在远控 " + label;
      }
    }
    var canTools = Boolean(state.activeSession.active && !state.activeSession.watchOnly);
    var perms = state.activeSession.toolPermissions || {
      allowFileTransfer: true,
      allowTerminal: true,
      allowPortMap: true
    };
    [
      { btn: p2OpenTransfer, allowed: perms.allowFileTransfer !== false, okTitle: "文件传输", deniedTitle: "被控端已禁止本次远程协助使用文件传输" },
      { btn: p2OpenTerminal, allowed: perms.allowTerminal !== false, okTitle: "终端", deniedTitle: "远程终端仅限本人账号使用" },
      { btn: p2OpenPortmap, allowed: perms.allowPortMap !== false, okTitle: "端口映射", deniedTitle: "端口映射仅限本人账号使用" }
    ].forEach(function (entry) {
      if (!entry.btn) return;
      entry.btn.hidden = !canTools;
      var enabled = canTools && entry.allowed;
      entry.btn.disabled = !enabled;
      entry.btn.classList.toggle("is-disabled", canTools && !entry.allowed);
      entry.btn.title = canTools && !entry.allowed ? entry.deniedTitle : entry.okTitle;
    });
  }

  function renderP2Code() {
    var real = IS_TAURI && state.hostStatus ? state.hostStatus.password || "" : MOCK.assist.code;
    if (IS_TAURI && state.hostStatus && !real) {
      p2Code.textContent = "无密码";
    } else {
      p2Code.textContent = state.codeVisible ? real : maskedCode(real);
    }
    p2Eye.setAttribute("aria-pressed", state.codeVisible ? "false" : "true");
    p2Eye.setAttribute("aria-label", state.codeVisible ? "隐藏验证码" : "显示验证码");
    p2Eye.title = p2Eye.getAttribute("aria-label");
    /* eye = 当前明文（点击转为掩码）/ eye-off = 当前掩码 */
    var use = p2Eye.querySelector("use");
    if (use) {
      var href = state.codeVisible ? "#i-eye" : "#i-eye-off";
      use.setAttribute("href", href);
      use.setAttributeNS("http://www.w3.org/1999/xlink", "xlink:href", href);
    }
  }

  function closeHistory() {
    if (p2History) {
      p2History.hidden = true;
    }
    p2HistoryBtn.setAttribute("aria-expanded", "false");
  }

  function updateConnectState() {
    if (!p2Connect || !p2PeerInput) return;
    p2Connect.disabled = sessionLaunching || p2PeerInput.value.trim().length === 0;
  }

  function wireP2() {
    if (p2PeerInput) {
      p2PeerInput.placeholder = "请输入 9 位设备码或 IP:端口";
    }

    if (p2FocusSession) {
      p2FocusSession.addEventListener("click", focusSessionWindow);
    }

    if (p2DisconnectSession) {
      p2DisconnectSession.addEventListener("click", disconnectActiveSession);
    }

    if (p2OpenTransfer) {
      p2OpenTransfer.addEventListener("click", function () {
        openWindow("transfer");
      });
    }
    if (p2OpenTerminal) {
      p2OpenTerminal.addEventListener("click", function () {
        openWindow("terminal");
      });
    }
    if (p2OpenPortmap) {
      p2OpenPortmap.addEventListener("click", function () {
        openWindow("portmap");
      });
    }

    if (p2RefreshId) {
      p2RefreshId.addEventListener("click", function () {
        if (IS_TAURI) {
          if (refreshingDeviceId) return;
          if (typeof Bridge.refreshDeviceId !== "function") {
            toast("当前版本暂不支持刷新设备 ID");
            return;
          }
          refreshingDeviceId = true;
          p2RefreshId.disabled = true;
          p2RefreshId.classList.add("is-spinning");
          Bridge.refreshDeviceId()
            .then(
              function (snap) {
                state.lastDeviceCode = null;
                applyServerStatus(snap);
                toast("已更换新的设备 ID");
              },
              function (err) {
                toast("刷新设备 ID 失败：" + err);
              }
            )
            .then(function () {
              refreshingDeviceId = false;
              p2RefreshId.disabled = false;
              p2RefreshId.classList.remove("is-spinning");
            });
          return;
        }
        var randId = String(Math.floor(100000000 + Math.random() * 900000000));
        var formatted = formatDeviceId(randId);
        if (p2DeviceId) {
          p2DeviceId.textContent = formatted;
          p2DeviceId.title = formatted;
        }
        toast("已更换新的设备 ID");
      });
    }

    p2Allow.addEventListener("change", function () {
      if (IS_TAURI) {
        var desired = p2Allow.checked;
        if (desired) {
          p2Allow.disabled = true;
          var permCheck =
            typeof Bridge.checkPermissions === "function"
              ? Bridge.checkPermissions()
              : Promise.resolve(null);
          permCheck
            .then(function (perms) {
              if (perms && perms.platformSupported && !perms.hostReady) {
                p2Allow.checked = false;
                state.allowAssist = false;
                renderP2Body();
                p2Allow.disabled = false;
                openPermissionModal(perms);
                return;
              }
              return enableHostService();
            })
            .catch(function (err) {
              p2Allow.checked = false;
              state.allowAssist = false;
              renderP2Body();
              p2Allow.disabled = false;
              toast("检查系统权限失败：" + err);
            });
          return;
        }
        p2Allow.disabled = true;
        Bridge.setHostEnabled(false)
          .then(function (snap) {
            applyHostStatus(snap);
            toast(snap.enabled ? "已开启本机被控服务" : "已关闭本机被控服务");
          })
          .catch(function (err) {
            p2Allow.checked = true;
            state.allowAssist = true;
            renderP2Body();
            toast("切换被控服务失败：" + err);
          })
          .then(function () {
            p2Allow.disabled = false;
          });
        return;
      }
      state.allowAssist = p2Allow.checked;
      renderP2Body();
    });

    p2Eye.addEventListener("click", function () {
      state.codeVisible = !state.codeVisible;
      renderP2Code();
    });

    $("#p2CodeSettings").addEventListener("click", function () {
      if (IS_TAURI) {
        openCodeSettingsModal();
        return;
      }
      toast("功能开发中");
    });

    /* 「复制并分享」→ 优先复制 9 位设备 ID + 验证码；仅无服务器设备 ID 且有局域网地址时回退局域网地址 */
    p2Copy.addEventListener("click", function () {
      var text;
      var doneMsg;
      var deviceCode = IS_TAURI ? getConnectedDeviceCode() : null;
      if (IS_TAURI) {
        var addr = state.hostStatus
          ? state.hostStatus.displayAddr || state.hostStatus.listenAddr || ""
          : "";
        var pw = state.hostStatus && state.hostStatus.password ? state.hostStatus.password : "无";
        if (deviceCode) {
          text = "设备 ID: " + deviceCode + "\n验证码: " + pw;
          doneMsg = "已复制设备 ID 与验证码";
        } else if (addr) {
          text = "局域网地址: " + addr + "\n验证码: " + pw;
          doneMsg = "已复制局域网地址与验证码";
        } else {
          toast("尚未获取设备 ID 或局域网地址");
          return;
        }
      } else {
        text = MOCK.assist.deviceId + " · " + MOCK.assist.code;
        doneMsg = "已复制设备 ID 与验证码";
      }
      var done = function () {
        toast(doneMsg);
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
      if (IS_TAURI) {
        Bridge.copyText(text).then(done, webCopy);
      } else {
        webCopy();
      }
    });

    /* 验证方式 Select：Tauri 下切换临时/自定义验证码；浏览器预览保持原 mock */
    p2VerifyMode.addEventListener("change", function (e) {
      var idx = e.target.selectedIndex;
      if (IS_TAURI) {
        if (idx === 0) {
          Bridge.setHostPassword(null, true)
            .then(function (snap) {
              applyHostStatus(snap);
              toast("已切换为临时验证码");
            })
            .catch(function (err) {
              toast("切换验证方式失败：" + err);
              refreshHostStatus();
            });
        } else {
          openCodeSettingsModal({
            onCancel: function () {
              p2VerifyMode.selectedIndex =
                state.hostStatus && state.hostStatus.customPassword ? 1 : 0;
            }
          });
        }
        return;
      }
      state.verifyMode = idx;
    });

    /* Input 内嵌下拉 = 历史记录，本期空列表 */
    p2HistoryBtn.addEventListener("click", function (e) {
      e.stopPropagation();
      if (p2History && !p2History.hidden) {
        closeHistory();
        return;
      }
      /* §7.4：同时只允许一个 popover —— 开历史面板前先收起其余浮层 */
      if (Overlay && typeof Overlay.closeAll === "function") Overlay.closeAll();
      if (!p2History) {
        p2History = el("div", "p2__history");
        p2History.setAttribute("role", "listbox");
        p2History.setAttribute("aria-label", "历史记录");
        p2History.appendChild(el("div", "p2__history-empty", "暂无历史记录"));
        p2InputWrap.appendChild(p2History);
      }
      p2History.hidden = false;
      p2HistoryBtn.setAttribute("aria-expanded", "true");
    });

    document.addEventListener("click", function (e) {
      if (!p2History || p2History.hidden) return;
      if (p2History.contains(e.target) || p2HistoryBtn.contains(e.target)) return;
      closeHistory();
    });

    document.addEventListener("keydown", function (e) {
      if (e.key !== "Escape") return;
      if (p2History && !p2History.hidden) {
        closeHistory();
        e.stopPropagation();
      }
    });

    p2PeerInput.addEventListener("input", updateConnectState);
    p2PeerInput.addEventListener("keydown", function (e) {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter" && !p2Connect.disabled) {
        e.preventDefault();
        p2Connect.click();
      }
    });

    /* 连接：Tauri 内走设备码或 parse_connect_target + 可选密码弹窗 + open_session（由后端成功后开会话窗）；
     * 浏览器预览保持 mock Toast（§6 P2）。 */
    p2Connect.addEventListener("click", function () {
      if (p2Connect.disabled) return;
      if (IS_TAURI) {
        var target = p2PeerInput.value.trim();
        connectToTarget(target, { watchOnly: false, promptPassword: true });
        return;
      }
      toast("功能开发中");
    });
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

  /* ── P3 全部设备（§6 P3）───────────────────────────────────── */
  var p3Groups = $("#p3Groups");
  var p3Empty = $("#p3Empty");

  function buildP3Group(key, title, list) {
    var group = el("div", "p3__group");
    if (state.p3Collapsed[key]) group.classList.add("is-collapsed");

    var head = el("button", "p3__group-head");
    head.type = "button";
    head.setAttribute("aria-expanded", state.p3Collapsed[key] ? "false" : "true");

    var chev = el("span", "p3__group-head-icon");
    chev.appendChild(useIcon("chevron-down", 16));
    head.appendChild(chev);

    head.appendChild(el("span", "p3__group-title", title));
    head.appendChild(el("span", "p3__group-count", String(list.length)));

    head.addEventListener("click", function () {
      state.p3Collapsed[key] = !state.p3Collapsed[key];
      group.classList.toggle("is-collapsed", state.p3Collapsed[key]);
      head.setAttribute("aria-expanded", state.p3Collapsed[key] ? "false" : "true");
    });
    group.appendChild(head);

    var rows = el("div", "p3__rows");
    list.forEach(function (device) {
      rows.appendChild(buildP3Row(device));
    });
    group.appendChild(rows);
    return group;
  }

  function buildP3Row(device) {
    var rcDisabled = isRemoteControlDisabled(device);
    var showDesktopRcDisabled = rcDisabled && !isMobileDevice(device);
    var canEnterControl = canEnterDeviceControlPage(device);
    var rowCls = "p3__row";
    if (!canEnterControl) rowCls += " p3__row--info-only";
    if (showDesktopRcDisabled) rowCls += " p3__row--rc-disabled";

    var row = el("div", rowCls);
    row.setAttribute("role", "button");
    row.tabIndex = 0;
    row.setAttribute("aria-label", device.name);

    var icon = el("span", "p3__icon");
    var iconSpec = p3IconSpec(device);
    icon.appendChild(useIcon(iconSpec.name, 20, iconSpec.filled));
    row.appendChild(icon);

    var ident = el("span", "p3__ident");
    ident.appendChild(el("span", "dot " + (device.online ? "dot--online" : "dot--offline")));
    ident.appendChild(el("span", "p3__name", device.name));
    if (device.isLocal) {
      ident.appendChild(el("span", "pill pill--local", "本机"));
    }
    if (showDesktopRcDisabled) {
      ident.appendChild(el("span", "pill pill--warning p3__rc-off-pill", "未开启远控"));
    }
    row.appendChild(ident);

    var actions = el("span", "p3__actions");

    var infoBtn = el("button", "rc-btn rc-btn--ghost p3__row-btn p3__info-btn");
    infoBtn.type = "button";
    infoBtn.setAttribute("aria-label", "设备信息");
    infoBtn.title = "设备信息";
    infoBtn.appendChild(useIcon("info", 16));
    infoBtn.addEventListener("click", function (e) {
      e.stopPropagation();
      openDeviceInfoModal(device);
    });
    actions.appendChild(infoBtn);

    if (canEnterControl) {
      var enterBtn = el("button", "rc-btn rc-btn--ghost p3__row-btn p3__enter-btn");
      enterBtn.type = "button";
      enterBtn.setAttribute("aria-label", "进入设备");
      enterBtn.title = "进入设备";
      enterBtn.appendChild(useIcon("chevron-right", 16));
      enterBtn.addEventListener("click", function (e) {
        e.stopPropagation();
        selectDevice(device.id, "p1");
      });
      actions.appendChild(enterBtn);
    }

    row.appendChild(actions);

    if (device.isMine) {
      row.addEventListener("contextmenu", function (e) {
        e.preventDefault();
        openDeviceContextMenu(e.clientX, e.clientY, device);
      });
    }

    var handleRowActivate = function () {
      if (canEnterControl) {
        selectDevice(device.id, "p1");
        return;
      }
      if (showDesktopRcDisabled) {
        toast("设备「" + device.name + "」未开启允许远程控制，请先在设备端开启");
      }
      openDeviceInfoModal(device);
    };
    row.addEventListener("click", handleRowActivate);
    row.addEventListener("keydown", function (e) {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        handleRowActivate();
      }
    });

    return row;
  }

  function renderP3() {
    p3Groups.textContent = "";
    if (IS_TAURI) {
      var computers = [];
      var mobiles = [];
      state.myDevices.forEach(function (d) {
        if (d.group === "mobiles") mobiles.push(d);
        else computers.push(d);
      });
      var totalMine = state.myDevices.length;
      p3Empty.hidden = totalMine > 0;
      if (totalMine === 0) return;
      if (computers.length > 0) {
        p3Groups.appendChild(buildP3Group("computers", "电脑", computers));
      }
      if (mobiles.length > 0) {
        p3Groups.appendChild(buildP3Group("mobiles", "手机/平板", mobiles));
      }
      return;
    }

    var total = MOCK.p3.computers.length + MOCK.p3.mobiles.length;

    /* §7.2 无设备空态：40px monitor-smartphone + 「暂无设备」+ 开始协助 */
    p3Empty.hidden = total > 0;

    if (total === 0) return;

    p3Groups.appendChild(buildP3Group("computers", "电脑", MOCK.p3.computers));
    p3Groups.appendChild(buildP3Group("mobiles", "手机/平板", MOCK.p3.mobiles));
  }

  function wireP3() {
    $("#p3EmptyAssist").addEventListener("click", function () {
      go("p2", "assist");
    });
  }

  /* ── 权限引导横幅 & 双阶强门禁控制器（仅 IS_TAURI 激活）──────── */
  var permBanner = $("#permBanner");
  var permBannerText = $("#permBannerText");
  var btnGrantPerms = $("#btnGrantPerms");
  var btnRecheckPerms = $("#btnRecheckPerms");
  var btnDismissPerms = $("#btnDismissPerms");
  var updateRestartBanner = $("#updateRestartBanner");
  var updateRestartBannerText = $("#updateRestartBannerText");
  var btnRestartForUpdate = $("#btnRestartForUpdate");
  var btnDismissUpdateRestart = $("#btnDismissUpdateRestart");
  var lastPermSnapshot = null;

  function checkAndRenderPermBanner() {
    if (!IS_TAURI || !permBanner || typeof Bridge.checkPermissions !== "function") return;
    if (!state.gateStatus || state.gateStatus.gate !== "authenticated") {
      permBanner.hidden = true;
      return;
    }
    Bridge.checkPermissions()
      .then(function (perms) {
        lastPermSnapshot = perms;
        if (!perms || !perms.platformSupported || perms.hostReady || state.permBannerDismissed) {
          permBanner.hidden = true;
          return;
        }
        var missing = Array.isArray(perms.missingRequired) && perms.missingRequired.length > 0
          ? perms.missingRequired.join("、")
          : "屏幕录制、辅助功能";
        if (permBannerText) {
          permBannerText.textContent =
            "本机 macOS 缺少「" + missing + "」权限，作为被控端暂无法共享本机画面或接收键鼠输入";
        }
        permBanner.hidden = false;
      })
      .catch(function () {});
  }

  function wirePermBanner() {
    if (btnGrantPerms) {
      btnGrantPerms.addEventListener("click", function () {
        var openModalWith = function (perms) {
          openPermissionModal(perms, { enableHostOnReady: false });
        };
        if (lastPermSnapshot) {
          openModalWith(lastPermSnapshot);
          return;
        }
        Bridge.checkPermissions().then(openModalWith).catch(function (err) {
          toast("检查权限失败：" + err);
        });
      });
    }
    if (btnRecheckPerms) {
      btnRecheckPerms.addEventListener("click", function () {
        state.permBannerDismissed = false;
        checkAndRenderPermBanner();
      });
    }
    if (btnDismissPerms) {
      btnDismissPerms.addEventListener("click", function () {
        state.permBannerDismissed = true;
        if (permBanner) permBanner.hidden = true;
      });
    }
    if (btnRestartForUpdate) {
      btnRestartForUpdate.addEventListener("click", function () {
        if (!IS_TAURI || typeof Bridge.restartAppForUpdate !== "function") return;
        btnRestartForUpdate.disabled = true;
        btnRestartForUpdate.textContent = "正在重启…";
        Bridge.restartAppForUpdate().catch(function (err) {
          btnRestartForUpdate.disabled = false;
          btnRestartForUpdate.textContent = "立即重启";
          toast("重启应用失败：" + err);
        });
      });
    }
    if (btnDismissUpdateRestart) {
      btnDismissUpdateRestart.addEventListener("click", function () {
        if (updateRestartBanner) updateRestartBanner.hidden = true;
      });
    }
  }

  function showUpdateRestartBanner(payload) {
    var ver = payload && payload.latestVersion ? String(payload.latestVersion).trim() : "";
    var msg = ver
      ? "应用已在后台更新至 v" + ver + "，当前远控结束后重启即可生效"
      : "应用已在后台更新至新版，当前远控结束后重启即可生效";
    if (updateRestartBannerText) {
      updateRestartBannerText.textContent = msg;
    }
    if (btnRestartForUpdate) {
      btnRestartForUpdate.disabled = false;
      btnRestartForUpdate.textContent = "立即重启";
    }
    if (updateRestartBanner) {
      updateRestartBanner.hidden = false;
    }
    toast(msg);
  }

  var gateOverlay = $("#gateOverlay");
  var gateTitle = $("#gateTitle");
  var gateSubtitle = $("#gateSubtitle");
  var gateStepLoading = $("#gateStepLoading");
  var gateStepServer = $("#gateStepServer");
  var gateStepAuth = $("#gateStepAuth");
  var gateStepPasswordChange = $("#gateStepPasswordChange");
  var gateServerHost = $("#gateServerHost");
  var gateAdvToggle = $("#gateAdvToggle");
  var gateAdvPanel = $("#gateAdvPanel");
  var gateUseHttps = $("#gateUseHttps");
  var gateApiPort = $("#gateApiPort");
  var gateSignalPort = $("#gateSignalPort");
  var gateRelayPort = $("#gateRelayPort");
  var gateProbeResult = $("#gateProbeResult");
  var gateProbeBadge = $("#gateProbeBadge");
  var gateProbeMeta = $("#gateProbeMeta");
  var gateCaFingerprint = $("#gateCaFingerprint");
  var gateProbeReg = $("#gateProbeReg");
  var gateServerError = $("#gateServerError");
  var gateBackToLoginBtn = $("#gateBackToLoginBtn");
  var gateProbeBtn = $("#gateProbeBtn");
  var gateConfirmServerBtn = $("#gateConfirmServerBtn");
  var gateServerSummary = $("#gateServerSummary");
  var gateChangeServerBtn = $("#gateChangeServerBtn");
  var gateTabLogin = $("#gateTabLogin");
  var gateTabRegister = $("#gateTabRegister");
  var gateRegDisabledNotice = $("#gateRegDisabledNotice");
  var gateLoginForm = $("#gateLoginForm");
  var gateLoginEmail = $("#gateLoginEmail");
  var gateLoginPassword = $("#gateLoginPassword");
  var gateLoginError = $("#gateLoginError");
  var gateLoginBtn = $("#gateLoginBtn");
  var gateRegForm = $("#gateRegForm");
  var gateRegEmail = $("#gateRegEmail");
  var gateRegName = $("#gateRegName");
  var gateRegPassword = $("#gateRegPassword");
  var gateRegConfirm = $("#gateRegConfirm");
  var gateRegError = $("#gateRegError");
  var gateRegBtn = $("#gateRegBtn");
  var gateCpForm = $("#gateCpForm");
  var gateCpCurrent = $("#gateCpCurrent");
  var gateCpNew = $("#gateCpNew");
  var gateCpConfirm = $("#gateCpConfirm");
  var gateCpError = $("#gateCpError");
  var gateCpLogoutBtn = $("#gateCpLogoutBtn");
  var gateCpSubmitBtn = $("#gateCpSubmitBtn");

  var gateLastProbe = null;
  var gateServerViewOverride = false;
  var gateAuthedInitialized = false;

  function setGateError(elErr, msg) {
    if (!elErr) return;
    if (window.RCErrorDisplay) {
      var ui = window.RCErrorDisplay.extractUiError(msg);
      if (ui) {
        elErr.classList.add("gate-error--structured");
        window.RCErrorDisplay.renderInline(elErr, ui);
        return;
      }
    }
    elErr.classList.remove("gate-error--structured");
    var text = msg ? String(msg).trim() : "";
    elErr.textContent = text;
    elErr.hidden = !text;
  }

  function showGateStep(stepName) {
    if (gateStepLoading) gateStepLoading.hidden = stepName !== "loading";
    if (gateStepServer) gateStepServer.hidden = stepName !== "server";
    if (gateStepAuth) gateStepAuth.hidden = stepName !== "auth";
    if (gateStepPasswordChange) gateStepPasswordChange.hidden = stepName !== "cp";

    if (stepName === "loading") {
      if (gateTitle) gateTitle.textContent = "正在启动 RabbitControl";
      if (gateSubtitle) gateSubtitle.textContent = "正在检查服务器锚定与账号会话状态…";
    } else if (stepName === "server") {
      if (gateTitle) gateTitle.textContent = "连接 RabbitControl 服务器";
      if (gateSubtitle) gateSubtitle.textContent = "首次使用请填写服务器地址并验证 CA 指纹";
    } else if (stepName === "auth") {
      if (gateTitle) gateTitle.textContent = "登录 RabbitControl";
      if (gateSubtitle) gateSubtitle.textContent = "登录后将自动签发 mTLS 设备证书并同步您的设备";
    } else if (stepName === "cp") {
      if (gateTitle) gateTitle.textContent = "首次登录修改密码";
      if (gateSubtitle) gateSubtitle.textContent = "请为您的账号设置新密码以完成安全激活";
    }
  }

  function setAuthMode(mode) {
    var isReg = mode === "register";
    if (gateTabLogin) {
      gateTabLogin.classList.toggle("is-active", !isReg);
      gateTabLogin.setAttribute("aria-selected", !isReg ? "true" : "false");
    }
    if (gateTabRegister) {
      gateTabRegister.classList.toggle("is-active", isReg);
      gateTabRegister.setAttribute("aria-selected", isReg ? "true" : "false");
    }
    if (gateLoginForm) gateLoginForm.hidden = isReg;
    if (gateRegForm) gateRegForm.hidden = !isReg;
    setGateError(gateLoginError, "");
    setGateError(gateRegError, "");
  }

  function syncOverlayAccountFromGate(snap) {
    if (!Overlay || typeof Overlay.setAccount !== "function") return;
    if (!snap || !snap.user) {
      Overlay.setAccount(null);
      return;
    }
    Overlay.setAccount({
      id: snap.user.id,
      email: snap.user.email,
      displayName: snap.user.displayName || snap.user.email,
      role: snap.user.role,
      certIssued: Boolean(snap.certStatus && snap.certStatus.issued),
      certSerialHex: snap.certStatus && snap.certStatus.serialHex,
      certExpiresAtUnixSec: snap.certStatus && snap.certStatus.expiresAtUnixSec
    });
  }

  function syncRegistrationVisibility(allowReg) {
    var allowed = allowReg !== false;
    if (gateTabRegister) gateTabRegister.hidden = !allowed;
    if (gateRegDisabledNotice) gateRegDisabledNotice.hidden = allowed;
    if (!allowed) setAuthMode("login");
  }

  function applyGateStatus(snap) {
    if (!IS_TAURI || !snap) return;
    state.gateStatus = snap;
    syncOverlayAccountFromGate(snap);

    if (snap.gate === "authenticated") {
      gateServerViewOverride = false;
      if (gateOverlay) gateOverlay.hidden = true;
      if (!gateAuthedInitialized) {
        gateAuthedInitialized = true;
        refreshHostStatus();
        if (typeof Bridge.getServerConfig === "function") {
          Bridge.getServerConfig().then(applyServerStatus).catch(function () {});
        }
        if (typeof Bridge.getDeviceSnapshots === "function") {
          Bridge.getDeviceSnapshots().then(applyDeviceSnapshots).catch(function () {});
        }
        if (typeof Bridge.getActiveSessionInfo === "function") {
          Bridge.getActiveSessionInfo().then(applyActiveSessionState).catch(function () {});
        }
      }
      refreshMyDevices(true);
      if (window.RCLocalControlled) window.RCLocalControlled.refresh();
      runSilentUpdateCheckOnce();
      checkAndRenderPermBanner();
      runStartupPermissionCheckOnce();
      return;
    }

    gateAuthedInitialized = false;
    if (window.RCLocalControlled) window.RCLocalControlled.clear();
    closeModal();
    closeDeviceContextMenu();
    if (Overlay && typeof Overlay.closeAll === "function") Overlay.closeAll();
    state.myDevices = [];
    paintSidebarRows();
    if (permBanner) permBanner.hidden = true;
    if (gateOverlay) gateOverlay.hidden = false;

    if (snap.gate === "unconfigured" || gateServerViewOverride) {
      if (gateServerHost && snap.serverHost && !gateServerHost.value) {
        gateServerHost.value = snap.serverHost;
      }
      if (gateApiPort && snap.apiPort) gateApiPort.value = String(snap.apiPort);
      if (gateSignalPort && snap.signalPort) gateSignalPort.value = String(snap.signalPort);
      if (gateRelayPort && snap.relayPort) gateRelayPort.value = String(snap.relayPort);
      if (gateUseHttps && typeof snap.useHttps === "boolean") {
        gateUseHttps.checked = snap.useHttps;
      }
      if (gateBackToLoginBtn) {
        gateBackToLoginBtn.hidden = !snap.serverConfigured;
      }
      showGateStep("server");
      return;
    }

    if (snap.gate === "password_change_required") {
      setGateError(gateCpError, "");
      showGateStep("cp");
      return;
    }

    // Unauthenticated
    if (gateServerSummary) {
      var scheme = snap.useHttps ? "https://" : "http://";
      gateServerSummary.textContent = "服务器：" + scheme + (snap.serverHost || "--") + ":" + (snap.apiPort || 21118);
    }
    syncRegistrationVisibility(snap.allowRegistration);
    showGateStep("auth");
    if (typeof Bridge.fetchAuthConfig === "function") {
      Bridge.fetchAuthConfig()
        .then(function (cfg) {
          if (cfg && typeof cfg.allowRegistration === "boolean") {
            syncRegistrationVisibility(cfg.allowRegistration);
          }
        })
        .catch(function () {});
    }
  }

  function refreshGateStatus() {
    if (!IS_TAURI || typeof Bridge.getGateStatus !== "function") {
      return Promise.resolve();
    }
    return Bridge.getGateStatus()
      .then(applyGateStatus)
      .catch(function () {});
  }

  function wireGateOverlay() {
    if (!IS_TAURI || !gateOverlay) return;

    Array.prototype.forEach.call(
      gateOverlay.querySelectorAll("[data-pw-toggle]"),
      function (btn) {
        btn.addEventListener("click", function () {
          var targetId = btn.getAttribute("data-pw-toggle");
          var input = targetId ? document.getElementById(targetId) : null;
          if (!input) return;
          var nextShow = input.type === "password";
          input.type = nextShow ? "text" : "password";
          var use = btn.querySelector("use");
          if (use) {
            var href = nextShow ? "#i-eye" : "#i-eye-off";
            use.setAttribute("href", href);
            use.setAttributeNS("http://www.w3.org/1999/xlink", "xlink:href", href);
          }
          btn.setAttribute("aria-label", nextShow ? "隐藏密码" : "显示密码");
        });
      }
    );

    if (gateAdvToggle && gateAdvPanel) {
      gateAdvToggle.addEventListener("click", function () {
        var nextHidden = !gateAdvPanel.hidden;
        gateAdvPanel.hidden = nextHidden;
        gateAdvToggle.setAttribute("aria-expanded", nextHidden ? "false" : "true");
      });
    }

    function invalidateProbe() {
      gateLastProbe = null;
      if (gateProbeResult) gateProbeResult.hidden = true;
      setGateError(gateServerError, "");
    }

    function renderGateProbeResult(res) {
      gateLastProbe = res;
      if (gateProbeResult) gateProbeResult.hidden = false;
      if (gateProbeBadge) gateProbeBadge.textContent = res.status === "ok" ? "连接正常" : res.status;
      if (gateProbeMeta) {
        gateProbeMeta.textContent =
          (res.version ? "v" + res.version + " · " : "") + res.latencyMs + " ms";
      }
      if (gateCaFingerprint) {
        gateCaFingerprint.textContent =
          res.caFingerprintSha256 || res.tlsLeafFingerprintSha256 || "未启用 TLS（明文 HTTP）";
      }
      if (gateProbeReg) {
        gateProbeReg.textContent = res.allowRegistration
          ? "注册策略：开放自助注册"
          : "注册策略：管理员已关闭自助注册";
      }
    }

    [gateServerHost, gateApiPort, gateSignalPort, gateRelayPort, gateUseHttps].forEach(function (inp) {
      if (!inp) return;
      inp.addEventListener("input", invalidateProbe);
      inp.addEventListener("change", invalidateProbe);
    });

    function parseGatePort(input, fallback) {
      var raw = String((input && input.value) || "").trim();
      if (!raw) return fallback;
      if (!/^\d+$/.test(raw)) return null;
      var num = Number(raw);
      if (!Number.isInteger(num) || num < 1 || num > 65535) return null;
      return num;
    }

    function readGateServerForm() {
      var host = gateServerHost ? gateServerHost.value.trim() : "";
      if (!host) {
        setGateError(gateServerError, "请输入服务器域名或 IP 地址");
        if (gateServerHost) gateServerHost.focus();
        return null;
      }
      var apiPort = parseGatePort(gateApiPort, 21118);
      var signalPort = parseGatePort(gateSignalPort, 21116);
      var relayPort = parseGatePort(gateRelayPort, 21117);
      if (apiPort === null || signalPort === null || relayPort === null) {
        setGateError(gateServerError, "端口必须为 1–65535 的整数");
        return null;
      }
      return {
        serverHost: host,
        apiPort: apiPort,
        signalPort: signalPort,
        relayPort: relayPort,
        useHttps: Boolean(gateUseHttps && gateUseHttps.checked)
      };
    }

    if (gateProbeBtn) {
      gateProbeBtn.addEventListener("click", function () {
        var form = readGateServerForm();
        if (!form) return;
        setGateError(gateServerError, "");
        gateProbeBtn.disabled = true;
        gateProbeBtn.textContent = "检测中…";
        Bridge.probeAndSaveServer({
          serverHost: form.serverHost,
          apiPort: form.apiPort,
          signalPort: form.signalPort,
          relayPort: form.relayPort,
          useHttps: form.useHttps,
          save: false
        })
          .then(function (res) {
            renderGateProbeResult(res);
          })
          .catch(function (err) {
            invalidateProbe();
            setGateError(gateServerError, err || "连接服务器失败");
          })
          .then(function () {
            gateProbeBtn.disabled = false;
            gateProbeBtn.textContent = "检测连接";
          });
      });
    }

    if (gateConfirmServerBtn) {
      gateConfirmServerBtn.addEventListener("click", function () {
        var form = readGateServerForm();
        if (!form) return;
        setGateError(gateServerError, "");
        gateConfirmServerBtn.disabled = true;
        if (gateProbeBtn) gateProbeBtn.disabled = true;

        var savePromise;
        if (gateLastProbe) {
          gateConfirmServerBtn.textContent = "保存中…";
          savePromise = Bridge.probeAndSaveServer({
            serverHost: form.serverHost,
            apiPort: form.apiPort,
            signalPort: form.signalPort,
            relayPort: form.relayPort,
            useHttps: form.useHttps,
            expectedCaFingerprintSha256: gateLastProbe.caFingerprintSha256 || null,
            save: true
          });
        } else {
          gateConfirmServerBtn.textContent = "检测并保存中…";
          savePromise = Bridge.probeAndSaveServer({
            serverHost: form.serverHost,
            apiPort: form.apiPort,
            signalPort: form.signalPort,
            relayPort: form.relayPort,
            useHttps: form.useHttps,
            save: false
          }).then(function (probe) {
            renderGateProbeResult(probe);
            gateConfirmServerBtn.textContent = "保存中…";
            return Bridge.probeAndSaveServer({
              serverHost: form.serverHost,
              apiPort: form.apiPort,
              signalPort: form.signalPort,
              relayPort: form.relayPort,
              useHttps: form.useHttps,
              expectedCaFingerprintSha256: probe && probe.caFingerprintSha256 ? probe.caFingerprintSha256 : null,
              save: true
            });
          });
        }

        savePromise
          .then(function (res) {
            gateServerViewOverride = false;
            if (res && res.gateStatus) {
              applyGateStatus(res.gateStatus);
            } else {
              refreshGateStatus();
            }
          })
          .catch(function (err) {
            invalidateProbe();
            setGateError(gateServerError, err || "连接或保存服务器失败");
          })
          .then(function () {
            gateConfirmServerBtn.disabled = false;
            gateConfirmServerBtn.textContent = "确认并进入登录";
            if (gateProbeBtn) gateProbeBtn.disabled = false;
          });
      });
    }

    if (gateBackToLoginBtn) {
      gateBackToLoginBtn.addEventListener("click", function () {
        gateServerViewOverride = false;
        if (state.gateStatus) applyGateStatus(state.gateStatus);
      });
    }

    if (gateChangeServerBtn) {
      gateChangeServerBtn.addEventListener("click", function () {
        gateServerViewOverride = true;
        if (state.gateStatus) applyGateStatus(state.gateStatus);
      });
    }

    if (gateTabLogin) {
      gateTabLogin.addEventListener("click", function () {
        setAuthMode("login");
      });
    }
    if (gateTabRegister) {
      gateTabRegister.addEventListener("click", function () {
        setAuthMode("register");
      });
    }

    if (gateLoginForm) {
      gateLoginForm.addEventListener("submit", function (e) {
        e.preventDefault();
        var email = gateLoginEmail ? gateLoginEmail.value.trim() : "";
        var password = gateLoginPassword ? gateLoginPassword.value : "";
        if (!email || !password) {
          setGateError(gateLoginError, "请输入邮箱与密码");
          return;
        }
        setGateError(gateLoginError, "");
        gateLoginBtn.disabled = true;
        gateLoginBtn.textContent = "登录中…";
        Bridge.authLogin({ email: email, password: password })
          .then(function (snap) {
            if (gateLoginPassword) gateLoginPassword.value = "";
            applyGateStatus(snap);
            if (snap && snap.gate === "authenticated") {
              toast("登录成功");
            }
          })
          .catch(function (err) {
            setGateError(gateLoginError, err || "登录失败");
          })
          .then(function () {
            gateLoginBtn.disabled = false;
            gateLoginBtn.textContent = "登录";
          });
      });
    }

    if (gateRegForm) {
      gateRegForm.addEventListener("submit", function (e) {
        e.preventDefault();
        var email = gateRegEmail ? gateRegEmail.value.trim() : "";
        var displayName = gateRegName ? gateRegName.value.trim() : "";
        var password = gateRegPassword ? gateRegPassword.value : "";
        var confirm = gateRegConfirm ? gateRegConfirm.value : "";
        if (!email || !password) {
          setGateError(gateRegError, "请输入注册邮箱与密码");
          return;
        }
        if (password.length < 8) {
          setGateError(gateRegError, "密码长度至少需要 8 位字符");
          return;
        }
        if (password !== confirm) {
          setGateError(gateRegError, "两次输入的密码不一致");
          return;
        }
        setGateError(gateRegError, "");
        gateRegBtn.disabled = true;
        gateRegBtn.textContent = "注册中…";
        Bridge.authRegister({
          email: email,
          password: password,
          displayName: displayName || null
        })
          .then(function (snap) {
            if (gateRegPassword) gateRegPassword.value = "";
            if (gateRegConfirm) gateRegConfirm.value = "";
            applyGateStatus(snap);
            if (snap && snap.gate === "authenticated") {
              toast("注册并登录成功");
            }
          })
          .catch(function (err) {
            setGateError(gateRegError, err || "注册失败");
          })
          .then(function () {
            gateRegBtn.disabled = false;
            gateRegBtn.textContent = "注册并登录";
          });
      });
    }

    if (gateCpForm) {
      gateCpForm.addEventListener("submit", function (e) {
        e.preventDefault();
        var cur = gateCpCurrent ? gateCpCurrent.value : "";
        var next = gateCpNew ? gateCpNew.value : "";
        var conf = gateCpConfirm ? gateCpConfirm.value : "";
        if (!cur || !next) {
          setGateError(gateCpError, "请填写当前密码与新密码");
          return;
        }
        if (next.length < 8) {
          setGateError(gateCpError, "新密码至少需要 8 位字符");
          return;
        }
        if (next !== conf) {
          setGateError(gateCpError, "两次输入的新密码不一致");
          return;
        }
        setGateError(gateCpError, "");
        gateCpSubmitBtn.disabled = true;
        gateCpSubmitBtn.textContent = "提交中…";
        Bridge.authChangePassword({ currentPassword: cur, newPassword: next })
          .then(function (snap) {
            if (gateCpCurrent) gateCpCurrent.value = "";
            if (gateCpNew) gateCpNew.value = "";
            if (gateCpConfirm) gateCpConfirm.value = "";
            applyGateStatus(snap);
            toast("密码修改成功，欢迎使用 RabbitControl");
          })
          .catch(function (err) {
            setGateError(gateCpError, err || "修改密码失败");
          })
          .then(function () {
            gateCpSubmitBtn.disabled = false;
            gateCpSubmitBtn.textContent = "确认修改并进入";
          });
      });
    }

    if (gateCpLogoutBtn) {
      gateCpLogoutBtn.addEventListener("click", function () {
        Bridge.authLogout()
          .then(applyGateStatus)
          .catch(function (err) {
            toast("退出登录失败：" + err);
          });
      });
    }
  }

  /* ── 标题栏图标（§5.1：copy 多窗占位 / bell / account / menu）──── */
  function wireTitlebar() {
    $("#btnCopyWindow").addEventListener("click", function () {
      closeHistory();
      toast("功能开发中");
    });
    $("#btnBell").addEventListener("click", function () {
      closeHistory();
      toast("功能开发中");
    });

    /* O1 工具行出口由本页接管（§6 O1：行为同 P1 工具条） */
    if (Overlay) {
      Overlay.onOpenTool = function (tool) {
        openTool(tool);
      };
      Overlay.onOpenSettings = function () {
        openWindow("settings");
      };
      Overlay.onOpenAbout = function () {
        if (IS_TAURI && typeof Bridge.getAppInfo === "function") {
          Bridge.getAppInfo()
            .then(function (info) {
              Overlay.openAbout(info);
            })
            .catch(function () {
              Overlay.openAbout(null);
            });
          return;
        }
        Overlay.openAbout(null);
      };
      Overlay.onChangePassword = function () {
        if (!IS_TAURI) {
          toast("功能开发中");
          return;
        }
        openChangePasswordModal();
      };
      Overlay.onLogout = function () {
        if (!IS_TAURI || typeof Bridge.authLogout !== "function") {
          toast("已退出登录（mock）");
          return;
        }
        Bridge.authLogout()
          .then(function (snap) {
            applyGateStatus(snap);
            toast("已退出登录");
          })
          .catch(function (err) {
            toast("退出登录失败：" + err);
          });
      };
      Overlay.toastHost = document.body;
    }
  }

  /* ── 启动（§2 初始状态）─────────────────────────────────────── */
  /* 直达预览：index.html#p1 / #p2 / #p3 / #favorites（file:// 直接打开亦可），
   * 便于逐屏验收；不带 hash 时按 §2 初始状态落到 P1。 */
  function applyHashRoute() {
    var h = (window.location.hash || "").replace(/^#/, "");
    if (h === "p1" || h === "device") {
      go("p1");
      return true;
    }
    if (h === "p2" || h === "assist") {
      go("p2", "assist");
      return true;
    }
    if (h === "p3" || h === "all") {
      go("p3", "all");
      return true;
    }
    if (h === "favorites") {
      go("p3", "favorites");
      return true;
    }
    return false;
  }

  function boot() {
    /* Tauri 真窗口：原生标题栏（titleBarStyle: Overlay）已提供交通灯，
     * 打 .is-tauri 让自绘交通灯隐藏（overlay.css），浏览器预览时保留以便比对设计稿。 */
    if (window.__TAURI_INTERNALS__ || window.__TAURI__) {
      document.body.classList.add("is-tauri");
    }

    wireTitlebar();
    wireSidebarGroups();
    wireP1();
    wireP2();
    wireP3();
    wirePermBanner();
    wireGateOverlay();
    if (window.RCLocalControlled) window.RCLocalControlled.init();
    renderSidebar();

    if (IS_TAURI) {
      /* 真实桌面端：启动期间激活门禁加载态，待 getGateStatus() 回填后决定解锁主界面或显示门禁 1/2 */
      if (gateOverlay) {
        gateOverlay.hidden = false;
        showGateStep("loading");
      }
      if (pages.p2) pages.p2.classList.add("is-booting");
      state.allowAssist = false;
      if (p2Allow) p2Allow.checked = false;
      state.deviceId = null;
      state.sidebarKey = "all";
      go("p3", "all");
      renderP2DeviceId();
    } else {
      /* 浏览器静态预览：默认开启远程协助并选中 yii's MacBook Pro → P1（08 §2） */
      if (gateOverlay) gateOverlay.hidden = true;
      state.allowAssist = true;
      if (p2Allow) p2Allow.checked = true;
      state.deviceId = MOCK.defaultDeviceId;
      state.sidebarKey = "device:" + MOCK.defaultDeviceId;
      go("p1");
    }

    renderP2Body();
    renderP2Code();
    renderP2SessionBar();
    updateConnectState();

    if (IS_TAURI) {
      var finishBootSync = function () {
        if (!pages.p2 || !pages.p2.classList.contains("is-booting")) return;
        window.requestAnimationFrame(function () {
          if (pages.p2) pages.p2.classList.remove("is-booting");
        });
      };
      window.setTimeout(finishBootSync, 350);

      if (typeof Bridge.onGateStatus === "function") {
        Bridge.onGateStatus(applyGateStatus);
      }
      refreshGateStatus().then(finishBootSync, finishBootSync);

      if (Overlay && typeof Overlay.applyClientLockStatus === "function") {
        var syncLockControlledBanner = function (st) {
          if (!window.RCLocalControlled) return;
          if (st && st.locked) window.RCLocalControlled.clear();
          else if (state.gateStatus && state.gateStatus.gate === "authenticated") window.RCLocalControlled.refresh();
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
                toast("macOS 系统权限已全部授权");
                checkAndRenderPermBanner();
                return;
              }
              openPermissionModal(perms, { enableHostOnReady: false, startup: false });
            })
            .catch(function () {});
        });
      }

      Bridge.onHostUpdate(handleHostUpdate);
      if (typeof Bridge.onServerStatus === "function") {
        Bridge.onServerStatus(applyServerStatus);
      }
      if (typeof Bridge.onDeviceSnapshots === "function") {
        Bridge.onDeviceSnapshots(applyDeviceSnapshots);
      }
      if (typeof Bridge.onActiveSessionState === "function") {
        Bridge.onActiveSessionState(applyActiveSessionState);
      }
      if (typeof Bridge.onUpdateRestartRequired === "function") {
        Bridge.onUpdateRestartRequired(showUpdateRestartBanner);
      }
      if (typeof Bridge.onSessionUpdate === "function") {
        Bridge.onSessionUpdate(function (upd) {
          if (!upd || !upd.kind) return;
          var data = upd.data || {};
          if (upd.kind === "tool_permissions_updated") {
            if (state.activeSession && state.activeSession.active) {
              state.activeSession.toolPermissions = normalizeToolPermissions(data);
              syncP1ToolPermissions();
            }
            return;
          }
          if (upd.kind === "tool_permission_denied") {
            var deniedUi = data.ui_error || data.uiError || null;
            if (data.channel === 1 && state.activeSession && state.activeSession.active) {
              if (!state.activeSession.toolPermissions) {
                state.activeSession.toolPermissions = normalizeToolPermissions(null);
              }
              state.activeSession.toolPermissions.allowFileTransfer = false;
              syncP1ToolPermissions();
            }
            if (window.RCErrorDisplay && deniedUi) {
              window.RCErrorDisplay.showToast(deniedUi, { toastFn: toast });
            } else {
              var chName = window.RCErrorDisplay
                ? window.RCErrorDisplay.channelLabel(data.channel)
                : "远程工具";
              toast("被控端已禁止本次远程协助使用" + chName);
            }
            return;
          }
          if (upd.kind === "disconnected") {
            if (data.preempted) {
              markFailureToastShown();
              toast("当前连接已被其他设备接管");
            }
            return;
          }
          if (upd.kind !== "ended") return;
          if (state.activeSession) {
            state.activeSession.toolPermissions = normalizeToolPermissions(null);
            syncP1ToolPermissions();
          }
          if (activeMainRemoteUpdate) return;
          var endedUi = window.RCErrorDisplay
            ? window.RCErrorDisplay.extractUiError(data)
            : null;
          var reason =
            (endedUi && endedUi.message) ||
            (data.reason ? String(data.reason) : "");
          var rawReason = data.reason ? String(data.reason) : reason;
          var recoverable = Boolean(data.recoverable);
          var isDesktopSession = Boolean(
            (state.activeSession && state.activeSession.mediaActive) || lastActiveWasDesktop
          );
          if (endedUi && endedUi.code === "signal.target_in_session") {
            return;
          }
          if (
            !recoverable &&
            !isDesktopSession &&
            !hasRecentFailureToast() &&
            reason &&
            rawReason !== "用户主动断开" &&
            rawReason !== "已主动断开远控会话"
          ) {
            markFailureToastShown();
            if (window.RCErrorDisplay && endedUi) {
              window.RCErrorDisplay.showToast(endedUi, { toastFn: toast });
            } else {
              toast("连接失败：" + reason);
            }
          }
        });
      }
      if (typeof Bridge.onDeviceStatusChanged === "function") {
        Bridge.onDeviceStatusChanged(applyDeviceStatusChanged);
      }
      if (typeof Bridge.onDeviceWolChanged === "function") {
        Bridge.onDeviceWolChanged(applyDeviceWolChanged);
      }
      if (typeof Bridge.onDeviceControlState === "function") {
        Bridge.onDeviceControlState(applyDeviceControlStateChanged);
      }
      if (typeof Bridge.onAuthKicked === "function") {
        Bridge.onAuthKicked(function (payload) {
          var kickedUi =
            (payload && (payload.uiError || payload.ui_error)) || null;
          var reason = (payload && payload.reason) || "请重新登录";
          if (window.RCErrorDisplay && kickedUi) {
            window.RCErrorDisplay.present(kickedUi, {
              toastFn: toast,
              onAction: function (action) {
                if (action === "relogin") refreshGateStatus();
              }
            });
          } else {
            toast("账号会话已强制注销：" + reason);
          }
          refreshGateStatus();
        });
      }

      if (typeof Bridge.onDockConnectDevice === "function") {
        Bridge.onDockConnectDevice(function (payload) {
          if (!payload || !payload.target) return;
          var target = String(payload.target);
          var name = payload.name ? String(payload.name) : "";
          var alreadyActive = hasActiveSessionForDevice({
            addr: target,
            deviceId: target,
            name: name
          });
          if (alreadyActive) {
            if (state.activeSession && state.activeSession.mediaActive) {
              focusSessionWindow();
            } else {
              launchSessionWithTarget(
                target,
                false,
                null,
                name || (state.activeSession && state.activeSession.deviceName) || null,
                false
              );
            }
            return;
          }
          connectToTarget(target, {
            watchOnly: false,
            promptPassword: Boolean(payload.requiresPassword),
            displayName: name || undefined
          });
        });
      }
    }

    applyHashRoute();
    window.addEventListener("hashchange", applyHashRoute);
    if (IS_TAURI) {
      var handleForegroundResume = function () {
        if (document.hidden) return;
        if (!state.gateStatus || state.gateStatus.gate !== "authenticated") return;
        refreshMyDevicesIfStale();
        runSilentUpdateCheckIfStale(false);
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
