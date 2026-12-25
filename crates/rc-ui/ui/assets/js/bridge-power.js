/* bridge-power.js —— 独立拆分的远程重启 / 关机与能力查询 IPC 扩展（保持 bridge.js < 1200 行门禁） */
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

  Bridge.requestDevicePowerAction = function (targetDeviceId, action, delaySecs, force) {
    var payload = {
      targetDeviceId: String(targetDeviceId || ""),
      action: String(action || "")
    };
    if (delaySecs !== undefined && delaySecs !== null) {
      payload.delaySecs = Number(delaySecs) || 0;
    }
    if (force !== undefined && force !== null) {
      payload.force = Boolean(force);
    }
    return invoke("request_device_power_action", payload);
  };

  Bridge.cancelDevicePowerAction = function (targetDeviceId, requestId) {
    return invoke("cancel_device_power_action", {
      targetDeviceId: String(targetDeviceId || ""),
      requestId: String(requestId || "")
    });
  };

  Bridge.getLocalPowerCapability = function () {
    return invoke("get_local_power_capability");
  };

  Bridge.onDevicePowerChanged = function (cb) {
    if (!isTauri || !tauriEvent || typeof tauriEvent.listen !== "function") {
      return Promise.resolve(function () {});
    }
    return tauriEvent.listen("device://power-changed", function (ev) {
      var payload = ev && ev.payload !== undefined ? ev.payload : ev;
      if (typeof cb === "function") cb(payload);
    });
  };

  Bridge.onPowerActionStatus = function (cb) {
    if (!isTauri || !tauriEvent || typeof tauriEvent.listen !== "function") {
      return Promise.resolve(function () {});
    }
    return tauriEvent.listen("power://status", function (ev) {
      var payload = ev && ev.payload !== undefined ? ev.payload : ev;
      if (typeof cb === "function") cb(payload);
    });
  };
})();
