/* app-multi-session.js —— 主窗口多设备并发会话（1-to-N）状态表、三键匹配、分目标启动跟踪与 P2 多会话条 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  function emptyActiveSessionInfo() {
    return {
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
      transport: null,
      toolPermissions: ns.normalizeToolPermissions(null)
    };
  }

  function normalizeActiveSessionInfo(raw) {
    var s = raw && typeof raw === "object" ? raw : {};
    var nextActive = Boolean(s.active);
    var sid = Number(s.sessionId !== undefined ? s.sessionId : s.session_id || 0);
    if (!Number.isInteger(sid) || sid < 0) sid = 0;
    return {
      sessionId: sid,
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
      mediaActive: Boolean(s.mediaActive !== undefined ? s.mediaActive : s.media_active),
      phase: s.phase ? String(s.phase) : "",
      connectionMode: s.connectionMode
        ? String(s.connectionMode)
        : s.connection_mode
          ? String(s.connection_mode)
          : "auto",
      transport: s.transport ? String(s.transport) : null,
      toolPermissions: ns.normalizeToolPermissions(
        nextActive ? s.toolPermissions || s.tool_permissions : null
      )
    };
  }

  function sessionMatchesDevice(sess, device) {
    if (!sess || !sess.active || !device) return false;
    var target = sess.target ? String(sess.target).trim() : "";
    var deviceKey = sess.deviceKey ? String(sess.deviceKey).trim() : "";
    var deviceName = sess.deviceName ? String(sess.deviceName).trim() : "";
    var devAddr = device.addr ? String(device.addr).trim() : "";
    if (target && devAddr && devAddr === target) return true;
    if (deviceKey && devAddr && devAddr === deviceKey) return true;
    var devId = device.deviceId || device.id;
    var devIdStr = devId ? String(devId).trim() : "";
    if (devIdStr) {
      if (target && devIdStr === target) return true;
      if (deviceKey && devIdStr === deviceKey) return true;
      if (devIdStr.indexOf("lan:") === 0) {
        var bare = devIdStr.slice(4);
        if (bare && (bare === target || bare === deviceKey)) return true;
      }
      var strippedDev = ns.stripDeviceIdSep(devIdStr);
      if (strippedDev && /^\d{9}$/.test(strippedDev)) {
        if (target && strippedDev === ns.stripDeviceIdSep(target)) return true;
        if (deviceKey && strippedDev === ns.stripDeviceIdSep(deviceKey)) return true;
      }
    }
    var sessHasIdentity = Boolean(target || deviceKey);
    var devHasIdentity = Boolean(devAddr || devIdStr);
    if (sessHasIdentity && devHasIdentity) {
      return false;
    }
    if (deviceName && device.name && String(device.name).trim() === deviceName) return true;
    return false;
  }

  function getActiveSessions(ctx) {
    if (!ctx || !ctx.state) return [];
    return Array.isArray(ctx.state.activeSessions) ? ctx.state.activeSessions : [];
  }

  function findActiveSessionById(ctx, sid) {
    var targetSid = Number(sid);
    if (!Number.isInteger(targetSid) || targetSid <= 0) return null;
    var list = getActiveSessions(ctx);
    for (var i = 0; i < list.length; i += 1) {
      if (list[i] && list[i].active && list[i].sessionId === targetSid) {
        return list[i];
      }
    }
    return null;
  }

  function findActiveSessionForDevice(ctx, device) {
    if (!ctx || !ctx.state) return null;
    var list = getActiveSessions(ctx);
    if (device) {
      for (var i = 0; i < list.length; i += 1) {
        if (sessionMatchesDevice(list[i], device)) {
          return list[i];
        }
      }
      if (
        ctx.state.activeSession &&
        ctx.state.activeSession.active &&
        sessionMatchesDevice(ctx.state.activeSession, device)
      ) {
        return ctx.state.activeSession;
      }
      return null;
    }
    if (list.length > 0) return list[0];
    return ctx.state.activeSession && ctx.state.activeSession.active
      ? ctx.state.activeSession
      : null;
  }

  function syncPrimaryActiveSession(ctx) {
    var list = getActiveSessions(ctx);
    var curDevice =
      ctx.state.deviceId && typeof ns.findDevice === "function"
        ? ns.findDevice(ctx, ctx.state.deviceId)
        : null;
    var matched = curDevice ? findActiveSessionForDevice(ctx, curDevice) : null;
    ctx.state.activeSession = matched || list[0] || emptyActiveSessionInfo();
  }

  function refreshMainSessionViews(ctx) {
    if (typeof ns.paintSidebarRows === "function") ns.paintSidebarRows(ctx);
    if (ctx.state.route === "p1" && typeof ns.renderP1 === "function") ns.renderP1(ctx);
    if (typeof ns.syncP1ToolPermissions === "function") ns.syncP1ToolPermissions(ctx);
    if (typeof ns.renderP2SessionBar === "function") ns.renderP2SessionBar(ctx);
  }

  function applyActiveSessionsList(ctx, rawList) {
    var list = Array.isArray(rawList) ? rawList : [];
    var prevBySid = {};
    getActiveSessions(ctx).forEach(function (prev) {
      if (prev && prev.sessionId > 0) prevBySid[prev.sessionId] = prev;
    });
    var next = [];
    var seen = {};
    for (var i = 0; i < list.length; i += 1) {
      var item = normalizeActiveSessionInfo(list[i]);
      if (!item.active || item.sessionId <= 0) continue;
      seen[item.sessionId] = true;
      ctx.runtime.lastActiveWasDesktopBySid[item.sessionId] = Boolean(item.mediaActive);
      next.push(item);
    }
    next.sort(function (a, b) {
      return a.sessionId - b.sessionId;
    });
    var consumed = ctx.runtime.endedDesktopConsumedBySid || {};
    Object.keys(prevBySid).forEach(function (k) {
      if (!seen[k]) {
        if (consumed[k]) {
          delete consumed[k];
          delete ctx.runtime.lastActiveWasDesktopBySid[k];
          return;
        }
        ctx.runtime.lastActiveWasDesktopBySid[k] = Boolean(prevBySid[k].mediaActive);
        window.setTimeout(function () {
          if (!findActiveSessionById(ctx, Number(k))) {
            delete ctx.runtime.lastActiveWasDesktopBySid[k];
          }
        }, 5000);
      }
    });
    ctx.state.activeSessions = next;
    syncPrimaryActiveSession(ctx);
    ctx.runtime.lastActiveWasDesktop = Boolean(
      ctx.state.activeSession && ctx.state.activeSession.mediaActive
    );
    refreshMainSessionViews(ctx);
    if (typeof ns.handleAppWindowSessionState === "function") {
      ns.handleAppWindowSessionState(ctx, ctx.state.activeSession);
    }
  }

  function applyToolPermissionsForSid(ctx, sid, data) {
    var target = Number(sid) > 0 ? findActiveSessionById(ctx, sid) : ctx.state.activeSession;
    if (!target || !target.active) return;
    target.toolPermissions = ns.normalizeToolPermissions(data);
    syncPrimaryActiveSession(ctx);
    if (typeof ns.syncP1ToolPermissions === "function") ns.syncP1ToolPermissions(ctx);
    if (typeof ns.renderP2SessionBar === "function") ns.renderP2SessionBar(ctx);
  }

  function markFileTransferDeniedForSid(ctx, sid) {
    var target = Number(sid) > 0 ? findActiveSessionById(ctx, sid) : ctx.state.activeSession;
    if (!target || !target.active) return;
    if (!target.toolPermissions) {
      target.toolPermissions = ns.normalizeToolPermissions(null);
    }
    target.toolPermissions.allowFileTransfer = false;
    syncPrimaryActiveSession(ctx);
    if (typeof ns.syncP1ToolPermissions === "function") ns.syncP1ToolPermissions(ctx);
    if (typeof ns.renderP2SessionBar === "function") ns.renderP2SessionBar(ctx);
  }

  /* ── 分目标并发启动追踪（P1-7：设备 A 建连中绝不阻断设备 B 建连）──── */
  function normalizeLaunchKey(rawTarget) {
    var s = String(rawTarget || "").trim();
    if (!s) return "";
    var did = ns.parseDeviceIdInput ? ns.parseDeviceIdInput(s) : null;
    return did || s.toLowerCase();
  }

  function syncLegacyLaunchingFlag(ctx) {
    var keys = Object.keys(ctx.runtime.launchingTargets || {});
    ctx.runtime.sessionLaunching = keys.length > 0;
  }

  function beginTargetLaunch(ctx, rawTarget) {
    var key = normalizeLaunchKey(rawTarget) || "__anon__";
    ctx.runtime.sessionLaunchSeq += 1;
    var seq = ctx.runtime.sessionLaunchSeq;
    ctx.runtime.launchingTargets[key] = { seq: seq, startedAt: Date.now() };
    syncLegacyLaunchingFlag(ctx);
    return { key: key, seq: seq };
  }

  function isCurrentTargetLaunch(ctx, key, seq) {
    var rec = ctx.runtime.launchingTargets && ctx.runtime.launchingTargets[key];
    return Boolean(rec && rec.seq === seq);
  }

  function endTargetLaunch(ctx, key, seq) {
    var map = ctx.runtime.launchingTargets;
    if (map && map[key] && map[key].seq === seq) {
      delete map[key];
    }
    syncLegacyLaunchingFlag(ctx);
  }

  function isTargetLaunching(ctx, rawTarget) {
    var key = normalizeLaunchKey(rawTarget);
    if (!key) return false;
    return Boolean(ctx.runtime.launchingTargets && ctx.runtime.launchingTargets[key]);
  }

  function isAnyTargetLaunching(ctx) {
    return Object.keys(ctx.runtime.launchingTargets || {}).length > 0;
  }

  /* ── P2 多会话并发条渲染（1 路沿用单条，N >= 2 路逐行呈现各自操控与断开）── */
  function buildP2MultiSessionRow(ctx, sess) {
    var row = ns.el("div", "p2__session-bar");
    var info = ns.el("span", "p2__session-info");
    var castIcon = ns.useIcon("cast", 16);
    castIcon.classList.add("p2__session-icon");
    info.appendChild(castIcon);
    var label = sess.deviceName || sess.target || "远端设备";
    var statusText =
      sess.phase === "reconnecting"
        ? "正在自动重连 " + label + "…"
        : !sess.connected
          ? "正在连接 " + label + "…"
          : "正在远控 " + label;
    info.appendChild(ns.el("span", "p2__session-text", statusText));
    row.appendChild(info);

    var actions = ns.el("div", "p2__session-actions");
    var canTools = Boolean(sess.active && !sess.watchOnly);
    var perms = sess.toolPermissions || ns.normalizeToolPermissions(null);

    if (canTools) {
      if (typeof ns.openAppWindowPicker === "function") {
        var sessDevice = {
          deviceKey: sess.deviceKey || "",
          addr: sess.target || "",
          deviceId: sess.target || "",
          name: sess.deviceName || sess.target || ""
        };
        var activeAppCnt =
          typeof ns.getActiveAppWindowCountForDevice === "function"
            ? ns.getActiveAppWindowCountForDevice(ctx, sessDevice)
            : 0;
        var appWinBtn = ns.el(
          "button",
          "rc-btn rc-btn--secondary p2__session-btn",
          activeAppCnt > 0 ? "应用窗口 (" + activeAppCnt + ")" : "应用窗口"
        );
        appWinBtn.type = "button";
        appWinBtn.title = "单应用无缝窗口";
        appWinBtn.addEventListener("click", function () {
          ns.openAppWindowPicker(ctx, null, {
            sessionId: sess.sessionId,
            forceOpen: true
          });
        });
        actions.appendChild(appWinBtn);
      }
      [
        {
          kind: "transfer",
          label: "文件传输",
          allowed: perms.allowFileTransfer !== false,
          titleOk: "文件传输",
          titleDenied: "被控端已禁止本次远程协助使用文件传输"
        },
        {
          kind: "terminal",
          label: "终端",
          allowed: perms.allowTerminal !== false,
          titleOk: "远程终端",
          titleDenied: "远程终端仅限本人账号使用"
        },
        {
          kind: "portmap",
          label: "端口映射",
          allowed: perms.allowPortMap !== false,
          titleOk: "端口映射",
          titleDenied: "端口映射仅限本人账号使用"
        }
      ].forEach(function (item) {
        var btn = ns.el("button", "rc-btn rc-btn--secondary p2__session-btn", item.label);
        btn.type = "button";
        btn.disabled = !item.allowed;
        btn.classList.toggle("is-disabled", !item.allowed);
        btn.setAttribute("aria-disabled", item.allowed ? "false" : "true");
        btn.title = item.allowed ? item.titleOk : item.titleDenied;
        btn.addEventListener("click", function () {
          if (!item.allowed) return;
          ns.openWindow(ctx, item.kind, sess.sessionId);
        });
        actions.appendChild(btn);
      });
    }

    var focusBtn = ns.el("button", "rc-btn rc-btn--primary p2__session-btn", "显示远控窗口");
    focusBtn.type = "button";
    focusBtn.addEventListener("click", function () {
      ns.focusSessionWindow(ctx, sess.sessionId);
    });
    actions.appendChild(focusBtn);

    var discBtn = ns.el("button", "rc-btn rc-btn--secondary p2__session-btn", "断开远控");
    discBtn.type = "button";
    discBtn.addEventListener("click", function () {
      ns.disconnectActiveSession(ctx, { sessionId: sess.sessionId });
    });
    actions.appendChild(discBtn);

    row.appendChild(actions);
    return row;
  }

  function renderP2MultiSessionStrip(ctx) {
    var dom = ctx.dom;
    var list = getActiveSessions(ctx);
    if (!dom.p2SessionList) return false;
    if (list.length <= 1) {
      dom.p2SessionList.hidden = true;
      dom.p2SessionList.textContent = "";
      return false;
    }
    if (dom.p2SessionBar) dom.p2SessionBar.hidden = true;
    dom.p2SessionList.textContent = "";
    for (var i = 0; i < list.length; i += 1) {
      dom.p2SessionList.appendChild(buildP2MultiSessionRow(ctx, list[i]));
    }
    dom.p2SessionList.hidden = false;
    return true;
  }

  ns.emptyActiveSessionInfo = emptyActiveSessionInfo;
  ns.normalizeActiveSessionInfo = normalizeActiveSessionInfo;
  ns.sessionMatchesDevice = sessionMatchesDevice;
  ns.getActiveSessions = getActiveSessions;
  ns.findActiveSessionById = findActiveSessionById;
  ns.findActiveSessionForDevice = findActiveSessionForDevice;
  ns.syncPrimaryActiveSession = syncPrimaryActiveSession;
  ns.applyActiveSessionsList = applyActiveSessionsList;
  ns.applyToolPermissionsForSid = applyToolPermissionsForSid;
  ns.markFileTransferDeniedForSid = markFileTransferDeniedForSid;
  ns.normalizeLaunchKey = normalizeLaunchKey;
  ns.beginTargetLaunch = beginTargetLaunch;
  ns.isCurrentTargetLaunch = isCurrentTargetLaunch;
  ns.endTargetLaunch = endTargetLaunch;
  ns.isTargetLaunching = isTargetLaunching;
  ns.isAnyTargetLaunching = isAnyTargetLaunching;
  ns.renderP2MultiSessionStrip = renderP2MultiSessionStrip;
})();
