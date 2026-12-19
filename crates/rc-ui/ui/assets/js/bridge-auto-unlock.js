/* bridge-auto-unlock.js —— 独立拆分的设备系统密码与自动解锁 IPC 扩展（保持 bridge.js < 1200 行门禁） */
(function () {
  "use strict";

  var Bridge = window.RCBridge;
  if (!Bridge) return;

  var tauri = window.__TAURI__;
  var tauriCore = tauri && tauri.core;
  var tauriEvent = tauri && tauri.event;
  var isTauri = Boolean(tauriCore && typeof tauriCore.invoke === "function");

  function invoke(cmd, args) {
    if (!isTauri) {
      return Promise.reject(new Error("not in Tauri runtime"));
    }
    return tauriCore.invoke(cmd, args || {});
  }

  function currentSessionId() {
    if (typeof Bridge.getWindowSessionId === "function") {
      return Bridge.getWindowSessionId();
    }
    return null;
  }

  function withSessionId(args, sessionId) {
    var out = Object.assign({}, args || {});
    var sid = sessionId !== undefined && sessionId !== null ? Number(sessionId) : currentSessionId();
    if (Number.isInteger(sid) && sid > 0) {
      out.sessionId = sid;
    }
    return out;
  }

  Bridge.getDeviceAutoUnlockStatus = function (deviceKey) {
    return invoke("get_device_auto_unlock_status", { deviceKey: String(deviceKey || "") });
  };

  Bridge.listSavedDevicePasswords = function (deviceKeys) {
    return invoke("list_saved_device_passwords", {
      deviceKeys: Array.isArray(deviceKeys) ? deviceKeys.map(String) : []
    });
  };

  Bridge.setDeviceAutoUnlockEnabled = function (deviceKey, enabled) {
    return invoke("set_device_auto_unlock_enabled", {
      deviceKey: String(deviceKey || ""),
      enabled: Boolean(enabled)
    });
  };

  Bridge.saveDeviceOsPassword = function (deviceKey, password, enableAutoUnlock) {
    return invoke("save_device_os_password", {
      deviceKey: String(deviceKey || ""),
      password: String(password || ""),
      enableAutoUnlock: enableAutoUnlock === undefined ? true : Boolean(enableAutoUnlock)
    });
  };

  Bridge.clearDeviceOsPassword = function (deviceKey) {
    return invoke("clear_device_os_password", { deviceKey: String(deviceKey || "") });
  };

  Bridge.clearAllDeviceOsPasswords = function () {
    return invoke("clear_all_device_os_passwords");
  };

  Bridge.cancelAutoDesktopUnlock = function (sessionId) {
    return invoke("cancel_auto_desktop_unlock", withSessionId({}, sessionId));
  };

  Bridge.onAutoUnlockState = function (cb) {
    if (!isTauri || !tauriEvent || typeof tauriEvent.listen !== "function") {
      return Promise.resolve(function () {});
    }
    var expectedSid = currentSessionId();
    return tauriEvent.listen("session://auto-unlock-state", function (ev) {
      var payload = ev && ev.payload !== undefined ? ev.payload : ev;
      if (expectedSid && payload && typeof payload === "object") {
        var evSid = Number(payload.sessionId !== undefined ? payload.sessionId : payload.session_id);
        if (Number.isInteger(evSid) && evSid > 0 && evSid !== expectedSid) {
          return;
        }
      }
      if (typeof cb === "function") cb(payload);
    });
  };
})();
