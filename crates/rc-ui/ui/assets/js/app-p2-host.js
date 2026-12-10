/* app-p2-host.js —— P2 远程协助页、服务器设备码、被控服务状态、审批与验证码弹窗 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  /* ── 设备码与服务器连接状态 ──────────────────────────────────── */
  function getConnectedDeviceCode(ctx) {
    var srv = ctx.state.serverStatus;
    if (srv && srv.state === "connected") {
      if (srv.deviceIdFormatted) return String(srv.deviceIdFormatted);
      if (srv.deviceId) return ns.formatDeviceId(srv.deviceId);
    }
    return null;
  }

  function getCachedDeviceCode(ctx) {
    var srv = ctx.state.serverStatus;
    if (srv) {
      if (srv.deviceIdFormatted) return String(srv.deviceIdFormatted);
      if (srv.deviceId) return ns.formatDeviceId(srv.deviceId);
    }
    return ctx.state.lastDeviceCode || null;
  }

  function renderP2DeviceId(ctx) {
    var p2DeviceId = ctx.dom.p2DeviceId;
    var p2DeviceSub = ctx.dom.p2DeviceSub;
    if (!p2DeviceId || !ctx.IS_TAURI) return;
    var srv = ctx.state.serverStatus;
    var srvState = srv && srv.state ? String(srv.state) : "disabled";
    var connectedCode = getConnectedDeviceCode(ctx);
    var cachedCode = getCachedDeviceCode(ctx);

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
      var cfgRow = ns.el("div", "p2__id-sub-row");
      cfgRow.appendChild(ns.el("span", null, "配置服务器以获取设备 ID"));
      var cfgBtn = ns.el("button", "p2__id-sub-link", "去配置");
      cfgBtn.type = "button";
      cfgBtn.addEventListener("click", function () {
        ns.openWindow(ctx, "settings");
      });
      cfgRow.appendChild(cfgBtn);
      p2DeviceSub.appendChild(cfgRow);
      hasSub = true;
    } else if (srvState === "connecting" && cachedCode) {
      p2DeviceSub.appendChild(ns.el("div", "p2__id-sub-row", "正在连接服务器…"));
      hasSub = true;
    }

    var lanAddr =
      ctx.state.hostStatus && ctx.state.hostStatus.enabled && ctx.state.hostStatus.displayAddr
        ? String(ctx.state.hostStatus.displayAddr)
        : "";
    if (lanAddr) {
      var lanRow = ns.el("div", "p2__id-sub-row");
      lanRow.appendChild(ns.el("span", "p2__id-sub-lan", "局域网：" + lanAddr));
      p2DeviceSub.appendChild(lanRow);
      hasSub = true;
    }

    p2DeviceSub.hidden = !hasSub;
  }

  function applyServerStatus(ctx, snap) {
    if (!snap) return;
    if (
      typeof snap.revision === "number" &&
      snap.revision > 0 &&
      snap.revision < ctx.runtime.lastServerRev
    ) {
      return;
    }
    if (typeof snap.revision === "number" && snap.revision > ctx.runtime.lastServerRev) {
      ctx.runtime.lastServerRev = snap.revision;
    }
    var prevState = ctx.state.serverStatus && ctx.state.serverStatus.state;
    var prevDeviceId = ctx.state.serverStatus && ctx.state.serverStatus.deviceId;
    var code = snap.deviceIdFormatted
      ? String(snap.deviceIdFormatted)
      : snap.deviceId
        ? ns.formatDeviceId(snap.deviceId)
        : null;
    if (code) ctx.state.lastDeviceCode = code;
    ctx.state.serverStatus = snap;
    renderP2DeviceId(ctx);
    if (
      snap.state === "connected" &&
      (prevState !== "connected" || (snap.deviceId && snap.deviceId !== prevDeviceId))
    ) {
      ns.refreshMyDevices(ctx);
    }
  }

  /* ── 验证码设置与连接审批弹窗 ────────────────────────────────── */
  var MIN_CUSTOM_HOST_PASSWORD_LEN = 8;
  var MAX_CUSTOM_HOST_PASSWORD_LEN = 64;

  function validateCustomHostPassword(raw) {
    var s = raw == null ? "" : String(raw);
    if (s.length === 0) return null;
    if (/[\u0000-\u001F\u007F-\u009F]/.test(s)) {
      return "自定义验证码不能包含控制字符";
    }
    if (/\s/.test(s)) {
      return "自定义验证码不能包含空格或空白字符";
    }
    if (/[^\x21-\x7E]/.test(s)) {
      return "自定义验证码仅支持英文字母、数字及常用英文符号";
    }
    if (s.length < MIN_CUSTOM_HOST_PASSWORD_LEN) {
      return "自定义验证码长度至少为 8 个字符";
    }
    if (s.length > MAX_CUSTOM_HOST_PASSWORD_LEN) {
      return "自定义验证码长度不能超过 64 个字符";
    }
    return null;
  }

  function extractModalErrorMessage(err) {
    if (!err) return "操作失败，请重试";
    if (typeof err === "string") return err;
    try {
      if (typeof err.message === "string" && err.message) return err.message;
      if (
        typeof window !== "undefined" &&
        window.RCErrorDisplay &&
        typeof window.RCErrorDisplay.formatSummary === "function"
      ) {
        var summary = window.RCErrorDisplay.formatSummary(err);
        if (summary) return summary;
      }
      return String(err);
    } catch (_) {
      return "操作失败，请重试";
    }
  }

  function openCodeSettingsModal(ctx, opts) {
    var options = opts || {};
    var curPw =
      (ctx.state.hostStatus && ctx.state.hostStatus.customPassword && ctx.state.hostStatus.password) ||
      "";
    var field = ns.createPasswordField({
      value: curPw,
      placeholder: "输入 8–64 位自定义验证码（留空则关闭密码）",
      ariaLabel: "自定义验证码"
    });
    var input = field.input;
    input.maxLength = MAX_CUSTOM_HOST_PASSWORD_LEN;

    var errEl = ns.el("p", "rc-modal__error rc-modal__error--spaced");
    errEl.setAttribute("role", "alert");
    errEl.hidden = true;

    var bodyWrap = ns.el("div");
    bodyWrap.appendChild(field.wrap);
    bodyWrap.appendChild(errEl);

    var setInlineError = function (msg) {
      errEl.textContent = msg || "";
      errEl.hidden = !msg;
    };

    var actions = ns.el("div", "rc-modal__actions rc-modal__actions--split");
    var regenBtn = ns.el("button", "rc-btn rc-btn--secondary", "刷新临时验证码");
    regenBtn.type = "button";

    var right = ns.el("div", "rc-modal__actions-right");
    var cancelBtn = ns.el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var saveBtn = ns.el("button", "rc-btn rc-btn--primary", "保存自定义");
    saveBtn.type = "button";
    right.appendChild(cancelBtn);
    right.appendChild(saveBtn);

    actions.appendChild(regenBtn);
    actions.appendChild(right);

    var submitting = false;
    var closed = false;
    var myModal = null;
    var isStillOpen = function () {
      return !closed && myModal != null && ctx.runtime.activeModal === myModal;
    };
    var setSubmitting = function (busy) {
      submitting = busy;
      input.disabled = busy;
      saveBtn.disabled = busy;
      cancelBtn.disabled = busy;
      regenBtn.disabled = busy;
    };

    var handleCancel = function () {
      if (submitting) return;
      closed = true;
      ns.closeModal(ctx);
    };

    var submitHostPassword = function (password, regenerate, successMsg, errPrefix) {
      if (submitting) return;
      setInlineError("");
      setSubmitting(true);
      var pending;
      try {
        pending = Promise.resolve(ctx.Bridge.setHostPassword(password, regenerate));
      } catch (syncErr) {
        pending = Promise.reject(syncErr);
      }
      pending
        .then(function (snap) {
          var wasOpen = isStillOpen();
          submitting = false;
          if (wasOpen) {
            closed = true;
            ns.closeModal(ctx, true);
          }
          applyHostStatus(ctx, snap, { preserveActiveApproval: !wasOpen });
          ns.toast(ctx, successMsg);
        })
        .catch(function (err) {
          setSubmitting(false);
          var detail = extractModalErrorMessage(err);
          var msg = errPrefix ? errPrefix + detail : detail;
          if (isStillOpen()) {
            setInlineError(msg);
            if (typeof input.focus === "function") input.focus();
          } else {
            ns.toast(ctx, msg);
          }
        });
    };

    regenBtn.addEventListener("click", function () {
      submitHostPassword(null, true, "已生成新的临时验证码", "刷新验证码失败：");
    });

    var saveCustom = function () {
      if (submitting) return;
      var val = input.value;
      var errMsg = validateCustomHostPassword(val);
      if (errMsg) {
        setInlineError(errMsg);
        if (typeof input.focus === "function") input.focus();
        return;
      }
      submitHostPassword(
        val.length > 0 ? val : null,
        false,
        val.length > 0 ? "已保存自定义验证码" : "已关闭密码（仅机主审批）",
        "保存验证码失败："
      );
    };

    input.addEventListener("input", function () {
      if (!errEl.hidden) setInlineError("");
    });
    cancelBtn.addEventListener("click", handleCancel);
    saveBtn.addEventListener("click", saveCustom);
    input.addEventListener("keydown", function (e) {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter") {
        e.preventDefault();
        saveCustom();
      }
    });

    ns.showModal(ctx, {
      title: "验证码设置",
      desc: "可重新生成 8 位临时验证码，或设置 8–64 位不含空格的固定自定义验证码（留空仅机主审批）。",
      content: bodyWrap,
      actions: actions,
      focusEl: input,
      canDismiss: function () {
        return !submitting;
      },
      onCancel: options.onCancel
    });
    myModal = ctx.runtime.activeModal;
  }

  function openApprovalModal(ctx, prompt) {
    if (!prompt || prompt.generation == null) return;
    if (ctx.runtime.activeApprovalGen === prompt.generation) return;

    var meta = ns.el("div", "rc-modal__meta");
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
      var r = ns.el("div", "rc-modal__meta-row");
      r.appendChild(ns.el("span", "rc-modal__meta-label", pair[0]));
      r.appendChild(ns.el("span", "rc-modal__meta-val", pair[1]));
      meta.appendChild(r);
    });

    var actions = ns.el("div", "rc-modal__actions");
    var rejectBtn = ns.el("button", "rc-btn rc-btn--secondary", "拒绝");
    rejectBtn.type = "button";
    var acceptBtn = ns.el("button", "rc-btn rc-btn--primary", "接受");
    acceptBtn.type = "button";
    actions.appendChild(rejectBtn);
    actions.appendChild(acceptBtn);

    var gen = prompt.generation;
    var respond = function (accepted) {
      ns.closeModal(ctx);
      ctx.Bridge.respondApproval(gen, accepted)
        .then(function () {
          ns.toast(ctx, accepted ? "已同意远程控制请求" : "已拒绝远程控制请求");
        })
        .catch(function (err) {
          ns.toast(ctx, "审批提交失败：" + err);
        });
    };

    rejectBtn.addEventListener("click", function () {
      respond(false);
    });
    acceptBtn.addEventListener("click", function () {
      respond(true);
    });

    ns.showModal(ctx, {
      title: "收到远程控制请求",
      desc: "是否允许对方控制本机屏幕与输入？",
      content: meta,
      actions: actions,
      dismissible: false,
      approvalGeneration: gen,
      focusEl: acceptBtn
    });
  }

  /* ── 被控端启停与状态更新 ───────────────────────────────────── */
  function enableHostService(ctx) {
    var p2Allow = ctx.dom.p2Allow;
    if (p2Allow) p2Allow.disabled = true;
    return ctx.Bridge.setHostEnabled(true)
      .then(function (snap) {
        applyHostStatus(ctx, snap);
        ns.toast(ctx, snap && snap.enabled ? "已开启本机被控服务" : "已关闭本机被控服务");
      })
      .catch(function (err) {
        if (p2Allow) p2Allow.checked = false;
        ctx.state.allowAssist = false;
        renderP2Body(ctx);
        ns.toast(ctx, "开启被控服务失败：" + err);
      })
      .then(function () {
        if (p2Allow) p2Allow.disabled = false;
      });
  }

  function applyHostStatus(ctx, snap, opts) {
    if (!snap) return;
    var dom = ctx.dom;
    ctx.state.hostStatus = snap;
    ctx.state.allowAssist = Boolean(snap.enabled);
    if (dom.p2Allow) dom.p2Allow.checked = ctx.state.allowAssist;

    renderP2DeviceId(ctx);

    if (dom.p2VerifyMode) {
      var idx = snap.customPassword ? 1 : 0;
      dom.p2VerifyMode.selectedIndex = idx;
      ctx.state.verifyMode = idx;
    }

    if (dom.p2Refresh) {
      dom.p2Refresh.textContent = "";
      if (snap.connectedPeer) {
        var wrap = ns.el("span", "p2__refresh-row");
        wrap.appendChild(document.createTextNode("已连接：" + snap.connectedPeer));
        var discBtn = ns.el("button", "rc-btn rc-btn--secondary p2__disconnect-btn", "断开");
        discBtn.type = "button";
        discBtn.addEventListener("click", function () {
          ctx.Bridge.disconnectHostClient()
            .then(function () {
              ns.toast(ctx, "已断开当前控制端");
            })
            .catch(function (err) {
              ns.toast(ctx, "断开失败：" + err);
            });
        });
        wrap.appendChild(discBtn);
        dom.p2Refresh.appendChild(wrap);
      } else if (snap.customPassword) {
        dom.p2Refresh.textContent = snap.password ? "已启用自定义验证码" : "当前未设置密码（仅机主审批）";
      } else {
        dom.p2Refresh.textContent = "每次远控结束刷新";
      }
    }

    renderP2Body(ctx);
    renderP2Code(ctx);

    if (snap.pendingApproval) {
      openApprovalModal(ctx, snap.pendingApproval);
    } else if (!(opts && opts.preserveActiveApproval) && ctx.runtime.activeApprovalGen != null) {
      ns.closeModal(ctx);
    }
  }

  function refreshHostStatus(ctx) {
    if (!ctx.IS_TAURI || typeof ctx.Bridge.getHostStatus !== "function") {
      return Promise.resolve();
    }
    return ctx.Bridge.getHostStatus()
      .then(function (snap) {
        applyHostStatus(ctx, snap);
      })
      .catch(function () {});
  }

  function handleHostUpdate(ctx, ev) {
    if (!ev || !ev.kind) return;
    if (ev.kind === "approval_requested") {
      openApprovalModal(ctx, ev);
      return;
    }
    if (ev.kind === "approval_cancelled") {
      if (ctx.runtime.activeApprovalGen === ev.generation) {
        ns.closeModal(ctx);
        ns.toast(ctx, "连接审批已取消或超时");
      }
      return;
    }
    if (ev.kind === "client_connected") {
      if (ctx.runtime.activeApprovalGen != null) ns.closeModal(ctx);
      ns.toast(ctx, "控制端已连接" + (ev.remote_addr ? "：" + ev.remote_addr : ""));
      refreshHostStatus(ctx);
      return;
    }
    if (ev.kind === "owner_connected") {
      if (ctx.runtime.activeApprovalGen != null) ns.closeModal(ctx);
      ns.toast(ctx, "我的设备（" + (ev.caller_device_id || "--") + "）已通过免密自控接入");
      refreshHostStatus(ctx);
      return;
    }
    if (ev.kind === "client_disconnected") {
      ns.toast(ctx, "控制端已断开" + (ev.reason ? "：" + ev.reason : ""));
      refreshHostStatus(ctx);
      return;
    }
    if (ev.kind === "password_rotated") {
      if (ctx.state.hostStatus && typeof ev.password === "string") {
        ctx.state.hostStatus.password = ev.password;
        renderP2Code(ctx);
      }
      refreshHostStatus(ctx);
      return;
    }
    if (ev.kind === "listening" || ev.kind === "stopped") {
      refreshHostStatus(ctx);
      return;
    }
    if (ev.kind === "error") {
      var hostUiErr = ev.ui_error || ev.uiError || null;
      if (window.RCErrorDisplay && hostUiErr) {
        window.RCErrorDisplay.present(hostUiErr, {
          toastFn: function (msg) {
            ns.toast(ctx, msg);
          },
          onAction: function (action) {
            if (action === "open_permissions" && typeof ctx.Bridge.checkPermissions === "function") {
              ctx.Bridge.checkPermissions()
                .then(function (perms) {
                  if (perms && perms.platformSupported) {
                    ns.openPermissionModal(ctx, perms, { enableHostOnReady: false, startup: false });
                  }
                })
                .catch(function () {});
            } else if (action === "open_settings") {
              ns.openWindow(ctx, "settings");
            }
          }
        });
      } else {
        ns.toast(ctx, "被控端错误：" + (ev.message || "未知错误"));
      }
    }
  }

  /* ── P2 界面渲染与交互绑定（§6 P2）──────────────────────────── */
  /* 掩码字符数 = 明文长度（等宽显示下不跳动） */
  function maskedCode(code) {
    return new Array(code.length + 1).join("•");
  }

  function renderP2Body(ctx) {
    var dom = ctx.dom;
    dom.p2Body.classList.toggle("is-disabled", !ctx.state.allowAssist);
    /* 关闭时右侧验证码区不可交互；#p2DeviceSub 内的「去配置」及 #p2RefreshId 始终保持可点击 */
    var controls = dom.p2Body.querySelectorAll("button, input, select");
    Array.prototype.forEach.call(controls, function (c) {
      if (dom.p2DeviceSub && dom.p2DeviceSub.contains(c)) {
        c.disabled = false;
        return;
      }
      if (dom.p2RefreshId && c === dom.p2RefreshId) {
        c.disabled = ctx.runtime.refreshingDeviceId;
        return;
      }
      c.disabled = !ctx.state.allowAssist;
    });
    dom.p2Body.setAttribute("aria-disabled", ctx.state.allowAssist ? "false" : "true");
  }

  function renderP2SessionBar(ctx) {
    var dom = ctx.dom;
    if (typeof ns.renderP2MultiSessionStrip === "function" && ns.renderP2MultiSessionStrip(ctx)) {
      return;
    }
    var list = typeof ns.getActiveSessions === "function" ? ns.getActiveSessions(ctx) : [];
    var activeSession = list[0] || null;
    if (!dom.p2SessionBar) return;
    var active = Boolean(activeSession && activeSession.active);
    dom.p2SessionBar.hidden = !active;
    if (!active) return;
    var label = activeSession.deviceName || activeSession.target || "远端设备";
    if (dom.p2SessionText) {
      if (activeSession.phase === "reconnecting") {
        dom.p2SessionText.textContent = "正在自动重连 " + label + "…";
      } else if (!activeSession.connected) {
        dom.p2SessionText.textContent = "正在连接 " + label + "…";
      } else {
        dom.p2SessionText.textContent = "正在远控 " + label;
      }
    }
    var canTools = Boolean(activeSession.active && !activeSession.watchOnly);
    if (dom.p2OpenAppWindows) {
      var activeAppCnt =
        typeof ns.getActiveAppWindowCountForDevice === "function"
          ? ns.getActiveAppWindowCountForDevice(ctx, {
              deviceKey: activeSession.deviceKey || "",
              addr: activeSession.target || "",
              deviceId: activeSession.target || "",
              name: activeSession.deviceName || activeSession.target || ""
            })
          : 0;
      dom.p2OpenAppWindows.hidden = !canTools;
      dom.p2OpenAppWindows.disabled = !canTools;
      dom.p2OpenAppWindows.textContent =
        activeAppCnt > 0 ? "应用窗口 (" + activeAppCnt + ")" : "应用窗口";
    }
    var perms = activeSession.toolPermissions || {
      allowFileTransfer: true,
      allowTerminal: true,
      allowPortMap: true
    };
    [
      {
        btn: dom.p2OpenTransfer,
        allowed: perms.allowFileTransfer !== false,
        okTitle: "文件传输",
        deniedTitle: "被控端已禁止本次远程协助使用文件传输"
      },
      {
        btn: dom.p2OpenTerminal,
        allowed: perms.allowTerminal !== false,
        okTitle: "终端",
        deniedTitle: "远程终端仅限本人账号使用"
      },
      {
        btn: dom.p2OpenPortmap,
        allowed: perms.allowPortMap !== false,
        okTitle: "端口映射",
        deniedTitle: "端口映射仅限本人账号使用"
      }
    ].forEach(function (entry) {
      if (!entry.btn) return;
      entry.btn.hidden = !canTools;
      var enabled = canTools && entry.allowed;
      entry.btn.disabled = !enabled;
      entry.btn.classList.toggle("is-disabled", canTools && !entry.allowed);
      entry.btn.title = canTools && !entry.allowed ? entry.deniedTitle : entry.okTitle;
    });
  }

  function renderP2Code(ctx) {
    var dom = ctx.dom;
    var real =
      ctx.IS_TAURI && ctx.state.hostStatus
        ? ctx.state.hostStatus.password || ""
        : ctx.MOCK.assist.code;
    if (ctx.IS_TAURI && ctx.state.hostStatus && !real) {
      dom.p2Code.textContent = "无密码";
    } else {
      dom.p2Code.textContent = ctx.state.codeVisible ? real : maskedCode(real);
    }
    dom.p2Eye.setAttribute("aria-pressed", ctx.state.codeVisible ? "false" : "true");
    dom.p2Eye.setAttribute("aria-label", ctx.state.codeVisible ? "隐藏验证码" : "显示验证码");
    dom.p2Eye.title = dom.p2Eye.getAttribute("aria-label");
    /* eye = 当前明文（点击转为掩码）/ eye-off = 当前掩码 */
    var use = dom.p2Eye.querySelector("use");
    if (use) {
      var href = ctx.state.codeVisible ? "#i-eye" : "#i-eye-off";
      use.setAttribute("href", href);
      use.setAttributeNS("http://www.w3.org/1999/xlink", "xlink:href", href);
    }
  }

  function closeHistory(ctx) {
    if (ctx.runtime.p2History) {
      ctx.runtime.p2History.hidden = true;
    }
    if (ctx.dom.p2HistoryBtn) {
      ctx.dom.p2HistoryBtn.setAttribute("aria-expanded", "false");
    }
  }

  function updateConnectState(ctx) {
    if (!ctx.dom.p2Connect || !ctx.dom.p2PeerInput) return;
    var val = ctx.dom.p2PeerInput.value.trim();
    var targetBusy =
      val.length > 0 && typeof ns.isTargetLaunching === "function"
        ? ns.isTargetLaunching(ctx, val)
        : false;
    ctx.dom.p2Connect.disabled = val.length === 0 || targetBusy;
  }

  function wireP2(ctx) {
    var dom = ctx.dom;
    if (dom.p2PeerInput) {
      dom.p2PeerInput.placeholder = "请输入 9 位设备码";
    }

    if (dom.p2FocusSession) {
      dom.p2FocusSession.addEventListener("click", function () {
        var list = typeof ns.getActiveSessions === "function" ? ns.getActiveSessions(ctx) : [];
        var primary = list[0] || null;
        ns.focusSessionWindow(ctx, primary && primary.sessionId ? primary.sessionId : null);
      });
    }

    if (dom.p2DisconnectSession) {
      dom.p2DisconnectSession.addEventListener("click", function () {
        var list = typeof ns.getActiveSessions === "function" ? ns.getActiveSessions(ctx) : [];
        var primary = list[0] || null;
        ns.disconnectActiveSession(ctx, {
          sessionId: primary && primary.sessionId ? primary.sessionId : null
        });
      });
    }

    if (dom.p2OpenAppWindows) {
      dom.p2OpenAppWindows.addEventListener("click", function () {
        if (typeof ns.openAppWindowPicker === "function") {
          var list = typeof ns.getActiveSessions === "function" ? ns.getActiveSessions(ctx) : [];
          var primary = list[0] || null;
          ns.openAppWindowPicker(ctx, null, {
            sessionId: primary && primary.sessionId ? primary.sessionId : null,
            useActiveSession: true,
            forceOpen: true
          });
        }
      });
    }
    if (dom.p2OpenTransfer) {
      dom.p2OpenTransfer.addEventListener("click", function () {
        var list = typeof ns.getActiveSessions === "function" ? ns.getActiveSessions(ctx) : [];
        var primary = list[0] || null;
        ns.openWindow(ctx, "transfer", primary && primary.sessionId ? primary.sessionId : null);
      });
    }
    if (dom.p2OpenTerminal) {
      dom.p2OpenTerminal.addEventListener("click", function () {
        var list = typeof ns.getActiveSessions === "function" ? ns.getActiveSessions(ctx) : [];
        var primary = list[0] || null;
        ns.openWindow(ctx, "terminal", primary && primary.sessionId ? primary.sessionId : null);
      });
    }
    if (dom.p2OpenPortmap) {
      dom.p2OpenPortmap.addEventListener("click", function () {
        var list = typeof ns.getActiveSessions === "function" ? ns.getActiveSessions(ctx) : [];
        var primary = list[0] || null;
        ns.openWindow(ctx, "portmap", primary && primary.sessionId ? primary.sessionId : null);
      });
    }

    if (dom.p2RefreshId) {
      dom.p2RefreshId.addEventListener("click", function () {
        if (ctx.IS_TAURI) {
          if (ctx.runtime.refreshingDeviceId) return;
          if (typeof ctx.Bridge.refreshDeviceId !== "function") {
            ns.toast(ctx, "当前版本暂不支持刷新设备 ID");
            return;
          }
          ctx.runtime.refreshingDeviceId = true;
          dom.p2RefreshId.disabled = true;
          dom.p2RefreshId.classList.add("is-spinning");
          ctx.Bridge.refreshDeviceId()
            .then(
              function (snap) {
                ctx.state.lastDeviceCode = null;
                applyServerStatus(ctx, snap);
                ns.toast(ctx, "已更换新的设备 ID");
              },
              function (err) {
                ns.toast(ctx, "刷新设备 ID 失败：" + err);
              }
            )
            .then(function () {
              ctx.runtime.refreshingDeviceId = false;
              dom.p2RefreshId.disabled = false;
              dom.p2RefreshId.classList.remove("is-spinning");
            });
          return;
        }
        var randId = String(Math.floor(100000000 + Math.random() * 900000000));
        var formatted = ns.formatDeviceId(randId);
        if (dom.p2DeviceId) {
          dom.p2DeviceId.textContent = formatted;
          dom.p2DeviceId.title = formatted;
        }
        ns.toast(ctx, "已更换新的设备 ID");
      });
    }

    dom.p2Allow.addEventListener("change", function () {
      if (ctx.IS_TAURI) {
        var desired = dom.p2Allow.checked;
        if (desired) {
          dom.p2Allow.disabled = true;
          var permCheck =
            typeof ctx.Bridge.checkPermissions === "function"
              ? ctx.Bridge.checkPermissions()
              : Promise.resolve(null);
          permCheck
            .then(function (perms) {
              if (perms && perms.platformSupported && !perms.hostReady) {
                dom.p2Allow.checked = false;
                ctx.state.allowAssist = false;
                renderP2Body(ctx);
                dom.p2Allow.disabled = false;
                ns.openPermissionModal(ctx, perms);
                return;
              }
              return enableHostService(ctx);
            })
            .catch(function (err) {
              dom.p2Allow.checked = false;
              ctx.state.allowAssist = false;
              renderP2Body(ctx);
              dom.p2Allow.disabled = false;
              ns.toast(ctx, "检查系统权限失败：" + err);
            });
          return;
        }
        dom.p2Allow.disabled = true;
        ctx.Bridge.setHostEnabled(false)
          .then(function (snap) {
            applyHostStatus(ctx, snap);
            ns.toast(ctx, snap.enabled ? "已开启本机被控服务" : "已关闭本机被控服务");
          })
          .catch(function (err) {
            dom.p2Allow.checked = true;
            ctx.state.allowAssist = true;
            renderP2Body(ctx);
            ns.toast(ctx, "切换被控服务失败：" + err);
          })
          .then(function () {
            dom.p2Allow.disabled = false;
          });
        return;
      }
      ctx.state.allowAssist = dom.p2Allow.checked;
      renderP2Body(ctx);
    });

    dom.p2Eye.addEventListener("click", function () {
      ctx.state.codeVisible = !ctx.state.codeVisible;
      renderP2Code(ctx);
    });

    if (dom.p2CodeSettings) {
      dom.p2CodeSettings.addEventListener("click", function () {
        if (ctx.IS_TAURI) {
          openCodeSettingsModal(ctx);
          return;
        }
        ns.toast(ctx, "功能开发中");
      });
    }

    /* 「复制并分享」→ 优先复制 9 位设备 ID + 验证码；仅无服务器设备 ID 且有局域网地址时回退局域网地址 */
    dom.p2Copy.addEventListener("click", function () {
      var text;
      var doneMsg;
      var deviceCode = ctx.IS_TAURI ? getConnectedDeviceCode(ctx) : null;
      if (ctx.IS_TAURI) {
        var addr = ctx.state.hostStatus
          ? ctx.state.hostStatus.displayAddr || ctx.state.hostStatus.listenAddr || ""
          : "";
        var pw = ctx.state.hostStatus && ctx.state.hostStatus.password ? ctx.state.hostStatus.password : "无";
        if (deviceCode) {
          text = "设备 ID: " + deviceCode + "\n验证码: " + pw;
          doneMsg = "已复制设备 ID 与验证码";
        } else if (addr) {
          text = "局域网地址: " + addr + "\n验证码: " + pw;
          doneMsg = "已复制局域网地址与验证码";
        } else {
          ns.toast(ctx, "尚未获取设备 ID 或局域网地址");
          return;
        }
      } else {
        text = ctx.MOCK.assist.deviceId + " · " + ctx.MOCK.assist.code;
        doneMsg = "已复制设备 ID 与验证码";
      }
      var done = function () {
        ns.toast(ctx, doneMsg);
      };
      var webCopy = function () {
        if (navigator.clipboard && navigator.clipboard.writeText) {
          navigator.clipboard.writeText(text).then(done, function () {
            ns.fallbackCopy(text);
            done();
          });
        } else {
          ns.fallbackCopy(text);
          done();
        }
      };
      if (ctx.IS_TAURI) {
        ctx.Bridge.copyText(text).then(done, webCopy);
      } else {
        webCopy();
      }
    });

    /* 验证方式 Select：Tauri 下切换临时/自定义验证码；浏览器预览保持原 mock */
    dom.p2VerifyMode.addEventListener("change", function (e) {
      var idx = e.target.selectedIndex;
      if (ctx.IS_TAURI) {
        if (idx === 0) {
          ctx.Bridge.setHostPassword(null, true)
            .then(function (snap) {
              applyHostStatus(ctx, snap);
              ns.toast(ctx, "已切换为临时验证码");
            })
            .catch(function (err) {
              ns.toast(ctx, "切换验证方式失败：" + err);
              refreshHostStatus(ctx);
            });
        } else {
          openCodeSettingsModal(ctx, {
            onCancel: function () {
              dom.p2VerifyMode.selectedIndex =
                ctx.state.hostStatus && ctx.state.hostStatus.customPassword ? 1 : 0;
            }
          });
        }
        return;
      }
      ctx.state.verifyMode = idx;
    });

    /* Input 内嵌下拉 = 历史记录，本期空列表 */
    dom.p2HistoryBtn.addEventListener("click", function (e) {
      e.stopPropagation();
      if (ctx.runtime.p2History && !ctx.runtime.p2History.hidden) {
        closeHistory(ctx);
        return;
      }
      /* §7.4：同时只允许一个 popover —— 开历史面板前先收起其余浮层 */
      if (ctx.Overlay && typeof ctx.Overlay.closeAll === "function") ctx.Overlay.closeAll();
      if (!ctx.runtime.p2History) {
        var hist = ns.el("div", "p2__history");
        hist.setAttribute("role", "listbox");
        hist.setAttribute("aria-label", "历史记录");
        hist.appendChild(ns.el("div", "p2__history-empty", "暂无历史记录"));
        if (dom.p2InputWrap) dom.p2InputWrap.appendChild(hist);
        ctx.runtime.p2History = hist;
      }
      ctx.runtime.p2History.hidden = false;
      dom.p2HistoryBtn.setAttribute("aria-expanded", "true");
    });

    document.addEventListener("click", function (e) {
      if (!ctx.runtime.p2History || ctx.runtime.p2History.hidden) return;
      if (ctx.runtime.p2History.contains(e.target) || dom.p2HistoryBtn.contains(e.target)) return;
      closeHistory(ctx);
    });

    document.addEventListener("keydown", function (e) {
      if (e.key !== "Escape") return;
      if (ctx.runtime.p2History && !ctx.runtime.p2History.hidden) {
        closeHistory(ctx);
        e.stopPropagation();
      }
    });

    dom.p2PeerInput.addEventListener("input", function () {
      updateConnectState(ctx);
    });
    dom.p2PeerInput.addEventListener("keydown", function (e) {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter" && !dom.p2Connect.disabled) {
        e.preventDefault();
        dom.p2Connect.click();
      }
    });

    /* 连接：Tauri 内走设备码或 parse_connect_target + 可选密码弹窗 + open_session（由后端成功后开会话窗）；
     * 浏览器预览保持 mock Toast（§6 P2）。 */
    dom.p2Connect.addEventListener("click", function () {
      if (dom.p2Connect.disabled) return;
      if (ctx.IS_TAURI) {
        var target = dom.p2PeerInput.value.trim();
        ns.connectToTarget(ctx, target, { watchOnly: false, promptPassword: true });
        return;
      }
      ns.toast(ctx, "功能开发中");
    });
  }

  ns.getConnectedDeviceCode = getConnectedDeviceCode;
  ns.getCachedDeviceCode = getCachedDeviceCode;
  ns.renderP2DeviceId = renderP2DeviceId;
  ns.applyServerStatus = applyServerStatus;
  ns.validateCustomHostPassword = validateCustomHostPassword;
  ns.openCodeSettingsModal = openCodeSettingsModal;
  ns.openApprovalModal = openApprovalModal;
  ns.enableHostService = enableHostService;
  ns.applyHostStatus = applyHostStatus;
  ns.refreshHostStatus = refreshHostStatus;
  ns.handleHostUpdate = handleHostUpdate;
  ns.maskedCode = maskedCode;
  ns.renderP2Body = renderP2Body;
  ns.renderP2SessionBar = renderP2SessionBar;
  ns.renderP2Code = renderP2Code;
  ns.closeHistory = closeHistory;
  ns.updateConnectState = updateConnectState;
  ns.wireP2 = wireP2;
})();
