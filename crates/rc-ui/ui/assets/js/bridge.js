/* bridge.js —— Tauri v2 IPC 轻量封装（纯静态前端，零 npm 依赖）
 *
 * 纪律：
 *   - 浏览器 / Playwright 静态预览（无 __TAURI_INTERNALS__）时完全静默、0 控制台错误；
 *   - Tauri 真窗口内封装 invoke 与 session://update 事件订阅，供 app.js / session.js / portmap.js 复用。
 */
(function (root) {
  "use strict";

  function getInvoke() {
    if (root.__TAURI__ && root.__TAURI__.core && typeof root.__TAURI__.core.invoke === "function") {
      return root.__TAURI__.core.invoke;
    }
    if (root.__TAURI_INTERNALS__ && typeof root.__TAURI_INTERNALS__.invoke === "function") {
      return root.__TAURI_INTERNALS__.invoke;
    }
    return null;
  }

  function getListen() {
    if (root.__TAURI__ && root.__TAURI__.event && typeof root.__TAURI__.event.listen === "function") {
      return root.__TAURI__.event.listen;
    }
    return null;
  }

  function emitToMain(eventName, payload) {
    var evApi = root.__TAURI__ && root.__TAURI__.event;
    if (!evApi) {
      return Promise.resolve();
    }
    try {
      if (typeof evApi.emitTo === "function") {
        return Promise.resolve(evApi.emitTo("main", eventName, payload));
      }
      if (typeof evApi.emit === "function") {
        return Promise.resolve(evApi.emit(eventName, payload));
      }
    } catch (err) {
      return Promise.reject(err);
    }
    return Promise.resolve();
  }

  var isTauri = Boolean(getInvoke());

  function parseWindowSessionId() {
    try {
      var search = root.location && root.location.search ? String(root.location.search) : "";
      if (!search) return 0;
      var params = new URLSearchParams(search);
      var raw = Number(params.get("sid"));
      return Number.isInteger(raw) && raw > 0 ? raw : 0;
    } catch (e) {
      return 0;
    }
  }

  var WINDOW_SESSION_ID = parseWindowSessionId();

  function resolveSessionId(explicitSid) {
    if (explicitSid != null) {
      var n = Number(explicitSid);
      if (Number.isInteger(n) && n > 0) return n;
    }
    return WINDOW_SESSION_ID > 0 ? WINDOW_SESSION_ID : null;
  }

  function withSessionId(args, explicitSid) {
    var out = args ? Object.assign({}, args) : {};
    var sid = resolveSessionId(explicitSid);
    if (sid !== null) {
      out.sessionId = sid;
    }
    return out;
  }

  function payloadMatchesWindowScope(payload) {
    if (WINDOW_SESSION_ID <= 0) return true;
    if (!payload || typeof payload !== "object") return true;
    var rawSid =
      payload.sessionId !== undefined
        ? payload.sessionId
        : payload.session_id !== undefined
          ? payload.session_id
          : null;
    if (rawSid === null || rawSid === undefined) return true;
    var n = Number(rawSid);
    if (!Number.isInteger(n) || n <= 0) return true;
    return n === WINDOW_SESSION_ID;
  }

  function getCurrentWindowLabel() {
    try {
      if (
        root.__TAURI__ &&
        root.__TAURI__.webviewWindow &&
        typeof root.__TAURI__.webviewWindow.getCurrentWebviewWindow === "function"
      ) {
        var win = root.__TAURI__.webviewWindow.getCurrentWebviewWindow();
        if (win && typeof win.label === "string" && win.label) return win.label;
      }
      if (
        root.__TAURI_INTERNALS__ &&
        root.__TAURI_INTERNALS__.metadata &&
        root.__TAURI_INTERNALS__.metadata.currentWebview &&
        root.__TAURI_INTERNALS__.metadata.currentWebview.label
      ) {
        return String(root.__TAURI_INTERNALS__.metadata.currentWebview.label);
      }
    } catch (e) {
      /* ignore */
    }
    return null;
  }

  function listenScoped(eventName, cb, unwrapFn) {
    var label = getCurrentWindowLabel();
    var opts = label ? { target: label } : null;
    return listen(
      eventName,
      function (ev) {
        if (typeof cb !== "function") return;
        var payload = ev && ev.payload !== undefined ? ev.payload : ev;
        if (!payloadMatchesWindowScope(payload)) return;
        cb(typeof unwrapFn === "function" ? unwrapFn(payload) : payload);
      },
      opts
    );
  }

  function normalizeInvokeError(err) {
    if (err && typeof err === "object") {
      var uiErr = err.uiError || err.ui_error || (err.code && err.title ? err : null);
      if (uiErr && typeof uiErr === "object") {
        var text =
          (typeof err.message === "string" && err.message) ||
          uiErr.message ||
          uiErr.title ||
          "操作失败";
        try {
          Object.defineProperty(err, "toString", {
            value: function () {
              return text;
            },
            configurable: true,
            writable: true
          });
        } catch (e) {
          /* ignore */
        }
        if (!err.uiError) err.uiError = uiErr;
        if (!err.message) err.message = text;
        return err;
      }
    }
    return err;
  }

  function invoke(cmd, args) {
    var fn = getInvoke();
    if (!fn) {
      return Promise.reject(new Error("Tauri IPC 不可用"));
    }
    var pending;
    try {
      pending = Promise.resolve(fn(cmd, args || {}));
    } catch (err) {
      return Promise.reject(normalizeInvokeError(err));
    }
    return pending.catch(function (err) {
      throw normalizeInvokeError(err);
    });
  }

  function listen(eventName, handler, opts) {
    var fn = getListen();
    if (!fn) {
      return Promise.resolve(function () {});
    }
    try {
      return Promise.resolve(opts ? fn(eventName, handler, opts) : fn(eventName, handler));
    } catch (err) {
      return Promise.reject(err);
    }
  }

  root.RCBridge = {
    isTauri: isTauri,
    invoke: invoke,
    listen: listen,
    getWindowSessionId: function () {
      return WINDOW_SESSION_ID;
    },

    openToolWindow: function (kind, sessionId) {
      return invoke("open_tool_window", withSessionId({ kind: kind }, sessionId));
    },
    openSessionWindow: function (watchOnly, sessionId) {
      return invoke("open_session_window", withSessionId({ watchOnly: Boolean(watchOnly) }, sessionId));
    },
    listDevices: function () {
      return invoke("list_devices");
    },
    parseConnectTarget: function (target) {
      return invoke("parse_connect_target", { target: target });
    },
    openSession: function (cfg) {
      return invoke("open_session", { cfg: cfg });
    },
    listActiveSessions: function () {
      return invoke("list_active_sessions");
    },
    disconnectSession: function (sessionId, lockRemote) {
      return invoke(
        "disconnect_session",
        withSessionId(
          { lockRemote: typeof lockRemote === "boolean" ? lockRemote : null },
          sessionId
        )
      );
    },
    sessionCommand: function (cmd, sessionId) {
      return invoke("session_command", withSessionId({ cmd: cmd }, sessionId));
    },
    sessionSnapshot: function (sessionId) {
      return invoke("session_snapshot", withSessionId({}, sessionId));
    },
    sendInputEvent: function (ev) {
      return invoke("send_input_event", { ev: ev });
    },
    stageRect: function (rect, sessionId) {
      return invoke("stage_rect", withSessionId({ rect: rect }, sessionId));
    },
    fitSessionWindow: function (sessionId) {
      return invoke("fit_session_window", withSessionId({}, sessionId));
    },
    isSessionFullscreen: function (sessionId) {
      return invoke("is_session_fullscreen", withSessionId({}, sessionId));
    },
    setSessionFullscreen: function (fullscreen, sessionId) {
      return invoke(
        "set_session_fullscreen",
        withSessionId({ fullscreen: Boolean(fullscreen) }, sessionId)
      );
    },
    toggleSessionFullscreen: function (sessionId) {
      return invoke("toggle_session_fullscreen", withSessionId({}, sessionId));
    },
    validateMapForm: function (form) {
      return invoke("validate_map_form", { form: form });
    },
    copyText: function (text) {
      return invoke("copy_text", { text: text });
    },
    getHostStatus: function () {
      return invoke("get_host_status");
    },
    checkPermissions: function () {
      return invoke("check_permissions");
    },
    requestScreenRecordingPermission: function () {
      return invoke("request_screen_recording_permission");
    },
    openPermissionSettings: function (kind) {
      return invoke("open_permission_settings", { kind: String(kind) });
    },
    setHostEnabled: function (enabled) {
      return invoke("set_host_enabled", { enabled: Boolean(enabled) });
    },
    setHostPassword: function (password, regenerate) {
      return invoke("set_host_password", {
        password: password == null ? null : String(password),
        regenerate: Boolean(regenerate)
      });
    },
    respondApproval: function (generation, accepted) {
      return invoke("respond_approval", {
        generation: generation,
        accepted: Boolean(accepted)
      });
    },
    disconnectHostClient: function () {
      return invoke("disconnect_host_client");
    },
    getActiveControllers: function () {
      return invoke("get_active_controllers");
    },
    disconnectActiveControllers: function (sessionId) {
      return invoke("disconnect_active_controllers", {
        sessionId: sessionId ? String(sessionId) : null
      });
    },
    forceDisconnectRemoteDevice: function (deviceId, controllerDeviceId, sessionId) {
      return invoke("force_disconnect_remote_device", {
        deviceId: String(deviceId || ""),
        controllerDeviceId: controllerDeviceId ? String(controllerDeviceId) : null,
        sessionId: sessionId ? String(sessionId) : null
      });
    },
    listLanDevices: function () {
      return invoke("list_lan_devices");
    },
    getServerConfig: function () {
      return invoke("get_server_config");
    },
    saveServerConfig: function (cfg) {
      return invoke("save_server_config", { cfg: cfg });
    },
    testServerConnection: function (serverHost, signalPort, relayPort) {
      return invoke("test_server_connection", {
        serverHost: serverHost == null ? "" : String(serverHost),
        signalPort: signalPort == null ? 21116 : Number(signalPort),
        relayPort: relayPort == null ? 21117 : Number(relayPort)
      });
    },
    fileListLocal: function (path) {
      return invoke("file_list_local", { path: path == null ? null : String(path) });
    },
    fileMkdirLocal: function (parent, name) {
      return invoke("file_mkdir_local", { parent: String(parent), name: String(name) });
    },
    fileDeleteLocal: function (path) {
      return invoke("file_delete_local", { path: String(path) });
    },
    fileRenameLocal: function (path, newName) {
      return invoke("file_rename_local", { path: String(path), newName: String(newName) });
    },
    fileListRemote: function (path, sessionId) {
      return invoke(
        "file_list_remote",
        withSessionId({ path: path == null ? null : String(path) }, sessionId)
      );
    },
    fileMkdirRemote: function (parent, name, sessionId) {
      return invoke(
        "file_mkdir_remote",
        withSessionId({ parent: String(parent), name: String(name) }, sessionId)
      );
    },
    fileDeleteRemote: function (path, sessionId) {
      return invoke("file_delete_remote", withSessionId({ path: String(path) }, sessionId));
    },
    fileRenameRemote: function (path, newName, sessionId) {
      return invoke(
        "file_rename_remote",
        withSessionId({ path: String(path), newName: String(newName) }, sessionId)
      );
    },
    fileUpload: function (localPath, remoteDir, sessionId, conflictPolicy) {
      var args = { localPath: String(localPath), remoteDir: String(remoteDir) };
      if (typeof conflictPolicy === "string" && conflictPolicy) args.conflictPolicy = conflictPolicy;
      return invoke("file_upload", withSessionId(args, sessionId));
    },
    fileDownload: function (remotePath, localDir, sessionId, conflictPolicy) {
      var args = { remotePath: String(remotePath), localDir: String(localDir) };
      if (typeof conflictPolicy === "string" && conflictPolicy) args.conflictPolicy = conflictPolicy;
      return invoke("file_download", withSessionId(args, sessionId));
    },
    fileCancel: function (id, sessionId) {
      return invoke("file_cancel", withSessionId({ id: Number(id) }, sessionId));
    },
    fileListTransfers: function (sessionId) {
      return invoke("file_list_transfers", withSessionId({}, sessionId));
    },
    fileClearFinished: function (sessionId) {
      return invoke("file_clear_finished", withSessionId({}, sessionId));
    },
    fileRemoveTransfer: function (id, sessionId) {
      return invoke("file_remove_transfer", withSessionId({ id: Number(id) }, sessionId));
    },
    terminalOpen: function (cols, rows, name, attach, sessionId) {
      var args = { cols: Number(cols), rows: Number(rows) };
      if (typeof name === "string" && name.length > 0) {
        args.name = name;
      }
      if (typeof attach === "boolean") {
        args.attach = attach;
      }
      return invoke("terminal_open", withSessionId(args, sessionId));
    },
    terminalList: function (sessionId) {
      return invoke("terminal_list", withSessionId({}, sessionId));
    },
    terminalAttach: function (termId, cols, rows, sessionId) {
      return invoke(
        "terminal_attach",
        withSessionId(
          { termId: Number(termId), cols: Number(cols), rows: Number(rows) },
          sessionId
        )
      );
    },
    terminalDetach: function (termId, sessionId) {
      return invoke("terminal_detach", withSessionId({ termId: Number(termId) }, sessionId));
    },
    terminalRename: function (termId, name, sessionId) {
      return invoke(
        "terminal_rename",
        withSessionId({ termId: Number(termId), name: String(name) }, sessionId)
      );
    },
    terminalInput: function (termId, data, sessionId) {
      return invoke(
        "terminal_input",
        withSessionId({ termId: Number(termId), data: String(data) }, sessionId)
      );
    },
    terminalInputBinary: function (termId, dataB64, sessionId) {
      return invoke(
        "terminal_input",
        withSessionId({ termId: Number(termId), dataB64: String(dataB64) }, sessionId)
      );
    },
    terminalResize: function (termId, cols, rows, sessionId) {
      return invoke(
        "terminal_resize",
        withSessionId(
          { termId: Number(termId), cols: Number(cols), rows: Number(rows) },
          sessionId
        )
      );
    },
    terminalClose: function (termId, sessionId) {
      return invoke("terminal_close", withSessionId({ termId: Number(termId) }, sessionId));
    },
    terminalGetLockState: function (sessionId) {
      return invoke("terminal_get_lock_state", withSessionId({}, sessionId));
    },
    terminalUnlock: function (password, username, remember, sessionId) {
      return invoke(
        "terminal_unlock",
        withSessionId(
          {
            password: String(password || ""),
            username: username ? String(username) : null,
            remember: Boolean(remember)
          },
          sessionId
        )
      );
    },
    terminalTryAutoUnlock: function (sessionId) {
      return invoke("terminal_try_auto_unlock", withSessionId({}, sessionId));
    },
    terminalClearSavedPassword: function (deviceKey, sessionId) {
      return invoke(
        "terminal_clear_saved_password",
        withSessionId({ deviceKey: deviceKey ? String(deviceKey) : null }, sessionId)
      );
    },
    terminalListLocalFonts: function () {
      return invoke("terminal_list_local_fonts");
    },
    terminalGetLocalFontBytes: function (fontId, family) {
      return invoke("terminal_get_local_font_bytes", {
        fontId: fontId ? String(fontId) : "",
        family: family ? String(family) : null
      });
    },
    terminalListRemoteFonts: function (sessionId) {
      return invoke("terminal_list_remote_fonts", withSessionId({}, sessionId));
    },
    terminalFetchRemoteFont: function (fontId, sessionId) {
      return invoke(
        "terminal_fetch_remote_font",
        withSessionId({ fontId: String(fontId) }, sessionId)
      );
    },
    terminalGetRemoteFontBytes: function (fontId, sessionId) {
      return invoke(
        "terminal_get_remote_font_bytes",
        withSessionId({ fontId: String(fontId) }, sessionId)
      );
    },
    terminalSetFontPrefs: function (patch) {
      return invoke("terminal_set_font_prefs", { patch: patch || {} });
    },
    portmapList: function (sessionId) {
      return invoke("portmap_list", withSessionId({}, sessionId));
    },
    portmapAdd: function (name, localPort, targetAddr, targetPort, sessionId) {
      return invoke(
        "portmap_add",
        withSessionId(
          {
            name: String(name),
            localPort: Number(localPort),
            targetAddr: String(targetAddr),
            targetPort: Number(targetPort)
          },
          sessionId
        )
      );
    },
    portmapToggle: function (id, enabled, sessionId) {
      return invoke(
        "portmap_toggle",
        withSessionId({ id: Number(id), enabled: Boolean(enabled) }, sessionId)
      );
    },
    portmapDelete: function (id, sessionId) {
      return invoke("portmap_delete", withSessionId({ id: Number(id) }, sessionId));
    },
    focusSessionWindow: function (sessionId) {
      return invoke("focus_session_window", withSessionId({}, sessionId));
    },
    closeSessionWindow: function (lockRemote, sessionId) {
      return invoke(
        "close_session_window",
        withSessionId(
          { lockRemote: typeof lockRemote === "boolean" ? lockRemote : null },
          sessionId
        )
      );
    },
    getAppPrefs: function () {
      return invoke("get_app_prefs");
    },
    getAppInfo: function () {
      return invoke("get_app_info");
    },
    checkForUpdates: function (targetOs) {
      var os = targetOs != null ? String(targetOs).trim() : "";
      return os ? invoke("check_for_updates", { targetOs: os }) : invoke("check_for_updates");
    },
    getCachedRelease: function (targetOs) {
      var os = targetOs != null ? String(targetOs).trim() : "";
      return os ? invoke("get_cached_release", { targetOs: os }) : invoke("get_cached_release");
    },
    startSelfUpdate: function () {
      return invoke("start_self_update");
    },
    cancelSelfUpdate: function () {
      return invoke("cancel_self_update");
    },
    getUpdateMirrorUrl: function () {
      return invoke("get_update_mirror_url");
    },
    saveUpdateMirrorUrl: function (mirrorUrl) {
      return invoke("save_update_mirror_url", { mirrorUrl: String(mirrorUrl || "") });
    },
    getSessionHostVersion: function (sessionId) {
      return invoke("get_session_host_version", withSessionId({}, sessionId));
    },
    triggerRemoteUpdate: function (targetVersion, sessionId) {
      return invoke("trigger_remote_update", withSessionId(
        { targetVersion: targetVersion ? String(targetVersion) : null },
        sessionId
      ));
    },
    cancelRemoteUpdate: function (sessionId) {
      return invoke("cancel_remote_update", withSessionId({}, sessionId));
    },
    onUpdaterProgress: function (cb) {
      return listen("updater://progress", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    saveStreamPrefs: function (patch) {
      return invoke("save_stream_prefs", { patch: patch || {} });
    },
    onStillRefinementPref: function (cb) {
      return listen("session://still-refinement-pref", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    getDeviceSnapshots: function () {
      return invoke("get_device_snapshots");
    },
    getActiveSessionInfo: function (sessionId) {
      return invoke("get_active_session_info", withSessionId({}, sessionId));
    },
    refreshDeviceId: function () {
      return invoke("refresh_device_id");
    },
    setSessionRelayMode: function (forceRelay, sessionId) {
      return invoke(
        "set_session_relay_mode",
        withSessionId({ forceRelay: Boolean(forceRelay) }, sessionId)
      );
    },
    setSessionConnectionMode: function (mode, sessionId) {
      return invoke(
        "set_session_connection_mode",
        withSessionId({ mode: String(mode || "auto") }, sessionId)
      );
    },
    setSessionCodecPref: function (pref, sessionId) {
      return invoke(
        "set_session_codec_pref",
        withSessionId({ pref: String(pref || "auto") }, sessionId)
      );
    },
    saveCodecSelectionPref: function (pref) {
      return invoke("save_codec_selection_pref", { pref: String(pref || "auto") });
    },
    saveConnectionMode: function (mode) {
      return invoke("save_connection_mode", { mode: String(mode || "auto") });
    },
    getUpnpStatus: function () {
      return invoke("get_upnp_status");
    },
    saveUpnpEnabled: function (enabled) {
      return invoke("save_upnp_enabled", { enabled: Boolean(enabled) });
    },
    getProxyPrefs: function () {
      return invoke("get_proxy_prefs");
    },
    saveProxyPrefs: function (req) {
      return invoke("save_proxy_prefs", { req: req || {} });
    },
    requestDeviceWol: function (targetDeviceId) {
      return invoke("request_device_wol", { targetDeviceId: String(targetDeviceId || "") });
    },
    triggerReconnectNow: function (takeover, sessionId) {
      return invoke(
        "trigger_reconnect_now",
        withSessionId({ takeover: typeof takeover === "boolean" ? takeover : null }, sessionId)
      );
    },
    setSessionWatchOnly: function (enabled, sessionId) {
      return invoke(
        "set_session_watch_only",
        withSessionId({ enabled: Boolean(enabled) }, sessionId)
      );
    },
    setSessionMtlsMode: function (enabled, sessionId) {
      return invoke(
        "set_session_mtls_mode",
        withSessionId({ enabled: Boolean(enabled) }, sessionId)
      );
    },
    getGateStatus: function () {
      return invoke("get_gate_status");
    },
    probeAndSaveServer: function (req) {
      return invoke("probe_and_save_server", { req: req || {} });
    },
    fetchAuthConfig: function () {
      return invoke("fetch_auth_config");
    },
    authRegister: function (req) {
      return invoke("auth_register", { req: req || {} });
    },
    authLogin: function (req) {
      return invoke("auth_login", { req: req || {} });
    },
    authLogout: function () {
      return invoke("auth_logout");
    },
    authChangePassword: function (req) {
      return invoke("auth_change_password", { req: req || {} });
    },
    listMyDevices: function () {
      return invoke("list_my_devices");
    },
    renameMyDevice: function (deviceId, alias) {
      return invoke("rename_my_device", {
        deviceId: String(deviceId),
        alias: String(alias)
      });
    },
    removeMyDevice: function (deviceId) {
      return invoke("remove_my_device", { deviceId: String(deviceId) });
    },
    getSecurityPrefs: function () {
      return invoke("get_security_prefs");
    },
    saveSecurityPrefs: function (patch) {
      return invoke("save_security_prefs", { patch: patch || {} });
    },
    renewDeviceCert: function () {
      return invoke("renew_device_cert");
    },
    getGeneralPrefs: function () {
      return invoke("get_general_prefs");
    },
    saveGeneralPrefs: function (patch) {
      return invoke("save_general_prefs", { patch: patch || {} });
    },
    pickTransferStorageDir: function () {
      if (!isTauri) {
        return Promise.resolve(null);
      }
      return invoke("pick_transfer_storage_dir");
    },
    openTransferStorageDir: function () {
      if (!isTauri) {
        return Promise.resolve();
      }
      return invoke("open_transfer_storage_dir");
    },
    openDebugLogDir: function () {
      if (!isTauri) {
        return Promise.resolve();
      }
      return invoke("open_debug_log_dir");
    },
    getServiceStatus: function () {
      return invoke("get_service_status");
    },
    installSystemService: function () {
      return invoke("install_system_service");
    },
    uninstallSystemService: function () {
      return invoke("uninstall_system_service");
    },
    wakeSystemServices: function () {
      return invoke("wake_system_services");
    },
    consumeTrayPermCheck: function () {
      return invoke("consume_tray_perm_check");
    },
    quitAppCompletely: function () {
      return invoke("quit_app_completely");
    },
    getClientLockStatus: function () {
      return invoke("get_client_lock_status");
    },
    getPrivacyCustomImage: function () {
      return invoke("get_privacy_custom_image");
    },
    savePrivacyCustomImage: function (dataUrl) {
      return invoke("save_privacy_custom_image", { dataUrl: String(dataUrl || "") });
    },
    setSessionPrivacyMode: function (mode, preset, customImageDataUrl, persist, sessionId) {
      return invoke(
        "set_session_privacy_mode",
        withSessionId(
          {
            mode: String(mode || "off"),
            preset: preset ? String(preset) : null,
            customImageDataUrl: customImageDataUrl ? String(customImageDataUrl) : null,
            persist: typeof persist === "boolean" ? persist : true
          },
          sessionId
        )
      );
    },
    setSessionHostMute: function (muted, restoreOnExit, persist, sessionId) {
      return invoke(
        "set_session_host_mute",
        withSessionId(
          {
            muted: Boolean(muted),
            restoreOnExit: typeof restoreOnExit === "boolean" ? restoreOnExit : null,
            persist: typeof persist === "boolean" ? persist : true
          },
          sessionId
        )
      );
    },
    setSessionPeripherals: function (opts, sessionId) {
      var o = opts || {};
      return invoke(
        "set_session_peripherals",
        withSessionId(
          {
            sendSystemShortcuts: typeof o.sendSystemShortcuts === "boolean" ? o.sendSystemShortcuts : null,
            shortcutExceptions: Array.isArray(o.shortcutExceptions) ? o.shortcutExceptions : null,
            mouseMode: typeof o.mouseMode === "string" ? o.mouseMode : null,
            persist: typeof o.persist === "boolean" ? o.persist : true
          },
          sessionId
        )
      );
    },
    setSessionShortcutTapSuspended: function (suspended) {
      return invoke("set_session_shortcut_tap_suspended", {
        suspended: Boolean(suspended)
      });
    },
    listSessionDisplays: function (sessionId) {
      return invoke("list_session_displays", withSessionId({}, sessionId));
    },
    switchSessionDisplay: function (displayId, sessionId) {
      return invoke(
        "switch_session_display",
        withSessionId({ displayId: Number(displayId) }, sessionId)
      );
    },
    createSessionVirtualDisplay: function (width, height, hidpi, sessionId) {
      return invoke(
        "create_session_virtual_display",
        withSessionId(
          {
            width: width ? Number(width) : null,
            height: height ? Number(height) : null,
            hidpi: typeof hidpi === "boolean" ? hidpi : true
          },
          sessionId
        )
      );
    },
    removeSessionVirtualDisplay: function (displayId, sessionId) {
      return invoke(
        "remove_session_virtual_display",
        withSessionId({ displayId: Number(displayId) }, sessionId)
      );
    },
    lockClient: function (password) {
      return invoke("lock_client", { password: password == null ? null : String(password) });
    },
    unlockClient: function (password) {
      return invoke("unlock_client", { password: String(password || "") });
    },
    changeClientLockPassword: function (currentPassword, newPassword) {
      return invoke("change_client_lock_password", {
        currentPassword: currentPassword == null ? null : String(currentPassword),
        newPassword: String(newPassword || "")
      });
    },
    onClientLockChanged: function (cb) {
      return listen("client://lock-changed", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    reconnectLastSession: function (takeover, sessionId) {
      return invoke(
        "reconnect_last_session",
        withSessionId({ takeover: typeof takeover === "boolean" ? takeover : null }, sessionId)
      );
    },
    onTrayOpenPermissions: function (cb) {
      return listen("tray://open-permissions", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onServiceStatus: function (cb) {
      return listen("service://status", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onGateStatus: function (cb) {
      return listen("gate://status", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onSessionUpdate: function (cb) {
      return listenScoped("session://update", cb);
    },
    onHostUpdate: function (cb) {
      return listen("host://update", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onControllersChanged: function (cb) {
      return listen("host://controllers-changed", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onLanDevices: function (cb) {
      return listen("lan://devices", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onDeviceStatusChanged: function (cb) {
      return listen("device://status-changed", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onDeviceWolChanged: function (cb) {
      return listen("device://wol-changed", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onDeviceControlState: function (cb) {
      return listen("signal://device-control-state", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onAuthKicked: function (cb) {
      return listen("auth://kicked", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onServerStatus: function (cb) {
      return listen("server://status", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onFileEvent: function (cb) {
      return listenScoped("file://event", cb);
    },
    onTerminalEvent: function (cb) {
      return listenScoped("terminal://event", cb);
    },
    onPortmapUpdate: function (cb) {
      return listenScoped("portmap://update", cb);
    },
    onPortmapConflict: function (cb) {
      return listenScoped("portmap://conflict", cb);
    },
    onActiveSessionsList: function (cb) {
      return listen("session://active-list", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onActiveSessionState: function (cb) {
      return listenScoped("session://active-state", cb);
    },
    onSessionFullscreenChanged: function (cb) {
      return listenScoped("session://fullscreen-changed", cb);
    },
    onSessionScaleFactorChanged: function (cb) {
      return listenScoped("session://scale-factor-changed", cb);
    },
    onDeviceSnapshots: function (cb) {
      return listen("device://snapshots", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onDockConnectDevice: function (cb) {
      return listen("dock://connect-device", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onUpdateRestartRequired: function (cb) {
      return listen("app://update-restart-required", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    restartAppForUpdate: function () {
      return invoke("restart_app_for_update");
    },
    windowModeGetState: function (sessionId) {
      return invoke("window_mode_get_state", withSessionId({}, sessionId));
    },
    windowModeListApps: function (sessionId) {
      return invoke("window_mode_list_apps", withSessionId({}, sessionId));
    },
    windowModeGetAppIcons: function (appIds, sessionId) {
      return invoke(
        "window_mode_get_app_icons",
        withSessionId({ appIds: Array.isArray(appIds) ? appIds.map(String) : [] }, sessionId)
      );
    },
    windowModeOpenApp: function (appId, displayScheme, sessionId) {
      return invoke(
        "window_mode_open_app",
        withSessionId(
          {
            appId: String(appId || ""),
            displayScheme: displayScheme ? String(displayScheme) : null
          },
          sessionId
        )
      );
    },
    windowModeCloseApp: function (appId, quitApp, sessionId) {
      return invoke(
        "window_mode_close_app",
        withSessionId(
          {
            appId: String(appId || ""),
            quitApp: typeof quitApp === "boolean" ? quitApp : false
          },
          sessionId
        )
      );
    },
    windowModeFocusApp: function (appId, windowId, sessionId) {
      return invoke(
        "window_mode_focus_app",
        withSessionId(
          {
            appId: String(appId || ""),
            windowId: typeof windowId === "number" ? windowId : null
          },
          sessionId
        )
      );
    },
    windowModeSetAudio: function (enabled, muteHost, mode, sessionId) {
      return invoke(
        "window_mode_set_audio",
        withSessionId(
          {
            enabled: Boolean(enabled),
            muteHost: Boolean(muteHost),
            mode: mode ? String(mode) : null
          },
          sessionId
        )
      );
    },
    windowModeSetDisplayScheme: function (scheme, rescueToMain, sessionId) {
      return invoke(
        "window_mode_set_display_scheme",
        withSessionId(
          {
            scheme: String(scheme || "physical_screen"),
            rescueToMain: Boolean(rescueToMain)
          },
          sessionId
        )
      );
    },
    windowModeRescueWindows: function (sessionId) {
      return invoke("window_mode_rescue_windows", withSessionId({}, sessionId));
    },
    windowModeCloseAll: function (sessionId) {
      return invoke("window_mode_close_all", withSessionId({}, sessionId));
    },
    windowModeSetPickerOpen: function (open, sessionId) {
      return invoke(
        "window_mode_set_picker_open",
        withSessionId({ open: Boolean(open) }, sessionId)
      );
    },
    windowModeGetSecurityConfig: function (sessionId) {
      return invoke("window_mode_get_security_config", withSessionId({}, sessionId));
    },
    windowModeUnlockDesktop: function (
      password,
      username,
      remember,
      enablePrivacyAfter,
      privacyModeAfter,
      sessionId
    ) {
      return invoke(
        "window_mode_unlock_desktop",
        withSessionId(
          {
            password: String(password || ""),
            username: username ? String(username) : null,
            remember: Boolean(remember),
            enablePrivacyAfter: Boolean(enablePrivacyAfter),
            privacyModeAfter: privacyModeAfter ? String(privacyModeAfter) : null
          },
          sessionId
        )
      );
    },
    windowModeUnlockDesktopWithSavedPassword: function (
      username,
      enablePrivacyAfter,
      privacyModeAfter,
      sessionId
    ) {
      return invoke(
        "window_mode_unlock_desktop_with_saved_password",
        withSessionId(
          {
            username: username ? String(username) : null,
            enablePrivacyAfter: Boolean(enablePrivacyAfter),
            privacyModeAfter: privacyModeAfter ? String(privacyModeAfter) : null
          },
          sessionId
        )
      );
    },
    windowModeSetLockOnExit: function (enabled, sessionId) {
      return invoke(
        "window_mode_set_lock_on_exit",
        withSessionId({ enabled: Boolean(enabled) }, sessionId)
      );
    },
    onLockOnExitPref: function (cb) {
      return listenScoped("session://lock-on-exit-pref", cb, function (payload) {
        if (typeof payload === "boolean") return payload;
        if (payload && typeof payload === "object") {
          if (typeof payload.lockOnExit === "boolean") return payload.lockOnExit;
          if (typeof payload.lock_on_exit === "boolean") return payload.lock_on_exit;
        }
        return payload;
      });
    },
    onCapsLockBaseline: function (cb) {
      return listenScoped("session://caps-lock-baseline", cb, function (payload) {
        if (typeof payload === "boolean") return payload;
        if (payload && typeof payload === "object" && typeof payload.capsLock === "boolean") {
          return payload.capsLock;
        }
        return payload;
      });
    },
    onWindowModeDesktopUnlockResult: function (cb) {
      return listen("window-mode://desktop-unlock-result", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onWindowModeOpenPrivacyStyle: function (cb) {
      return listen("window-mode://open-privacy-style", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onWindowModeOpenDesktopUnlock: function (cb) {
      return listen("window-mode://open-desktop-unlock", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onWindowModeState: function (cb) {
      return listen("window-mode://state", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onWindowModeActiveApps: function (cb) {
      return listen("window-mode://active-apps", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onWindowModeAppIcons: function (cb) {
      return listen("window-mode://app-icons", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onWindowModeOpenResult: function (cb) {
      return listen("window-mode://open-result", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onWindowModeError: function (cb) {
      return listen("window-mode://error", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onWindowModePickerForceClose: function (cb) {
      return listen("window-mode://picker-force-close", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    onWindowModeOpenPickerRequest: function (cb) {
      return listen("window-mode://open-picker-request", function (ev) {
        if (typeof cb === "function") {
          cb(ev && ev.payload !== undefined ? ev.payload : ev);
        }
      });
    },
    emitToMain: emitToMain
  };
})(window);
