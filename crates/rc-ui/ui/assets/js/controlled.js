/* controlled.js —— 「本机被控中」独立悬浮状态窗口交互逻辑
 *
 * 纪律：
 *   - 禁止 HTML 字符串拼接注入，全部 DOM 均通过 createElement + textContent 安全构建；
 *   - 兼容 snake_case 与 camelCase 字段命名；
 *   - 支持展开态与紧凑悬浮胶囊收起态无缝切换，按 connectedAtMs 实时每秒刷新计时。
 */
(function (root) {
  "use strict";

  var Bridge = root.RCBridge || {};
  var IS_TAURI = Boolean(Bridge.isTauri);
  var SVG_NS = "http://www.w3.org/2000/svg";

  var shellEl = document.getElementById("ctrl-shell");
  var panelEl = document.getElementById("ctrl-panel");
  var bodyEl = document.getElementById("ctrl-body");
  var subtitleEl = document.getElementById("ctrl-subtitle");
  var totalTimerEl = document.getElementById("ctrl-total-timer");
  var pillTimerEl = document.getElementById("ctrl-pill-timer");
  var collapseBtn = document.getElementById("ctrl-collapse-btn");
  var expandBtn = document.getElementById("ctrl-expand-btn");
  var disconnectAllBtn = document.getElementById("ctrl-disconnect-all");
  var pillDisconnectBtn = document.getElementById("ctrl-pill-disconnect");

  var state = {
    controllers: [],
    collapsed: false,
    busyDisconnect: false,
    timerRefs: []
  };

  function pad2(num) {
    var n = Math.max(0, Math.floor(num));
    return n < 10 ? "0" + n : String(n);
  }

  function formatDuration(connectedAtMs, nowMs) {
    if (typeof connectedAtMs !== "number" || !isFinite(connectedAtMs) || connectedAtMs <= 0) {
      return "00:00:00";
    }
    var diffSec = Math.max(0, Math.floor(((nowMs || Date.now()) - connectedAtMs) / 1000));
    var hours = Math.floor(diffSec / 3600);
    var mins = Math.floor((diffSec % 3600) / 60);
    var secs = diffSec % 60;
    return pad2(hours) + ":" + pad2(mins) + ":" + pad2(secs);
  }

  function normalizeSession(raw) {
    if (!raw || typeof raw !== "object") return null;
    var sessionId = raw.session_id != null ? String(raw.session_id) : (raw.sessionId != null ? String(raw.sessionId) : "");
    var deviceId = raw.controller_device_id != null ? String(raw.controller_device_id) : (raw.controllerDeviceId != null ? String(raw.controllerDeviceId) : "");
    var deviceName = raw.controller_device_name != null ? String(raw.controller_device_name) : (raw.controllerDeviceName != null ? String(raw.controllerDeviceName) : "");
    var os = raw.controller_os != null ? String(raw.controller_os) : (raw.controllerOs != null ? String(raw.controllerOs) : "");
    var isOwner = raw.is_owner !== undefined ? Boolean(raw.is_owner) : Boolean(raw.isOwner);
    var mode = raw.mode != null ? String(raw.mode) : "remote_control";
    var connectedAtMs = Number(raw.connected_at_ms !== undefined ? raw.connected_at_ms : raw.connectedAtMs);
    return {
      sessionId: sessionId,
      deviceId: deviceId,
      deviceName: deviceName || deviceId || "远端控制设备",
      os: os,
      isOwner: isOwner,
      mode: mode,
      connectedAtMs: isFinite(connectedAtMs) && connectedAtMs > 0 ? connectedAtMs : Date.now()
    };
  }

  function normalizeList(payload) {
    var arr = Array.isArray(payload)
      ? payload
      : (payload && Array.isArray(payload.controllers) ? payload.controllers : []);
    var out = [];
    for (var i = 0; i < arr.length; i += 1) {
      var item = normalizeSession(arr[i]);
      if (item) out.push(item);
    }
    return out;
  }

  function modeLabel(mode) {
    if (mode === "watch_only") return "观看模式";
    if (mode === "tools") return "工具连接";
    return "远程控制";
  }

  function osSymbolId(os) {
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

  function createSvgUse(symbolId) {
    var svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("aria-hidden", "true");
    var use = document.createElementNS(SVG_NS, "use");
    use.setAttribute("href", "#" + symbolId);
    svg.appendChild(use);
    return svg;
  }

  function earliestConnectedAtMs(list) {
    if (!list || list.length === 0) return 0;
    var minTs = list[0].connectedAtMs;
    for (var i = 1; i < list.length; i += 1) {
      if (list[i].connectedAtMs < minTs) {
        minTs = list[i].connectedAtMs;
      }
    }
    return minTs;
  }

  function updateTimersOnly() {
    var nowMs = Date.now();
    var minTs = earliestConnectedAtMs(state.controllers);
    var totalStr = formatDuration(minTs, nowMs);
    if (totalTimerEl) totalTimerEl.textContent = totalStr;
    if (pillTimerEl) pillTimerEl.textContent = totalStr;
    for (var i = 0; i < state.timerRefs.length; i += 1) {
      var ref = state.timerRefs[i];
      if (ref && ref.el) {
        ref.el.textContent = ref.prefix + formatDuration(ref.connectedAtMs, nowMs);
      }
    }
  }

  function computeExpandedWindowHeight() {
    if (!panelEl) return 296;
    var rectH = typeof panelEl.getBoundingClientRect === "function"
      ? Math.ceil(panelEl.getBoundingClientRect().height)
      : 0;
    var panelH = Math.max(panelEl.offsetHeight || 0, rectH);
    if (panelH <= 0) return 296;
    return Math.max(200, Math.min(480, panelH + 16));
  }

  function syncWindowSize() {
    if (!IS_TAURI || typeof Bridge.setControlledPanelCollapsed !== "function") return;
    var expandedHeight = state.collapsed ? undefined : computeExpandedWindowHeight();
    Bridge.setControlledPanelCollapsed(state.collapsed, expandedHeight).catch(function () {});
  }

  function clearChildren(node) {
    while (node.firstChild) {
      node.removeChild(node.firstChild);
    }
  }

  function buildCard(session, nowMs) {
    var card = document.createElement("article");
    card.className = "ctrl-item";

    var osBadge = document.createElement("div");
    osBadge.className = "ctrl-item__os";
    osBadge.appendChild(createSvgUse(osSymbolId(session.os)));
    card.appendChild(osBadge);

    var info = document.createElement("div");
    info.className = "ctrl-item__info";

    var nameEl = document.createElement("div");
    nameEl.className = "ctrl-item__name";
    nameEl.textContent = session.deviceName;
    nameEl.title = session.deviceName;
    info.appendChild(nameEl);

    var metaEl = document.createElement("div");
    metaEl.className = "ctrl-item__meta";
    var prefix = modeLabel(session.mode) + " | 连接时长 ";
    metaEl.textContent = prefix + formatDuration(session.connectedAtMs, nowMs);
    info.appendChild(metaEl);

    state.timerRefs.push({
      el: metaEl,
      prefix: prefix,
      connectedAtMs: session.connectedAtMs
    });

    card.appendChild(info);

    var discBtn = document.createElement("button");
    discBtn.type = "button";
    discBtn.className = "ctrl-item__btn";
    discBtn.textContent = "断开远控";
    discBtn.disabled = state.busyDisconnect;
    discBtn.addEventListener("click", function () {
      triggerDisconnect(session.sessionId || null);
    });
    card.appendChild(discBtn);

    return card;
  }

  function buildGroup(titleText, items, nowMs) {
    var group = document.createElement("section");
    group.className = "ctrl-group";

    var heading = document.createElement("h2");
    heading.className = "ctrl-group__title";
    heading.textContent = titleText;
    group.appendChild(heading);

    var listEl = document.createElement("div");
    listEl.className = "ctrl-group__list";
    for (var i = 0; i < items.length; i += 1) {
      listEl.appendChild(buildCard(items[i], nowMs));
    }
    group.appendChild(listEl);

    return group;
  }

  function render() {
    var list = state.controllers;
    var nowMs = Date.now();
    state.timerRefs = [];

    if (subtitleEl) {
      subtitleEl.textContent = "当前有 " + list.length + " 台设备正在控制此电脑";
    }
    if (disconnectAllBtn) {
      disconnectAllBtn.disabled = state.busyDisconnect || list.length === 0;
    }
    if (pillDisconnectBtn) {
      pillDisconnectBtn.disabled = state.busyDisconnect || list.length === 0;
    }
    if (shellEl) {
      shellEl.classList.toggle("is-collapsed", state.collapsed);
    }

    if (bodyEl) {
      clearChildren(bodyEl);
      var ownerItems = [];
      var assistItems = [];
      for (var i = 0; i < list.length; i += 1) {
        if (list[i].isOwner) {
          ownerItems.push(list[i]);
        } else {
          assistItems.push(list[i]);
        }
      }
      if (ownerItems.length > 0) {
        bodyEl.appendChild(buildGroup("本账号设备", ownerItems, nowMs));
      }
      if (assistItems.length > 0) {
        bodyEl.appendChild(buildGroup("远程协助设备", assistItems, nowMs));
      }
      if (ownerItems.length === 0 && assistItems.length === 0) {
        var emptyEl = document.createElement("div");
        emptyEl.className = "ctrl-empty";
        emptyEl.textContent = "当前无活跃远控连接";
        bodyEl.appendChild(emptyEl);
      }
    }

    updateTimersOnly();

    if (!state.collapsed) {
      root.requestAnimationFrame(syncWindowSize);
    }
  }

  function applyControllers(payload) {
    state.controllers = normalizeList(payload);
    state.busyDisconnect = false;
    render();
  }

  function refreshControllers() {
    if (!IS_TAURI || typeof Bridge.getActiveControllers !== "function") {
      return Promise.resolve();
    }
    return Bridge.getActiveControllers()
      .then(function (list) {
        applyControllers(list);
      })
      .catch(function () {});
  }

  function triggerDisconnect(sessionId) {
    if (state.busyDisconnect) return;
    if (!IS_TAURI || typeof Bridge.disconnectActiveControllers !== "function") {
      if (sessionId == null) {
        state.controllers = [];
      } else {
        state.controllers = state.controllers.filter(function (c) {
          return c.sessionId !== sessionId;
        });
      }
      render();
      return;
    }
    state.busyDisconnect = true;
    render();
    Bridge.disconnectActiveControllers(sessionId)
      .catch(function () {})
      .then(function () {
        state.busyDisconnect = false;
        return refreshControllers();
      });
  }

  function setCollapsed(nextCollapsed) {
    state.collapsed = Boolean(nextCollapsed);
    if (shellEl) {
      shellEl.classList.toggle("is-collapsed", state.collapsed);
    }
    if (state.collapsed) {
      syncWindowSize();
    } else {
      root.requestAnimationFrame(syncWindowSize);
    }
  }

  if (collapseBtn) {
    collapseBtn.addEventListener("click", function (ev) {
      ev.stopPropagation();
      setCollapsed(true);
    });
  }
  if (expandBtn) {
    expandBtn.addEventListener("click", function (ev) {
      ev.stopPropagation();
      setCollapsed(false);
    });
  }
  if (disconnectAllBtn) {
    disconnectAllBtn.addEventListener("click", function (ev) {
      ev.stopPropagation();
      triggerDisconnect(null);
    });
  }
  if (pillDisconnectBtn) {
    pillDisconnectBtn.addEventListener("click", function (ev) {
      ev.stopPropagation();
      triggerDisconnect(null);
    });
  }

  if (IS_TAURI) {
    if (typeof Bridge.onControllersChanged === "function") {
      Bridge.onControllersChanged(function (payload) {
        applyControllers(payload);
      });
    }
    refreshControllers();
  } else if (root.location && root.location.search.indexOf("demo=1") !== -1) {
    var now = Date.now();
    applyControllers([
      {
        sessionId: "demo-1",
        controllerDeviceId: "604928235",
        controllerDeviceName: "MacBook Pro (我的设备)",
        controllerOs: "macos",
        isOwner: true,
        mode: "remote_control",
        connectedAtMs: now - 125000
      },
      {
        sessionId: "demo-2",
        controllerDeviceId: "918273645",
        controllerDeviceName: "Windows 办公主机",
        controllerOs: "windows",
        isOwner: false,
        mode: "watch_only",
        connectedAtMs: now - 42000
      }
    ]);
  } else {
    render();
  }

  root.setInterval(updateTimersOnly, 1000);
})(window);
