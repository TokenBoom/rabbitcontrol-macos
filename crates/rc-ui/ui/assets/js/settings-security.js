/* settings-security.js —— 安全设置（mTLS 默认开关、远程协助文件互传门控与设备证书状态） */
(function () {
  "use strict";

  var ns = (globalThis.__rcSettings = globalThis.__rcSettings || {});
  var Bridge = ns.Bridge;
  var IS_TAURI = ns.IS_TAURI;
  var toast = ns.toast;

  /* ── 安全设置：mTLS 默认开关、远程协助文件互传门控与设备证书状态 ────── */
  var SEC_STORE_KEY = "rc.settings.security.v1";
  var optDefaultMtls = document.getElementById("opt-default-mtls");
  var optAssistFileTransfer = document.getElementById("opt-assist-file-transfer");
  var certStatusBadge = document.getElementById("cert-status-badge");
  var certStatusText = document.getElementById("cert-status-text");
  var certStatusDetail = document.getElementById("cert-status-detail");
  var btnCertRenew = document.getElementById("btn-cert-renew");

  function formatExpiryUnix(sec) {
    var n = Number(sec);
    if (!isFinite(n) || n <= 0) return "--";
    try {
      return new Date(n * 1000).toLocaleString("zh-CN", { hour12: false });
    } catch (err) {
      return String(n);
    }
  }

  function applyCertStatus(cert) {
    if (!certStatusBadge || !certStatusText || !certStatusDetail) return;
    certStatusBadge.classList.remove(
      "rc-status-badge--disabled",
      "rc-status-badge--connected",
      "rc-status-badge--error"
    );
    if (cert && cert.issued && (!cert.expiresAtUnixSec || cert.expiresAtUnixSec * 1000 > Date.now())) {
      certStatusBadge.classList.add("rc-status-badge--connected");
      certStatusText.textContent = "mTLS 设备证书有效";
      var parts = [];
      if (cert.serialHex) parts.push("序列号 " + String(cert.serialHex).slice(0, 12) + "…");
      if (cert.expiresAtUnixSec) parts.push("有效期至 " + formatExpiryUnix(cert.expiresAtUnixSec));
      certStatusDetail.textContent = parts.join(" · ");
      certStatusDetail.hidden = parts.length === 0;
    } else if (cert && cert.issued && cert.expiresAtUnixSec && cert.expiresAtUnixSec * 1000 <= Date.now()) {
      certStatusBadge.classList.add("rc-status-badge--error");
      certStatusText.textContent = "mTLS 设备证书已过期";
      certStatusDetail.textContent = "请点击右侧立即续签设备证书";
      certStatusDetail.hidden = false;
    } else {
      certStatusBadge.classList.add("rc-status-badge--disabled");
      certStatusText.textContent = IS_TAURI ? "未签发（请先登录）" : "预览模式（已就绪）";
      certStatusDetail.textContent = "";
      certStatusDetail.hidden = true;
    }
  }

  function applySecurityPrefs(snap) {
    if (!snap) return;
    if (optDefaultMtls && typeof snap.defaultEncryptConnection === "boolean") {
      optDefaultMtls.checked = snap.defaultEncryptConnection;
    }
    if (optAssistFileTransfer) {
      if (typeof snap.allowAssistFileTransfer === "boolean") {
        optAssistFileTransfer.checked = snap.allowAssistFileTransfer;
      } else if (typeof snap.allow_assist_file_transfer === "boolean") {
        optAssistFileTransfer.checked = snap.allow_assist_file_transfer;
      }
    }
    applyCertStatus(snap.certStatus);
  }

  function loadLocalSecurityPrefs() {
    var saved = null;
    try {
      saved = JSON.parse(window.localStorage.getItem(SEC_STORE_KEY) || "null");
    } catch (err) {
      saved = null;
    }
    applySecurityPrefs({
      defaultEncryptConnection: saved && typeof saved.defaultEncryptConnection === "boolean"
        ? saved.defaultEncryptConnection : true,
      allowAssistFileTransfer: saved && typeof saved.allowAssistFileTransfer === "boolean"
        ? saved.allowAssistFileTransfer : true,
      certStatus: { issued: false }
    });
  }

  function saveSecurityPatch(patch) {
    if (!IS_TAURI || typeof Bridge.saveSecurityPrefs !== "function") {
      try {
        window.localStorage.setItem(SEC_STORE_KEY, JSON.stringify({
          defaultEncryptConnection: Boolean(optDefaultMtls && optDefaultMtls.checked),
          allowAssistFileTransfer: Boolean(optAssistFileTransfer && optAssistFileTransfer.checked)
        }));
      } catch (err) { /* ignore */ }
      toast("已更新安全偏好");
      return;
    }
    Bridge.saveSecurityPrefs(patch)
      .then(function (snap) {
        applySecurityPrefs(snap);
        toast("已保存安全设置");
      })
      .catch(function (err) {
        if (optDefaultMtls && typeof patch.defaultEncryptConnection === "boolean") {
          optDefaultMtls.checked = !patch.defaultEncryptConnection;
        }
        if (optAssistFileTransfer && typeof patch.allowAssistFileTransfer === "boolean") {
          optAssistFileTransfer.checked = !patch.allowAssistFileTransfer;
        }
        var errMsg = window.RCErrorDisplay
          ? window.RCErrorDisplay.formatSummary(err, String(err))
          : String(err);
        toast("保存安全设置失败：" + errMsg);
      });
  }

  if (IS_TAURI && typeof Bridge.getSecurityPrefs === "function") {
    Bridge.getSecurityPrefs()
      .then(applySecurityPrefs)
      .catch(function () {
        applyCertStatus({ issued: false });
      });
    if (typeof Bridge.onGateStatus === "function") {
      Bridge.onGateStatus(function (snap) {
        applyCertStatus(snap && snap.certStatus ? snap.certStatus : { issued: false });
      });
    }
  } else {
    loadLocalSecurityPrefs();
  }

  if (optDefaultMtls) {
    optDefaultMtls.addEventListener("change", function () {
      saveSecurityPatch({ defaultEncryptConnection: Boolean(optDefaultMtls.checked) });
    });
  }
  if (optAssistFileTransfer) {
    optAssistFileTransfer.addEventListener("change", function () {
      saveSecurityPatch({ allowAssistFileTransfer: Boolean(optAssistFileTransfer.checked) });
    });
  }
  if (btnCertRenew) {
    btnCertRenew.addEventListener("click", function () {
      if (!IS_TAURI || typeof Bridge.renewDeviceCert !== "function") {
        toast("浏览器预览模式，请在桌面端续签设备证书");
        return;
      }
      btnCertRenew.disabled = true;
      btnCertRenew.textContent = "续签中…";
      Bridge.renewDeviceCert()
        .then(function (cert) {
          applyCertStatus(cert);
          toast("设备证书续签成功");
        })
        .catch(function (err) {
          toast("续签设备证书失败：" + String(err));
        })
        .then(function () {
          btnCertRenew.disabled = false;
          btnCertRenew.textContent = "立即续签";
        });
    });
  }

})();
