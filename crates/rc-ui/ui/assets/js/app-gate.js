/* app-gate.js —— 双阶强门禁（服务器锚定 / 登录 / 注册 / 强制改密）与账号改密弹窗 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  function openChangePasswordModal(ctx) {
    var wrap = ns.el("div", "gate-form");
    var curField = ns.createPasswordField({ placeholder: "当前密码", ariaLabel: "当前密码" });
    var newField = ns.createPasswordField({ placeholder: "新密码（至少 8 位）", ariaLabel: "新密码" });
    var confField = ns.createPasswordField({ placeholder: "再次输入新密码", ariaLabel: "确认新密码" });
    wrap.appendChild(curField.wrap);
    wrap.appendChild(newField.wrap);
    wrap.appendChild(confField.wrap);

    var actions = ns.el("div", "rc-modal__actions");
    var cancelBtn = ns.el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var okBtn = ns.el("button", "rc-btn rc-btn--primary", "确认修改");
    okBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(okBtn);

    cancelBtn.addEventListener("click", function () {
      ns.closeModal(ctx);
    });
    okBtn.addEventListener("click", function () {
      var curPw = curField.input.value;
      var newPw = newField.input.value;
      var confPw = confField.input.value;
      if (!curPw || !newPw) {
        ns.toast(ctx, "请填写当前密码与新密码");
        return;
      }
      if (newPw.length < 8) {
        ns.toast(ctx, "新密码至少需要 8 位字符");
        return;
      }
      if (newPw !== confPw) {
        ns.toast(ctx, "两次输入的新密码不一致");
        return;
      }
      okBtn.disabled = true;
      ctx.Bridge.authChangePassword({ currentPassword: curPw, newPassword: newPw })
        .then(function (snap) {
          ns.closeModal(ctx);
          applyGateStatus(ctx, snap);
          ns.toast(ctx, "账号密码已修改");
        })
        .catch(function (err) {
          okBtn.disabled = false;
          ns.toast(ctx, "修改密码失败：" + err);
        });
    });

    ns.showModal(ctx, {
      title: "修改账号密码",
      desc: "修改成功后将自动轮换当前登录令牌。",
      content: wrap,
      actions: actions,
      focusEl: curField.input
    });
  }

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

  function setGateServerInputsDisabled(dom, disabled) {
    var flag = Boolean(disabled);
    [
      dom.gateServerHost,
      dom.gateApiPort,
      dom.gateSignalPort,
      dom.gateRelayPort,
      dom.gateBackToLoginBtn
    ].forEach(function (el) {
      if (el) el.disabled = flag;
    });
  }

  function resetGateServerControls(ctx) {
    var dom = ctx.dom || {};
    if (dom.gateProbeBtn) {
      dom.gateProbeBtn.disabled = false;
      dom.gateProbeBtn.textContent = "检测连接";
    }
    if (dom.gateConfirmServerBtn) {
      dom.gateConfirmServerBtn.disabled = false;
      dom.gateConfirmServerBtn.textContent = "确认并进入登录";
    }
    setGateServerInputsDisabled(dom, false);
  }

  function invalidateGateProbe(ctx) {
    var dom = ctx.dom || {};
    ctx.runtime.gateProbeGen = (ctx.runtime.gateProbeGen || 0) + 1;
    ctx.runtime.gateLastProbe = null;
    ctx.runtime.gateLastProbeFormKey = null;
    if (dom.gateProbeResult) dom.gateProbeResult.hidden = true;
    setGateError(dom.gateServerError, "");
    if (!ctx.runtime.gateServerSaving) {
      ctx.runtime.gateServerReqId = (ctx.runtime.gateServerReqId || 0) + 1;
      resetGateServerControls(ctx);
    }
  }

  function normalizedCaFingerprint(res) {
    var raw = res && typeof res.caFingerprintSha256 === "string" ? res.caFingerprintSha256 : "";
    var cleaned = raw.replace(/[\s:]+/g, "").toLowerCase();
    return cleaned || null;
  }

  function showGateStep(ctx, stepName) {
    var dom = ctx.dom;
    if (dom.gateStepLoading) dom.gateStepLoading.hidden = stepName !== "loading";
    if (dom.gateStepServer) dom.gateStepServer.hidden = stepName !== "server";
    if (dom.gateStepAuth) dom.gateStepAuth.hidden = stepName !== "auth";
    if (dom.gateStepPasswordChange) dom.gateStepPasswordChange.hidden = stepName !== "cp";

    if (stepName === "loading") {
      if (dom.gateTitle) dom.gateTitle.textContent = "正在启动 RabbitControl";
      if (dom.gateSubtitle) dom.gateSubtitle.textContent = "正在检查服务器锚定与账号会话状态…";
    } else if (stepName === "server") {
      if (dom.gateTitle) dom.gateTitle.textContent = "连接 RabbitControl 服务器";
      if (dom.gateSubtitle) dom.gateSubtitle.textContent = "首次使用请填写服务器地址并验证 CA 指纹";
    } else if (stepName === "auth") {
      if (dom.gateTitle) dom.gateTitle.textContent = "登录 RabbitControl";
      if (dom.gateSubtitle) {
        dom.gateSubtitle.textContent = "登录后将自动签发 mTLS 设备证书并同步您的设备";
      }
    } else if (stepName === "cp") {
      if (dom.gateTitle) dom.gateTitle.textContent = "首次登录修改密码";
      if (dom.gateSubtitle) dom.gateSubtitle.textContent = "请为您的账号设置新密码以完成安全激活";
    }
  }

  function setAuthMode(ctx, mode) {
    var dom = ctx.dom;
    var isReg = mode === "register";
    if (dom.gateTabLogin) {
      dom.gateTabLogin.classList.toggle("is-active", !isReg);
      dom.gateTabLogin.setAttribute("aria-selected", !isReg ? "true" : "false");
    }
    if (dom.gateTabRegister) {
      dom.gateTabRegister.classList.toggle("is-active", isReg);
      dom.gateTabRegister.setAttribute("aria-selected", isReg ? "true" : "false");
    }
    if (dom.gateLoginForm) dom.gateLoginForm.hidden = isReg;
    if (dom.gateRegForm) dom.gateRegForm.hidden = !isReg;
    setGateError(dom.gateLoginError, "");
    setGateError(dom.gateRegError, "");
  }

  function syncOverlayAccountFromGate(ctx, snap) {
    if (!ctx.Overlay || typeof ctx.Overlay.setAccount !== "function") return;
    if (!snap || !snap.user) {
      ctx.Overlay.setAccount(null);
      return;
    }
    ctx.Overlay.setAccount({
      id: snap.user.id,
      email: snap.user.email,
      displayName: snap.user.displayName || snap.user.email,
      role: snap.user.role,
      certIssued: Boolean(snap.certStatus && snap.certStatus.issued),
      certSerialHex: snap.certStatus && snap.certStatus.serialHex,
      certExpiresAtUnixSec: snap.certStatus && snap.certStatus.expiresAtUnixSec
    });
  }

  function syncRegistrationVisibility(ctx, allowReg) {
    var dom = ctx.dom;
    var allowed = allowReg !== false;
    if (dom.gateTabRegister) dom.gateTabRegister.hidden = !allowed;
    if (dom.gateRegDisabledNotice) dom.gateRegDisabledNotice.hidden = allowed;
    if (!allowed) setAuthMode(ctx, "login");
  }

  function applyGateStatus(ctx, snap) {
    if (!ctx.IS_TAURI || !snap) return;
    var dom = ctx.dom;
    ctx.state.gateStatus = snap;
    syncOverlayAccountFromGate(ctx, snap);

    if (snap.gate === "authenticated") {
      invalidateGateProbe(ctx);
      ctx.runtime.gateServerViewOverride = false;
      if (dom.gateOverlay) dom.gateOverlay.hidden = true;
      if (!ctx.runtime.gateAuthedInitialized) {
        ctx.runtime.gateAuthedInitialized = true;
        ns.refreshHostStatus(ctx);
        if (typeof ctx.Bridge.getServerConfig === "function") {
          ctx.Bridge.getServerConfig()
            .then(function (srvSnap) {
              ns.applyServerStatus(ctx, srvSnap);
            })
            .catch(function () {});
        }
        if (typeof ctx.Bridge.getDeviceSnapshots === "function") {
          ctx.Bridge.getDeviceSnapshots()
            .then(function (snaps) {
              ns.applyDeviceSnapshots(ctx, snaps);
            })
            .catch(function () {});
        }
        if (typeof ctx.Bridge.listActiveSessions === "function") {
          ctx.Bridge.listActiveSessions()
            .then(function (list) {
              ns.applyActiveSessionsList(ctx, list);
            })
            .catch(function () {});
        } else if (typeof ctx.Bridge.getActiveSessionInfo === "function") {
          ctx.Bridge.getActiveSessionInfo()
            .then(function (info) {
              ns.applyActiveSessionState(ctx, info);
            })
            .catch(function () {});
        }
      }
      ns.refreshMyDevices(ctx, true);
      if (window.RCLocalControlled) window.RCLocalControlled.refresh();
      ns.runSilentUpdateCheckOnce(ctx);
      ns.checkAndRenderPermBanner(ctx);
      ns.runStartupPermissionCheckOnce(ctx);
      return;
    }

    ctx.runtime.gateAuthedInitialized = false;
    if (window.RCLocalControlled) window.RCLocalControlled.clear();
    if (typeof ns.resetAppWindowPicker === "function") {
      ns.resetAppWindowPicker(ctx, { clearAllActiveApps: true });
    }
    ns.closeModal(ctx);
    ns.closeDeviceContextMenu(ctx);
    if (ctx.Overlay && typeof ctx.Overlay.closeAll === "function") ctx.Overlay.closeAll();
    ctx.state.myDevices = [];
    if (typeof ns.applyActiveSessionsList === "function") {
      ns.applyActiveSessionsList(ctx, []);
    }
    ns.paintSidebarRows(ctx);
    ctx.runtime.lastPermSnapshot = null;
    if (dom.permBanner) dom.permBanner.hidden = true;
    if (dom.gateOverlay) dom.gateOverlay.hidden = false;

    if (snap.gate === "unconfigured" || ctx.runtime.gateServerViewOverride) {
      var enteringServerStep = !dom.gateStepServer || dom.gateStepServer.hidden;
      if (enteringServerStep) {
        invalidateGateProbe(ctx);
        if (dom.gateServerHost && snap.serverHost) {
          dom.gateServerHost.value = snap.serverHost;
        }
        if (dom.gateApiPort && snap.apiPort) dom.gateApiPort.value = String(snap.apiPort);
        if (dom.gateSignalPort && snap.signalPort) dom.gateSignalPort.value = String(snap.signalPort);
        if (dom.gateRelayPort && snap.relayPort) dom.gateRelayPort.value = String(snap.relayPort);
      } else {
        if (dom.gateServerHost && snap.serverHost && !dom.gateServerHost.value) {
          dom.gateServerHost.value = snap.serverHost;
        }
        if (dom.gateApiPort && snap.apiPort && !dom.gateApiPort.value) {
          dom.gateApiPort.value = String(snap.apiPort);
        }
        if (dom.gateSignalPort && snap.signalPort && !dom.gateSignalPort.value) {
          dom.gateSignalPort.value = String(snap.signalPort);
        }
        if (dom.gateRelayPort && snap.relayPort && !dom.gateRelayPort.value) {
          dom.gateRelayPort.value = String(snap.relayPort);
        }
      }
      if (dom.gateUseHttps) {
        dom.gateUseHttps.checked = true;
        dom.gateUseHttps.disabled = true;
      }
      if (dom.gateBackToLoginBtn) {
        dom.gateBackToLoginBtn.hidden = !snap.serverConfigured;
      }
      showGateStep(ctx, "server");
      return;
    }

    invalidateGateProbe(ctx);
    if (snap.gate === "password_change_required") {
      setGateError(dom.gateCpError, "");
      showGateStep(ctx, "cp");
      return;
    }

    // Unauthenticated
    if (dom.gateServerSummary) {
      var scheme = "https://";
      var rawHost = String(snap.serverHost || "").trim();
      var displayHost = rawHost
        ? (rawHost.indexOf(":") !== -1 && rawHost.charAt(0) !== "[" ? "[" + rawHost + "]" : rawHost)
        : "--";
      dom.gateServerSummary.textContent =
        "服务器：" + scheme + displayHost + ":" + (snap.apiPort || 21118);
    }
    syncRegistrationVisibility(ctx, snap.allowRegistration);
    showGateStep(ctx, "auth");
    if (typeof ctx.Bridge.fetchAuthConfig === "function") {
      ctx.Bridge.fetchAuthConfig()
        .then(function (cfg) {
          if (cfg && typeof cfg.allowRegistration === "boolean") {
            syncRegistrationVisibility(ctx, cfg.allowRegistration);
          }
        })
        .catch(function () {});
    }
  }

  function refreshGateStatus(ctx) {
    if (!ctx.IS_TAURI || typeof ctx.Bridge.getGateStatus !== "function") {
      return Promise.resolve();
    }
    return ctx.Bridge.getGateStatus()
      .then(function (snap) {
        applyGateStatus(ctx, snap);
      })
      .catch(function () {});
  }

  function wireGateOverlay(ctx) {
    var dom = ctx.dom;
    if (!ctx.IS_TAURI || !dom.gateOverlay) return;

    Array.prototype.forEach.call(
      dom.gateOverlay.querySelectorAll("[data-pw-toggle]"),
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

    if (dom.gateAdvToggle && dom.gateAdvPanel) {
      dom.gateAdvToggle.addEventListener("click", function () {
        var nextHidden = !dom.gateAdvPanel.hidden;
        dom.gateAdvPanel.hidden = nextHidden;
        dom.gateAdvToggle.setAttribute("aria-expanded", nextHidden ? "false" : "true");
      });
    }

    function gateFormKey(form) {
      if (!form) return "";
      return (
        String(form.serverHost || "") +
        "|" +
        String(form.apiPort || "") +
        "|" +
        String(form.signalPort || "") +
        "|" +
        String(form.relayPort || "")
      );
    }

    function invalidateProbe() {
      invalidateGateProbe(ctx);
    }

    function renderGateProbeResult(res, formKey) {
      var validCaFp = normalizedCaFingerprint(res);
      if (validCaFp) {
        ctx.runtime.gateLastProbe = res;
        ctx.runtime.gateLastProbeFormKey = formKey || null;
      } else {
        ctx.runtime.gateLastProbe = null;
        ctx.runtime.gateLastProbeFormKey = null;
      }
      if (dom.gateProbeResult) dom.gateProbeResult.hidden = false;
      if (dom.gateProbeBadge) {
        dom.gateProbeBadge.textContent = res.status === "ok" ? "连接正常" : res.status;
      }
      if (dom.gateProbeMeta) {
        dom.gateProbeMeta.textContent =
          (res.version ? "v" + res.version + " · " : "") + res.latencyMs + " ms";
      }
      if (dom.gateCaFingerprint) {
        dom.gateCaFingerprint.textContent = validCaFp
          ? res.caFingerprintSha256
          : "未提供有效的 Root CA 证书指纹";
      }
      if (dom.gateProbeReg) {
        dom.gateProbeReg.textContent = res.allowRegistration
          ? "注册策略：开放自助注册"
          : "注册策略：管理员已关闭自助注册";
      }
      return validCaFp !== null;
    }

    [dom.gateServerHost, dom.gateApiPort, dom.gateSignalPort, dom.gateRelayPort].forEach(
      function (inp) {
        if (!inp) return;
        inp.addEventListener("input", invalidateProbe);
        inp.addEventListener("change", invalidateProbe);
      }
    );

    function parseGatePort(input, fallback) {
      var raw = String((input && input.value) || "").trim();
      if (!raw) return fallback;
      if (!/^\d+$/.test(raw)) return null;
      var num = Number(raw);
      if (!Number.isInteger(num) || num < 1 || num > 65535) return null;
      return num;
    }

    function readGateServerForm() {
      var host = dom.gateServerHost ? dom.gateServerHost.value.trim() : "";
      if (!host) {
        setGateError(dom.gateServerError, "请输入服务器域名或 IP 地址");
        if (dom.gateServerHost) dom.gateServerHost.focus();
        return null;
      }
      var apiPort = parseGatePort(dom.gateApiPort, 21118);
      var signalPort = parseGatePort(dom.gateSignalPort, 21116);
      var relayPort = parseGatePort(dom.gateRelayPort, 21117);
      if (apiPort === null || signalPort === null || relayPort === null) {
        setGateError(dom.gateServerError, "端口必须为 1–65535 的整数");
        return null;
      }
      return {
        serverHost: host,
        apiPort: apiPort,
        signalPort: signalPort,
        relayPort: relayPort,
        useHttps: true
      };
    }

    function callProbeAndSaveServer(payload) {
      try {
        return Promise.resolve(ctx.Bridge.probeAndSaveServer(payload));
      } catch (e) {
        return Promise.reject(e);
      }
    }

    function restoreGateServerButtons(reqId) {
      if (ctx.runtime.gateServerReqId !== reqId) return;
      resetGateServerControls(ctx);
    }

    if (dom.gateProbeBtn) {
      dom.gateProbeBtn.addEventListener("click", function () {
        if (ctx.runtime.gateServerSaving) return;
        var form = readGateServerForm();
        if (!form) return;
        var formKey = gateFormKey(form);
        var reqId = (ctx.runtime.gateServerReqId || 0) + 1;
        ctx.runtime.gateServerReqId = reqId;
        var probeGen = (ctx.runtime.gateProbeGen || 0) + 1;
        ctx.runtime.gateProbeGen = probeGen;
        setGateError(dom.gateServerError, "");
        dom.gateProbeBtn.disabled = true;
        dom.gateProbeBtn.textContent = "检测中…";
        if (dom.gateConfirmServerBtn) dom.gateConfirmServerBtn.disabled = true;
        callProbeAndSaveServer({
          serverHost: form.serverHost,
          apiPort: form.apiPort,
          signalPort: form.signalPort,
          relayPort: form.relayPort,
          useHttps: form.useHttps,
          save: false
        })
          .then(function (res) {
            if (ctx.runtime.gateProbeGen !== probeGen) return;
            if (!renderGateProbeResult(res, formKey)) {
              setGateError(
                dom.gateServerError,
                "服务器未返回有效的 Root CA 证书指纹，无法信任并保存该服务器"
              );
            }
          })
          .catch(function (err) {
            if (ctx.runtime.gateProbeGen !== probeGen) return;
            invalidateProbe();
            setGateError(dom.gateServerError, err || "连接服务器失败");
          })
          .then(function () {
            restoreGateServerButtons(reqId);
          });
      });
    }

    if (dom.gateConfirmServerBtn) {
      dom.gateConfirmServerBtn.addEventListener("click", function () {
        if (ctx.runtime.gateServerSaving) return;
        var form = readGateServerForm();
        if (!form) return;
        var formKey = gateFormKey(form);
        var expectedFp =
          ctx.runtime.gateLastProbe && ctx.runtime.gateLastProbeFormKey === formKey
            ? normalizedCaFingerprint(ctx.runtime.gateLastProbe)
            : null;
        var hasMatchingProbe = expectedFp !== null;
        var reqId = (ctx.runtime.gateServerReqId || 0) + 1;
        ctx.runtime.gateServerReqId = reqId;
        var probeGen = (ctx.runtime.gateProbeGen || 0) + 1;
        ctx.runtime.gateProbeGen = probeGen;
        setGateError(dom.gateServerError, "");
        dom.gateConfirmServerBtn.disabled = true;
        if (dom.gateProbeBtn) dom.gateProbeBtn.disabled = true;

        if (!hasMatchingProbe) {
          dom.gateConfirmServerBtn.textContent = "检测中…";
          callProbeAndSaveServer({
            serverHost: form.serverHost,
            apiPort: form.apiPort,
            signalPort: form.signalPort,
            relayPort: form.relayPort,
            useHttps: form.useHttps,
            save: false
          })
            .then(function (probe) {
              if (ctx.runtime.gateProbeGen !== probeGen) return;
              if (!renderGateProbeResult(probe, formKey)) {
                setGateError(
                  dom.gateServerError,
                  "服务器未返回有效的 Root CA 证书指纹，无法信任并保存该服务器"
                );
                return;
              }
              setGateError(
                dom.gateServerError,
                "已获取服务器 CA 证书指纹，请核对上方指纹无误后再次点击「确认并进入登录」"
              );
            })
            .catch(function (err) {
              if (ctx.runtime.gateProbeGen !== probeGen) return;
              invalidateProbe();
              setGateError(dom.gateServerError, err || "连接服务器失败");
            })
            .then(function () {
              restoreGateServerButtons(reqId);
            });
          return;
        }

        ctx.runtime.gateServerSaving = true;
        setGateServerInputsDisabled(dom, true);
        dom.gateConfirmServerBtn.textContent = "保存中…";
        callProbeAndSaveServer({
          serverHost: form.serverHost,
          apiPort: form.apiPort,
          signalPort: form.signalPort,
          relayPort: form.relayPort,
          useHttps: form.useHttps,
          expectedCaFingerprintSha256: ctx.runtime.gateLastProbe.caFingerprintSha256,
          save: true
        })
          .then(function (res) {
            ctx.runtime.gateServerSaving = false;
            resetGateServerControls(ctx);
            invalidateProbe();
            ctx.runtime.gateServerViewOverride = false;
            if (res && res.gateStatus) {
              applyGateStatus(ctx, res.gateStatus);
            } else {
              refreshGateStatus(ctx);
            }
          })
          .catch(function (err) {
            ctx.runtime.gateServerSaving = false;
            resetGateServerControls(ctx);
            invalidateProbe();
            setGateError(dom.gateServerError, err || "连接或保存服务器失败");
          });
      });
    }

    if (dom.gateBackToLoginBtn) {
      dom.gateBackToLoginBtn.addEventListener("click", function () {
        if (ctx.runtime.gateServerSaving) return;
        invalidateProbe();
        ctx.runtime.gateServerViewOverride = false;
        if (ctx.state.gateStatus) applyGateStatus(ctx, ctx.state.gateStatus);
      });
    }

    if (dom.gateChangeServerBtn) {
      dom.gateChangeServerBtn.addEventListener("click", function () {
        invalidateProbe();
        ctx.runtime.gateServerViewOverride = true;
        if (ctx.state.gateStatus) applyGateStatus(ctx, ctx.state.gateStatus);
      });
    }

    if (dom.gateTabLogin) {
      dom.gateTabLogin.addEventListener("click", function () {
        setAuthMode(ctx, "login");
      });
    }
    if (dom.gateTabRegister) {
      dom.gateTabRegister.addEventListener("click", function () {
        setAuthMode(ctx, "register");
      });
    }

    if (dom.gateLoginForm) {
      dom.gateLoginForm.addEventListener("submit", function (e) {
        e.preventDefault();
        var email = dom.gateLoginEmail ? dom.gateLoginEmail.value.trim() : "";
        var password = dom.gateLoginPassword ? dom.gateLoginPassword.value : "";
        if (!email || !password) {
          setGateError(dom.gateLoginError, "请输入邮箱与密码");
          return;
        }
        setGateError(dom.gateLoginError, "");
        dom.gateLoginBtn.disabled = true;
        dom.gateLoginBtn.textContent = "登录中…";
        ctx.Bridge.authLogin({ email: email, password: password })
          .then(function (snap) {
            if (dom.gateLoginPassword) dom.gateLoginPassword.value = "";
            applyGateStatus(ctx, snap);
            if (snap && snap.gate === "authenticated") {
              ns.toast(ctx, "登录成功");
            }
          })
          .catch(function (err) {
            setGateError(dom.gateLoginError, err || "登录失败");
          })
          .then(function () {
            dom.gateLoginBtn.disabled = false;
            dom.gateLoginBtn.textContent = "登录";
          });
      });
    }

    if (dom.gateRegForm) {
      dom.gateRegForm.addEventListener("submit", function (e) {
        e.preventDefault();
        var email = dom.gateRegEmail ? dom.gateRegEmail.value.trim() : "";
        var displayName = dom.gateRegName ? dom.gateRegName.value.trim() : "";
        var password = dom.gateRegPassword ? dom.gateRegPassword.value : "";
        var confirm = dom.gateRegConfirm ? dom.gateRegConfirm.value : "";
        if (!email || !password) {
          setGateError(dom.gateRegError, "请输入注册邮箱与密码");
          return;
        }
        if (password.length < 8) {
          setGateError(dom.gateRegError, "密码长度至少需要 8 位字符");
          return;
        }
        if (password !== confirm) {
          setGateError(dom.gateRegError, "两次输入的密码不一致");
          return;
        }
        setGateError(dom.gateRegError, "");
        dom.gateRegBtn.disabled = true;
        dom.gateRegBtn.textContent = "注册中…";
        ctx.Bridge.authRegister({
          email: email,
          password: password,
          displayName: displayName || null
        })
          .then(function (snap) {
            if (dom.gateRegPassword) dom.gateRegPassword.value = "";
            if (dom.gateRegConfirm) dom.gateRegConfirm.value = "";
            applyGateStatus(ctx, snap);
            if (snap && snap.gate === "authenticated") {
              ns.toast(ctx, "注册并登录成功");
            }
          })
          .catch(function (err) {
            setGateError(dom.gateRegError, err || "注册失败");
          })
          .then(function () {
            dom.gateRegBtn.disabled = false;
            dom.gateRegBtn.textContent = "注册并登录";
          });
      });
    }

    if (dom.gateCpForm) {
      dom.gateCpForm.addEventListener("submit", function (e) {
        e.preventDefault();
        var cur = dom.gateCpCurrent ? dom.gateCpCurrent.value : "";
        var next = dom.gateCpNew ? dom.gateCpNew.value : "";
        var conf = dom.gateCpConfirm ? dom.gateCpConfirm.value : "";
        if (!cur || !next) {
          setGateError(dom.gateCpError, "请填写当前密码与新密码");
          return;
        }
        if (next.length < 8) {
          setGateError(dom.gateCpError, "新密码至少需要 8 位字符");
          return;
        }
        if (next !== conf) {
          setGateError(dom.gateCpError, "两次输入的新密码不一致");
          return;
        }
        setGateError(dom.gateCpError, "");
        dom.gateCpSubmitBtn.disabled = true;
        dom.gateCpSubmitBtn.textContent = "提交中…";
        ctx.Bridge.authChangePassword({ currentPassword: cur, newPassword: next })
          .then(function (snap) {
            if (dom.gateCpCurrent) dom.gateCpCurrent.value = "";
            if (dom.gateCpNew) dom.gateCpNew.value = "";
            if (dom.gateCpConfirm) dom.gateCpConfirm.value = "";
            applyGateStatus(ctx, snap);
            ns.toast(ctx, "密码修改成功，欢迎使用 RabbitControl");
          })
          .catch(function (err) {
            setGateError(dom.gateCpError, err || "修改密码失败");
          })
          .then(function () {
            dom.gateCpSubmitBtn.disabled = false;
            dom.gateCpSubmitBtn.textContent = "确认修改并进入";
          });
      });
    }

    if (dom.gateCpLogoutBtn) {
      dom.gateCpLogoutBtn.addEventListener("click", function () {
        ctx.Bridge.authLogout()
          .then(function (snap) {
            applyGateStatus(ctx, snap);
          })
          .catch(function (err) {
            ns.toast(ctx, "退出登录失败：" + err);
          });
      });
    }
  }

  ns.openChangePasswordModal = openChangePasswordModal;
  ns.setGateError = setGateError;
  ns.showGateStep = showGateStep;
  ns.setAuthMode = setAuthMode;
  ns.syncOverlayAccountFromGate = syncOverlayAccountFromGate;
  ns.syncRegistrationVisibility = syncRegistrationVisibility;
  ns.applyGateStatus = applyGateStatus;
  ns.refreshGateStatus = refreshGateStatus;
  ns.wireGateOverlay = wireGateOverlay;
})();
