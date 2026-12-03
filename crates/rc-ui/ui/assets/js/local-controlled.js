/* local-controlled.js —— 主窗口全局「本机被控中」横幅与详情抽屉（纯 DOM API，零 HTML 注入） */
(function (root, factory) {
  "use strict";
  var api = factory(root);
  if (typeof module === "object" && module.exports) {
    module.exports = api;
  } else {
    root.RCLocalControlled = api;
  }
})(
  typeof window !== "undefined"
    ? window
    : typeof globalThis !== "undefined"
      ? globalThis
      : this,
  function (root) {
    "use strict";

    var SVG_NS = "http://www.w3.org/2000/svg";
    var DISCONNECT_FALLBACK_MS = 1500;
    var state = {
      initialized: false,
      authenticated: false,
      expanded: false,
      busyDisconnect: false,
      disconnectSeq: 0,
      disconnectFallbackTimer: null,
      controllers: [],
      timerRefs: [],
      timerId: null
    };

    function getBridge() {
      return root.RCBridge || {};
    }

    function isTauri() {
      return Boolean(getBridge().isTauri);
    }

    function showToast(msg) {
      if (root.RCOverlay && typeof root.RCOverlay.toast === "function") {
        root.RCOverlay.toast(String(msg || ""));
      }
    }

    function clearDisconnectFallback() {
      if (state.disconnectFallbackTimer && typeof root.clearTimeout === "function") {
        root.clearTimeout(state.disconnectFallbackTimer);
      }
      state.disconnectFallbackTimer = null;
    }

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
      var sessionId =
        raw.session_id != null
          ? String(raw.session_id)
          : raw.sessionId != null
            ? String(raw.sessionId)
            : "";
      var deviceId =
        raw.controller_device_id != null
          ? String(raw.controller_device_id)
          : raw.controllerDeviceId != null
            ? String(raw.controllerDeviceId)
            : "";
      var deviceName =
        raw.controller_device_name != null
          ? String(raw.controller_device_name)
          : raw.controllerDeviceName != null
            ? String(raw.controllerDeviceName)
            : "";
      var os =
        raw.controller_os != null
          ? String(raw.controller_os)
          : raw.controllerOs != null
            ? String(raw.controllerOs)
            : "";
      var isOwner =
        raw.is_owner !== undefined ? Boolean(raw.is_owner) : Boolean(raw.isOwner);
      var mode = raw.mode != null ? String(raw.mode) : "remote_control";
      var connectedAtMs = Number(
        raw.connected_at_ms !== undefined ? raw.connected_at_ms : raw.connectedAtMs
      );
      return {
        sessionId: sessionId,
        deviceId: deviceId,
        deviceName: deviceName || deviceId || "远端控制设备",
        os: os,
        isOwner: isOwner,
        mode: mode,
        connectedAtMs:
          isFinite(connectedAtMs) && connectedAtMs > 0 ? connectedAtMs : Date.now()
      };
    }

    function normalizeList(payload) {
      var arr = Array.isArray(payload)
        ? payload
        : payload && Array.isArray(payload.controllers)
          ? payload.controllers
          : [];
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

    function createSvgUse(symbolId, size) {
      var svg = document.createElementNS(SVG_NS, "svg");
      svg.setAttribute("class", "ic ic--" + size);
      svg.setAttribute("aria-hidden", "true");
      svg.setAttribute("focusable", "false");
      var use = document.createElementNS(SVG_NS, "use");
      use.setAttribute("href", "#" + symbolId);
      use.setAttributeNS("http://www.w3.org/1999/xlink", "xlink:href", "#" + symbolId);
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

    function els() {
      return {
        banner: document.getElementById("localControlledBanner"),
        timer: document.getElementById("localControlledTimer"),
        summary: document.getElementById("localControlledSummary"),
        expandBtn: document.getElementById("localControlledExpand"),
        disconnectAllBtn: document.getElementById("localControlledDisconnectAll"),
        drawer: document.getElementById("localControlledDrawer"),
        groups: document.getElementById("localControlledGroups")
      };
    }

    function updateTimersOnly() {
      if (!state.authenticated || state.controllers.length === 0) return;
      var dom = els();
      var nowMs = Date.now();
      var minTs = earliestConnectedAtMs(state.controllers);
      if (dom.timer) {
        dom.timer.textContent = formatDuration(minTs, nowMs);
      }
      for (var i = 0; i < state.timerRefs.length; i += 1) {
        var ref = state.timerRefs[i];
        if (ref && ref.el) {
          ref.el.textContent = ref.prefix + formatDuration(ref.connectedAtMs, nowMs);
        }
      }
    }

    function buildCard(session, nowMs) {
      var card = document.createElement("article");
      card.className = "local-ctrl__item";

      var osBadge = document.createElement("span");
      osBadge.className = "local-ctrl__os";
      osBadge.appendChild(createSvgUse(osSymbolId(session.os), 16));
      card.appendChild(osBadge);

      var info = document.createElement("div");
      info.className = "local-ctrl__info";

      var nameEl = document.createElement("div");
      nameEl.className = "local-ctrl__name";
      nameEl.textContent = session.deviceName;
      nameEl.title = session.deviceName;
      info.appendChild(nameEl);

      var metaEl = document.createElement("div");
      metaEl.className = "local-ctrl__meta";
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
      discBtn.className = "rc-btn rc-btn--secondary local-ctrl__disc";
      discBtn.textContent = state.busyDisconnect ? "断开中…" : "断开远控";
      discBtn.disabled = state.busyDisconnect;
      discBtn.addEventListener("click", function () {
        triggerDisconnect(session.sessionId || null);
      });
      card.appendChild(discBtn);

      return card;
    }

    function buildGroup(titleText, items, nowMs) {
      var section = document.createElement("section");
      section.className = "local-ctrl__group";

      var heading = document.createElement("h3");
      heading.className = "local-ctrl__group-title";
      heading.textContent = titleText;
      section.appendChild(heading);

      var listEl = document.createElement("div");
      listEl.className = "local-ctrl__list";
      for (var i = 0; i < items.length; i += 1) {
        listEl.appendChild(buildCard(items[i], nowMs));
      }
      section.appendChild(listEl);
      return section;
    }

    function render() {
      var dom = els();
      if (!dom.banner) return;
      state.timerRefs = [];

      var visible = state.authenticated && state.controllers.length > 0;
      dom.banner.hidden = !visible;
      if (!visible) {
        state.expanded = false;
        if (dom.drawer) dom.drawer.hidden = true;
        if (dom.expandBtn) dom.expandBtn.setAttribute("aria-expanded", "false");
        if (dom.groups) dom.groups.textContent = "";
        return;
      }

      if (dom.summary) {
        dom.summary.textContent =
          "当前有 " + state.controllers.length + " 台设备正在控制此电脑";
      }
      if (dom.disconnectAllBtn) {
        dom.disconnectAllBtn.disabled = state.busyDisconnect;
        dom.disconnectAllBtn.textContent = state.busyDisconnect ? "断开中…" : "断开所有远控";
      }
      if (dom.expandBtn) {
        dom.expandBtn.setAttribute("aria-expanded", state.expanded ? "true" : "false");
      }
      if (dom.drawer) {
        dom.drawer.hidden = !state.expanded;
      }

      if (dom.groups) {
        while (dom.groups.firstChild) {
          dom.groups.removeChild(dom.groups.firstChild);
        }
        dom.groups.textContent = "";
        var nowMs = Date.now();
        var ownerItems = [];
        var assistItems = [];
        for (var i = 0; i < state.controllers.length; i += 1) {
          if (state.controllers[i].isOwner) {
            ownerItems.push(state.controllers[i]);
          } else {
            assistItems.push(state.controllers[i]);
          }
        }
        if (ownerItems.length > 0) {
          dom.groups.appendChild(buildGroup("本账号设备", ownerItems, nowMs));
        }
        if (assistItems.length > 0) {
          dom.groups.appendChild(buildGroup("远程协助设备", assistItems, nowMs));
        }
      }

      updateTimersOnly();
    }

    function applyControllers(payload) {
      clearDisconnectFallback();
      state.disconnectSeq += 1;
      state.controllers = normalizeList(payload);
      state.busyDisconnect = false;
      if (state.controllers.length === 0) {
        state.expanded = false;
      }
      render();
    }

    function formatErrorMessage(err, fallback) {
      if (root.RCErrorDisplay && typeof root.RCErrorDisplay.formatToastText === "function") {
        var formatted = root.RCErrorDisplay.formatToastText(err, "");
        if (formatted) return formatted;
      }
      if (err && typeof err === "object") {
        if (typeof err.message === "string" && err.message.trim()) {
          return err.message.trim();
        }
        if (typeof err.title === "string" && err.title.trim()) {
          return err.title.trim();
        }
      }
      if (typeof err === "string" && err.trim()) {
        return err.trim();
      }
      return fallback;
    }

    function refresh(options) {
      var opts = options && typeof options === "object" ? options : {};
      var notifyOnError = Boolean(opts.notifyOnError);
      var expectedSeq =
        typeof opts.expectedSeq === "number" ? opts.expectedSeq : state.disconnectSeq;
      state.authenticated = true;
      var Bridge = getBridge();
      if (!isTauri() || typeof Bridge.getActiveControllers !== "function") {
        render();
        return Promise.resolve();
      }
      return Bridge.getActiveControllers()
        .then(function (list) {
          if (!state.authenticated) return;
          if (expectedSeq !== state.disconnectSeq) return;
          applyControllers(list);
        })
        .catch(function (err) {
          if (expectedSeq !== state.disconnectSeq) return;
          state.busyDisconnect = false;
          render();
          if (notifyOnError && state.authenticated) {
            showToast(formatErrorMessage(err, "断开状态同步超时，后台服务可能无响应"));
          }
        });
    }

    function clear() {
      clearDisconnectFallback();
      state.disconnectSeq += 1;
      state.authenticated = false;
      state.expanded = false;
      state.busyDisconnect = false;
      state.controllers = [];
      render();
    }

    function triggerDisconnect(sessionId) {
      if (state.busyDisconnect) return;
      var Bridge = getBridge();
      if (!isTauri() || typeof Bridge.disconnectActiveControllers !== "function") {
        if (sessionId == null) {
          state.controllers = [];
        } else {
          state.controllers = state.controllers.filter(function (c) {
            return c.sessionId !== sessionId;
          });
        }
        state.busyDisconnect = false;
        render();
        return Promise.resolve();
      }
      clearDisconnectFallback();
      state.disconnectSeq += 1;
      var seq = state.disconnectSeq;
      state.busyDisconnect = true;
      render();
      return Bridge.disconnectActiveControllers(sessionId)
        .then(function (disconnected) {
          if (seq !== state.disconnectSeq || !state.authenticated) return;
          if (disconnected === false) {
            state.busyDisconnect = false;
            return refresh({ expectedSeq: seq });
          }
          if (typeof root.setTimeout === "function") {
            state.disconnectFallbackTimer = root.setTimeout(function () {
              state.disconnectFallbackTimer = null;
              if (seq !== state.disconnectSeq) return;
              state.busyDisconnect = false;
              if (state.authenticated) {
                refresh({ notifyOnError: true, expectedSeq: seq });
              } else {
                render();
              }
            }, DISCONNECT_FALLBACK_MS);
          }
        })
        .catch(function (err) {
          if (seq !== state.disconnectSeq) return;
          clearDisconnectFallback();
          state.busyDisconnect = false;
          render();
          showToast(formatErrorMessage(err, "断开远控失败，请重试"));
        });
    }

    function init() {
      if (state.initialized) return;
      state.initialized = true;
      var dom = els();
      if (dom.expandBtn) {
        dom.expandBtn.addEventListener("click", function () {
          state.expanded = !state.expanded;
          render();
        });
      }
      if (dom.disconnectAllBtn) {
        dom.disconnectAllBtn.addEventListener("click", function () {
          triggerDisconnect(null);
        });
      }
      var Bridge = getBridge();
      if (isTauri() && typeof Bridge.onControllersChanged === "function") {
        Bridge.onControllersChanged(function (payload) {
          applyControllers(payload);
        });
      }
      if (!state.timerId && typeof root.setInterval === "function") {
        state.timerId = root.setInterval(updateTimersOnly, 1000);
      }
      render();
    }

    return {
      init: init,
      refresh: refresh,
      clear: clear,
      applyControllers: applyControllers,
      normalizeList: normalizeList,
      formatDuration: formatDuration
    };
  }
);
