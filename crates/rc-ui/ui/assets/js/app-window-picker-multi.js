/* app-window-picker-multi.js —— 单应用无缝窗口选择器 1-to-N 多设备会话路由与分会话活跃应用表 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});
  var BASE64_SAFE_RE = /^[A-Za-z0-9+/=]+$/;

  var ERROR_MAPPINGS = [
    [["window mode is not enabled", "window_mode_disabled", "window mode disabled", "window mode is not allowed"], "对端暂未启用单应用模式（可能处于锁屏/登录界面或旧版客户端）"],
    [["watch-only", "watch_only", "read-only"], "当前处于观看只读模式，无法执行此操作，请先切换为完整控制"],
    [["binary updated", "restart required", "binaryupdatedrestartrequired"], "客户端已在后台更新，需重启应用后才能打开新的单应用窗口"],
    [["client locked"], "客户端已锁定，请先解锁后再操作"],
    [["no active session", "session closed", "not connected"], "当前无活动远控会话，请点击重新连接"],
    [["timed out", "timeout"], "请求超时，请检查网络连接后重试"],
    [["screen recording", "accessibility", "permission denied"], "被控端缺少系统录屏或辅助功能权限，请先在被控端授权后重试"],
    [["app not found", "bundle not found"], "未在被控端找到该应用，请刷新应用列表"]
  ];

  function defaultCapabilities() {
    return {
      supports_window_mode: false,
      max_window_streams: 0,
      supports_unicode_text_input: false,
      supports_app_audio: false,
      supports_window_notifications: false,
      supports_window_file_drop: false,
      supports_window_virtual_display: null
    };
  }

  function isSafePngBase64(raw) {
    return typeof raw === "string" && raw.length > 0 && BASE64_SAFE_RE.test(raw);
  }

  function extractErrorString(raw) {
    if (!raw) return "";
    if (typeof raw === "string") return raw.trim();
    if (typeof raw === "object") {
      var ui = raw.uiError || raw.ui_error || raw;
      if (typeof ui.message === "string" && ui.message.trim()) return ui.message.trim();
      if (typeof ui.title === "string" && ui.title.trim()) return ui.title.trim();
      if (typeof raw.message === "string" && raw.message.trim()) return raw.message.trim();
    }
    var s = String(raw || "").trim();
    return s && s !== "[object Object]" ? s : "";
  }

  function localizeWindowModeError(raw) {
    var msg = extractErrorString(raw);
    if (!msg) return "操作失败，请稍后重试";
    var lower = msg.toLowerCase();
    if (
      lower.indexOf("virtual display") !== -1 &&
      (lower.indexOf("fail") !== -1 ||
        lower.indexOf("unavailable") !== -1 ||
        lower.indexOf("unsupported") !== -1 ||
        lower.indexOf("error") !== -1 ||
        lower.indexOf("cannot") !== -1)
    ) {
      return "被控端暂不支持或未能创建隔离虚拟屏，已回退为物理屏直采";
    }
    for (var i = 0; i < ERROR_MAPPINGS.length; i += 1) {
      var keys = ERROR_MAPPINGS[i][0];
      for (var j = 0; j < keys.length; j += 1) {
        if (lower.indexOf(keys[j]) !== -1) return ERROR_MAPPINGS[i][1];
      }
    }
    return msg;
  }

  function pickBool(obj, snakeKey, camelKey) {
    return Boolean(obj[snakeKey] !== undefined ? obj[snakeKey] : obj[camelKey]);
  }

  function pickTriStateBool(obj, snakeKey, camelKey) {
    var val = obj[snakeKey] !== undefined ? obj[snakeKey] : obj[camelKey];
    if (val === true) return true;
    if (val === false) return false;
    return null;
  }

  function eventMeta(obj) {
    if (!obj || typeof obj !== "object" || Array.isArray(obj)) return { dk: "", sid: null };
    return {
      dk: obj.deviceKey !== undefined ? obj.deviceKey : obj.device_key || "",
      sid: obj.sessionId !== undefined ? obj.sessionId : obj.session_id != null ? obj.session_id : null
    };
  }

  function normalizeCaps(raw) {
    var c = raw && typeof raw === "object" ? raw : {};
    return {
      supports_window_mode: pickBool(c, "supports_window_mode", "supportsWindowMode"),
      max_window_streams: Number(
        c.max_window_streams !== undefined ? c.max_window_streams : c.maxWindowStreams || 0
      ),
      supports_unicode_text_input: pickBool(
        c,
        "supports_unicode_text_input",
        "supportsUnicodeTextInput"
      ),
      supports_app_audio: pickBool(c, "supports_app_audio", "supportsAppAudio"),
      supports_window_notifications: pickBool(
        c,
        "supports_window_notifications",
        "supportsWindowNotifications"
      ),
      supports_window_file_drop: pickBool(
        c,
        "supports_window_file_drop",
        "supportsWindowFileDrop"
      ),
      supports_window_virtual_display: pickTriStateBool(
        c,
        "supports_window_virtual_display",
        "supportsWindowVirtualDisplay"
      )
    };
  }

  var activeAppsBySid = {};
  var activeDeviceKeyBySid = {};
  var hydratedSids = {};
  var hydratingSids = {};

  function normalizeDeviceKey(raw) {
    var s = String(raw || "").trim();
    if (!s) return "";
    var digits = s.replace(/[\s-]+/g, "");
    if (/^[1-9]\d{8}$/.test(digits)) return digits;
    return s.toLowerCase();
  }

  function sameDeviceKey(a, b) {
    var na = normalizeDeviceKey(a);
    var nb = normalizeDeviceKey(b);
    return Boolean(na && nb && na === nb);
  }

  function parsePositiveSid(raw) {
    if (raw === null || raw === undefined || raw === "") return null;
    var n = Number(raw);
    return Number.isInteger(n) && n > 0 ? n : null;
  }

  function clearAllActiveApps() {
    activeAppsBySid = {};
    activeDeviceKeyBySid = {};
    hydratedSids = {};
    hydratingSids = {};
  }

  function setActiveAppsForSid(sid, apps, deviceKey) {
    if (sid === 0) {
      clearAllActiveApps();
      return;
    }
    var n = parsePositiveSid(sid);
    if (!n) return;
    hydratedSids[n] = true;
    var cleanApps = Array.isArray(apps) ? apps.filter(Boolean).map(String) : [];
    if (cleanApps.length > 0) {
      activeAppsBySid[n] = cleanApps;
      var dk = normalizeDeviceKey(deviceKey);
      if (dk) activeDeviceKeyBySid[n] = dk;
    } else {
      delete activeAppsBySid[n];
      delete activeDeviceKeyBySid[n];
    }
  }

  function pruneActiveSessions(ctx) {
    if (!ctx || !ctx.IS_TAURI) return false;
    var list = Array.isArray(ctx.state && ctx.state.activeSessions)
      ? ctx.state.activeSessions
      : [];
    var alive = {};
    for (var i = 0; i < list.length; i += 1) {
      var item = list[i];
      if (item && item.active && item.sessionId > 0) {
        alive[item.sessionId] = true;
      }
    }
    var changed = false;
    Object.keys(activeAppsBySid).forEach(function (k) {
      if (!alive[k]) {
        delete activeAppsBySid[k];
        delete activeDeviceKeyBySid[k];
        changed = true;
      }
    });
    Object.keys(hydratedSids).forEach(function (k) {
      if (!alive[k]) {
        delete hydratedSids[k];
        delete hydratingSids[k];
      }
    });
    return changed;
  }

  function hydrateActiveAppsForAllSessions(ctx, onUpdated) {
    if (
      !ctx ||
      !ctx.IS_TAURI ||
      !ctx.Bridge ||
      typeof ctx.Bridge.windowModeGetState !== "function"
    ) {
      return;
    }
    var list = Array.isArray(ctx.state && ctx.state.activeSessions)
      ? ctx.state.activeSessions
      : [];
    for (var i = 0; i < list.length; i += 1) {
      var item = list[i];
      if (!item || !item.active || !item.connected || item.sessionId <= 0) continue;
      var sid = item.sessionId;
      if (hydratedSids[sid] || hydratingSids[sid]) continue;
      hydratingSids[sid] = true;
      (function (targetSid, fallbackKey) {
        ctx.Bridge.windowModeGetState(targetSid)
          .then(function (snap) {
            delete hydratingSids[targetSid];
            if (hydratedSids[targetSid]) return;
            if (!ns.findActiveSessionById || !ns.findActiveSessionById(ctx, targetSid)) {
              return;
            }
            if (snap && typeof snap === "object" && Array.isArray(snap.activeApps)) {
              var dk = snap.deviceKey || snap.device_key || fallbackKey || "";
              setActiveAppsForSid(targetSid, snap.activeApps, dk);
              if (typeof onUpdated === "function") onUpdated(targetSid, snap);
            } else {
              hydratedSids[targetSid] = true;
            }
          })
          .catch(function () {
            delete hydratingSids[targetSid];
          });
      })(sid, item.deviceKey || item.target || "");
    }
  }

  function findSessionForPicker(ctx, pickerState, device) {
    if (!ctx || !ctx.state) return null;
    var boundSid = pickerState ? parsePositiveSid(pickerState.sessionId) : null;
    if (boundSid && typeof ns.findActiveSessionById === "function") {
      var byId = ns.findActiveSessionById(ctx, boundSid);
      if (byId) return byId;
    }
    if (device && typeof ns.findActiveSessionForDevice === "function") {
      var byDev = ns.findActiveSessionForDevice(ctx, device);
      if (byDev) return byDev;
    }
    return null;
  }

  function resolvePickerSessionId(ctx, pickerState, device) {
    var boundSid = pickerState ? parsePositiveSid(pickerState.sessionId) : null;
    if (boundSid) return boundSid;
    var sess = findSessionForPicker(ctx, pickerState, device);
    return sess && sess.sessionId > 0 ? sess.sessionId : null;
  }

  function hasReadyConnectionForPicker(ctx, pickerState, device) {
    var sess = findSessionForPicker(ctx, pickerState, device);
    return Boolean(sess && sess.active && sess.connected);
  }

  function isReadOnlyForPicker(ctx, pickerState, device) {
    var sess = findSessionForPicker(ctx, pickerState, device);
    return Boolean((pickerState && pickerState.watchOnly) || (sess && sess.watchOnly));
  }

  function computeDeviceKeyForPicker(ctx, pickerState, device) {
    var sess = findSessionForPicker(ctx, pickerState, device);
    if (sess && sess.active && sess.deviceKey) {
      return normalizeDeviceKey(sess.deviceKey);
    }
    if (device) {
      var lanId =
        device.isLan && String(device.id || "").indexOf("lan:") === 0 ? device.id : "";
      var norm = normalizeDeviceKey(
        device.deviceKey || lanId || device.deviceId || device.addr || device.id || ""
      );
      if (norm) return norm;
    }
    return sess && sess.active
      ? normalizeDeviceKey(sess.deviceKey || sess.target || "")
      : "";
  }

  function synthesizeDeviceFromSession(ctx, sess) {
    var targetSess =
      sess && sess.active
        ? sess
        : ctx && ctx.state && ctx.state.activeSession && ctx.state.activeSession.active
          ? ctx.state.activeSession
          : null;
    if (!targetSess) return null;
    var key = targetSess.deviceKey || targetSess.target || "";
    var mine =
      key && typeof ns.findMyDeviceById === "function"
        ? ns.findMyDeviceById(ctx, key)
        : null;
    if (mine) return mine;
    var parsedId =
      typeof ns.parseDeviceIdInput === "function" ? ns.parseDeviceIdInput(key) : "";
    return {
      id: key || "session-" + (targetSess.sessionId || "active"),
      deviceKey: targetSess.deviceKey || "",
      deviceId: parsedId || "",
      addr: targetSess.target || key || "",
      name: targetSess.deviceName || targetSess.target || "远端设备",
      online: true,
      isMine: false,
      isLan: !parsedId && Boolean(targetSess.target),
      isLocal: false,
      allowRemoteControl: true
    };
  }

  function resolveTargetFromEventPayload(ctx, payload) {
    var rawSid =
      payload && typeof payload === "object"
        ? payload.sessionId !== undefined
          ? payload.sessionId
          : payload.session_id
        : null;
    var sid = parsePositiveSid(rawSid);
    var sess =
      sid && typeof ns.findActiveSessionById === "function"
        ? ns.findActiveSessionById(ctx, sid)
        : null;
    if (sid && !sess) {
      return {
        sessionId: sid,
        device: {
          id: "session-" + sid,
          deviceKey: "",
          deviceId: "",
          addr: "",
          name: "远端设备",
          online: true,
          isMine: false,
          isLan: false,
          isLocal: false,
          allowRemoteControl: true
        }
      };
    }
    var device = synthesizeDeviceFromSession(ctx, sess);
    return {
      sessionId: sid || (sess && sess.sessionId > 0 ? sess.sessionId : null),
      device: device
    };
  }

  function matchesEventScope(ctx, pickerState, currentDevice, evDeviceKey, evSessionId) {
    if (!pickerState || !pickerState.open) return false;
    var ready = hasReadyConnectionForPicker(ctx, pickerState, currentDevice);
    if (pickerState.connecting && !ready) return false;

    var expectedSid = resolvePickerSessionId(ctx, pickerState, currentDevice);
    var parsedEvSid = parsePositiveSid(evSessionId);
    if (evSessionId === 0 || evSessionId === "0") {
      return true;
    }
    if (parsedEvSid) {
      if (expectedSid) {
        return parsedEvSid === expectedSid;
      }
      if (evDeviceKey && pickerState.targetDeviceKey) {
        return sameDeviceKey(evDeviceKey, pickerState.targetDeviceKey);
      }
      return false;
    }
    if (evDeviceKey && pickerState.targetDeviceKey) {
      var sess = findSessionForPicker(ctx, pickerState, currentDevice);
      var matchesTarget = sameDeviceKey(evDeviceKey, pickerState.targetDeviceKey);
      var matchesSess = Boolean(
        ready && sess && sess.deviceKey && sameDeviceKey(evDeviceKey, sess.deviceKey)
      );
      return matchesTarget || matchesSess;
    }
    return !expectedSid;
  }

  function getActiveAppWindowCountForDevice(ctx, device, pickerState) {
    if (!ctx || !ctx.IS_TAURI) {
      return pickerState && Array.isArray(pickerState.activeApps)
        ? pickerState.activeApps.length
        : 0;
    }
    if (!device) {
      var total = 0;
      Object.keys(activeAppsBySid).forEach(function (k) {
        if (Array.isArray(activeAppsBySid[k])) total += activeAppsBySid[k].length;
      });
      return total;
    }
    var sess =
      typeof ns.findActiveSessionForDevice === "function"
        ? ns.findActiveSessionForDevice(ctx, device)
        : null;
    if (sess && sess.sessionId > 0) {
      if (hydratedSids[sess.sessionId]) {
        return Array.isArray(activeAppsBySid[sess.sessionId])
          ? activeAppsBySid[sess.sessionId].length
          : 0;
      }
      if (
        pickerState &&
        parsePositiveSid(pickerState.sessionId) === sess.sessionId &&
        Array.isArray(pickerState.activeApps)
      ) {
        return pickerState.activeApps.length;
      }
      return 0;
    }
    var dk = computeDeviceKeyForPicker(ctx, null, device);
    if (dk) {
      var sids = Object.keys(activeDeviceKeyBySid);
      for (var i = 0; i < sids.length; i += 1) {
        var sidKey = sids[i];
        if (sameDeviceKey(activeDeviceKeyBySid[sidKey], dk)) {
          return Array.isArray(activeAppsBySid[sidKey]) ? activeAppsBySid[sidKey].length : 0;
        }
      }
    }
    return 0;
  }

  function compressImageFileToDataUrl(file, cb) {
    var reader = new FileReader();
    reader.onload = function () {
      var img = new Image();
      img.onload = function () {
        var scale = Math.min(1, 1280 / Math.max(1, img.width), 720 / Math.max(1, img.height));
        var w = Math.max(2, Math.round(img.width * scale));
        var h = Math.max(2, Math.round(img.height * scale));
        var canvas = document.createElement("canvas");
        canvas.width = w;
        canvas.height = h;
        canvas.getContext("2d").drawImage(img, 0, 0, w, h);
        var quality = 0.78;
        var out = canvas.toDataURL("image/jpeg", quality);
        while (out.length > 220000 && quality > 0.25) {
          quality -= 0.1;
          out = canvas.toDataURL("image/jpeg", quality);
        }
        cb(null, out);
      };
      img.onerror = function () { cb("无法解析所选图片文件"); };
      img.src = String(reader.result || "");
    };
    reader.onerror = function () { cb("读取图片文件失败"); };
    reader.readAsDataURL(file);
  }

  function resetSnapshotFields(pickerState) {
    pickerState.capabilitiesReceived = false;
    pickerState.capabilitiesTimedOut = false;
    pickerState.capabilities = defaultCapabilities();
    pickerState.apps = [];
    pickerState.icons = {};
    pickerState.activeApps = [];
    pickerState.desiredApps = [];
    pickerState.topology = [];
    pickerState.badges = {};
    pickerState.watchOnly = false;
    pickerState.sessionId = null;
    pickerState.activeDeviceKey = "";
    pickerState.hostDisplayHidpi = null;
    pickerState.displayScheme = "physical_screen";
    pickerState.displaySchemeAuto = false;
    pickerState.displaySchemeRev = 0;
    pickerState.confirmedDisplayScheme = "physical_screen";
    pickerState.confirmedDisplaySchemeAuto = false;
    pickerState.dismissed1xHintKey = "";
    pickerState.bannerError = "";
    pickerState.bannerKind = "error";
    pickerState.bannerTag = "";
    pickerState.bannerAction = null;
  }

  function syncSessionForPlaceholder(ctx, requestedSid, isStillCurrent, onMissing) {
    if (!ctx || !ctx.IS_TAURI || !ctx.Bridge || typeof ctx.Bridge.listActiveSessions !== "function") {
      if (typeof onMissing === "function") onMissing();
      return;
    }
    ctx.Bridge.listActiveSessions()
      .then(function (list) {
        if (typeof ns.applyActiveSessionsList === "function") {
          ns.applyActiveSessionsList(ctx, list);
        }
        if (typeof isStillCurrent === "function" && !isStillCurrent()) return;
        if (!ns.findActiveSessionById || !ns.findActiveSessionById(ctx, requestedSid)) {
          if (typeof onMissing === "function") onMissing();
        }
      })
      .catch(function () {
        if (typeof isStillCurrent === "function" && !isStillCurrent()) return;
        if (typeof onMissing === "function") onMissing();
      });
  }

  function mergeSnapshotFields(pickerState, snap, onActiveAppId) {
    var snapSid = parsePositiveSid(snap.sessionId !== undefined ? snap.sessionId : snap.session_id);
    if (snapSid) pickerState.sessionId = snapSid;
    var snapDevKey = snap.deviceKey !== undefined ? snap.deviceKey : snap.device_key;
    if (typeof snapDevKey === "string" && snapDevKey.trim()) {
      pickerState.activeDeviceKey = normalizeDeviceKey(snapDevKey);
    }
    if (typeof snap.capabilitiesReceived === "boolean") {
      pickerState.capabilitiesReceived = snap.capabilitiesReceived;
    } else if (typeof snap.capabilities_received === "boolean") {
      pickerState.capabilitiesReceived = snap.capabilities_received;
    }
    if (pickerState.capabilitiesReceived) pickerState.capabilitiesTimedOut = false;
    if (snap.capabilities) pickerState.capabilities = normalizeCaps(snap.capabilities);
    if (Array.isArray(snap.apps)) {
      pickerState.apps = snap.apps;
      if (pickerState.apps.length > 0) pickerState.capabilitiesTimedOut = false;
    }
    if (pickerState.open && snap.icons && typeof snap.icons === "object") {
      Object.keys(snap.icons).forEach(function (k) {
        if (isSafePngBase64(snap.icons[k])) pickerState.icons[k] = snap.icons[k];
      });
    }
    if (Array.isArray(snap.activeApps)) {
      pickerState.activeApps = snap.activeApps;
      pickerState.activeApps.forEach(function (id) {
        if (typeof onActiveAppId === "function") onActiveAppId(id);
      });
    }
    if (Array.isArray(snap.desiredApps)) pickerState.desiredApps = snap.desiredApps;
    if (Array.isArray(snap.topology)) pickerState.topology = snap.topology;
    if (typeof snap.audioEnabled === "boolean") pickerState.audioEnabled = snap.audioEnabled;
    if (typeof snap.muteHost === "boolean") pickerState.muteHost = snap.muteHost;
    if (typeof snap.audioMode === "string" && snap.audioMode) pickerState.audioMode = snap.audioMode;
    var rawRev =
      snap.displaySchemeRev !== undefined ? snap.displaySchemeRev : snap.display_scheme_rev;
    var snapRev = rawRev !== undefined && rawRev !== null ? Number(rawRev) : NaN;
    var curRev = Number(pickerState.displaySchemeRev || 0);
    var staleSchemeRev = Number.isFinite(snapRev) && snapRev > 0 && curRev > 0 && snapRev < curRev;
    if (!staleSchemeRev) {
      if (Number.isFinite(snapRev) && snapRev > curRev) {
        pickerState.displaySchemeRev = snapRev;
      }
      if (typeof snap.displayScheme === "string" && snap.displayScheme) {
        pickerState.displayScheme = snap.displayScheme;
        pickerState.confirmedDisplayScheme = snap.displayScheme;
      }
      if (typeof snap.displaySchemeAuto === "boolean") {
        pickerState.displaySchemeAuto = snap.displaySchemeAuto;
        pickerState.confirmedDisplaySchemeAuto = snap.displaySchemeAuto;
      } else if (typeof snap.display_scheme_auto === "boolean") {
        pickerState.displaySchemeAuto = snap.display_scheme_auto;
        pickerState.confirmedDisplaySchemeAuto = snap.display_scheme_auto;
      }
    }
    if (snap.badges && typeof snap.badges === "object") {
      var nextBadges = {};
      Object.keys(snap.badges).forEach(function (k) { nextBadges[k] = snap.badges[k]; });
      pickerState.badges = nextBadges;
    }
    if (typeof snap.watchOnly === "boolean") pickerState.watchOnly = snap.watchOnly;
    if (typeof snap.hostDisplayHidpi === "boolean") {
      pickerState.hostDisplayHidpi = snap.hostDisplayHidpi;
    } else if (snap.hostDisplayHidpi === null) {
      pickerState.hostDisplayHidpi = null;
    }
    if (
      pickerState.bannerTag === "vd_unavailable" &&
      pickerState.capabilities &&
      pickerState.capabilities.supports_window_virtual_display !== false
    ) {
      pickerState.bannerError = "";
      pickerState.bannerKind = "error";
      pickerState.bannerTag = "";
      pickerState.bannerAction = null;
    }
  }

  function applyDisplaySchemeFallback(pickerState, errObj, hintKey) {
    var rawRev = errObj
      ? errObj.displaySchemeRev !== undefined
        ? errObj.displaySchemeRev
        : errObj.display_scheme_rev
      : undefined;
    var errRev = rawRev !== undefined && rawRev !== null ? Number(rawRev) : NaN;
    if (Number.isFinite(errRev) && errRev > Number(pickerState.displaySchemeRev || 0)) {
      pickerState.displaySchemeRev = errRev;
    }
    pickerState.displayScheme = "physical_screen";
    pickerState.displaySchemeAuto = false;
    pickerState.confirmedDisplayScheme = "physical_screen";
    pickerState.confirmedDisplaySchemeAuto = false;
    if (hintKey) pickerState.dismissed1xHintKey = hintKey;
  }

  function applyDisplaySchemeRollback(pickerState, scheme, err, localized, hintKey) {
    var isVdFailure =
      scheme === "virtual_display" &&
      (localized.indexOf("虚拟屏") !== -1 ||
        String(err || "").toLowerCase().indexOf("virtual display") !== -1);
    if (isVdFailure) {
      applyDisplaySchemeFallback(pickerState, null, hintKey);
    } else {
      pickerState.displayScheme = pickerState.confirmedDisplayScheme || "physical_screen";
      pickerState.displaySchemeAuto = Boolean(pickerState.confirmedDisplaySchemeAuto);
    }
  }

  var VD_UNAVAILABLE_HINT_TEXT =
    "当前被控端虚拟屏未就绪（若为 Windows 被控端，请升级至最新版、开启后台服务并在「设置 → 常规 → 虚拟显示器驱动」安装 Parsec VDD 后点击「刷新列表」）";
  var VD_UNAVAILABLE_SHORT_ERROR =
    "当前被控端虚拟屏未就绪（Windows 需开启后台服务并安装 Parsec VDD 驱动后刷新列表）";

  function hasActive1xNormalWindow(topology) {
    if (!Array.isArray(topology) || topology.length === 0) return false;
    for (var i = 0; i < topology.length; i += 1) {
      var w = topology[i];
      if (!w || typeof w !== "object") continue;
      if (String(w.state || "").toLowerCase() !== "normal") continue;
      if (typeof w.scale_factor === "number" && w.scale_factor > 0 && w.scale_factor <= 110) {
        return true;
      }
    }
    return false;
  }

  function collectActiveWindowEntries(st, findAppById) {
    var entries = [];
    var seenApps = {};
    if (Array.isArray(st.topology)) {
      for (var i = 0; i < st.topology.length; i += 1) {
        var item = st.topology[i];
        if (!item || !item.app_id) continue;
        if (item.is_overlay_preview || item.kind === "popover" || item.kind === "menu") continue;
        var app = findAppById(item.app_id);
        var appName = (app && app.name) || item.app_id;
        var title = String(item.title || "").trim() || appName;
        if (item.state === "minimized") title += " (已最小化)";
        seenApps[item.app_id] = true;
        entries.push({
          key: item.app_id + ":" + String(item.window_id),
          appId: item.app_id,
          windowId: typeof item.window_id === "number" ? item.window_id : null,
          title: title,
          appName: appName
        });
      }
    }
    for (var j = 0; j < st.activeApps.length; j += 1) {
      var aid = st.activeApps[j];
      if (!aid || seenApps[aid]) continue;
      var found = findAppById(aid);
      var label = (found && found.name) || aid;
      entries.push({
        key: aid + ":app",
        appId: aid,
        windowId: null,
        title: label,
        appName: label
      });
    }
    return entries;
  }

  function shouldShowVdUnavailableHint(opts) {
    return Boolean(
      opts &&
        opts.tauriWindowModeReady &&
        !opts.unsupported &&
        !opts.hostLocked &&
        !opts.readOnly &&
        !opts.connecting &&
        opts.supportsVirtualDisplay === false
    );
  }

  function isDisplaySchemeSwitchBlocked(ctx, pickerState, scheme, ready) {
    if (
      ctx.IS_TAURI &&
      (!ready ||
        !pickerState.capabilitiesReceived ||
        !(pickerState.capabilities && pickerState.capabilities.supports_window_mode) ||
        Boolean(pickerState.lastError))
    ) {
      return "not_ready";
    }
    if (
      scheme === "virtual_display" &&
      pickerState.capabilities &&
      pickerState.capabilities.supports_window_virtual_display === false
    ) {
      return "unsupported";
    }
    return "";
  }

  ns._pickerMulti = {
    defaultCapabilities: defaultCapabilities,
    isSafePngBase64: isSafePngBase64,
    localizeWindowModeError: localizeWindowModeError,
    eventMeta: eventMeta,
    normalizeCaps: normalizeCaps,
    compressImageFileToDataUrl: compressImageFileToDataUrl,
    resetSnapshotFields: resetSnapshotFields,
    syncSessionForPlaceholder: syncSessionForPlaceholder,
    mergeSnapshotFields: mergeSnapshotFields,
    applyDisplaySchemeFallback: applyDisplaySchemeFallback,
    applyDisplaySchemeRollback: applyDisplaySchemeRollback,
    isDisplaySchemeSwitchBlocked: isDisplaySchemeSwitchBlocked,
    VD_UNAVAILABLE_HINT_TEXT: VD_UNAVAILABLE_HINT_TEXT,
    VD_UNAVAILABLE_SHORT_ERROR: VD_UNAVAILABLE_SHORT_ERROR,
    hasActive1xNormalWindow: hasActive1xNormalWindow,
    collectActiveWindowEntries: collectActiveWindowEntries,
    shouldShowVdUnavailableHint: shouldShowVdUnavailableHint,
    normalizeDeviceKey: normalizeDeviceKey,
    sameDeviceKey: sameDeviceKey,
    parsePositiveSid: parsePositiveSid,
    clearAllActiveApps: clearAllActiveApps,
    setActiveAppsForSid: setActiveAppsForSid,
    pruneActiveSessions: pruneActiveSessions,
    hydrateActiveAppsForAllSessions: hydrateActiveAppsForAllSessions,
    findSessionForPicker: findSessionForPicker,
    resolvePickerSessionId: resolvePickerSessionId,
    hasReadyConnectionForPicker: hasReadyConnectionForPicker,
    isReadOnlyForPicker: isReadOnlyForPicker,
    computeDeviceKeyForPicker: computeDeviceKeyForPicker,
    synthesizeDeviceFromSession: synthesizeDeviceFromSession,
    resolveTargetFromEventPayload: resolveTargetFromEventPayload,
    matchesEventScope: matchesEventScope,
    getActiveAppWindowCountForDevice: getActiveAppWindowCountForDevice
  };
})();
