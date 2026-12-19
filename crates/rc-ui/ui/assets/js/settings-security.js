/* settings-security.js —— 安全设置（远程协助文件互传门控与设备证书状态；mTLS 1.3 全局强制开启） */
(function () {
  "use strict";

  var ns = (globalThis.__rcSettings = globalThis.__rcSettings || {});
  var Bridge = ns.Bridge;
  var IS_TAURI = ns.IS_TAURI;
  var toast = ns.toast;

  /* ── 安全设置：远程协助文件互传门控与设备证书状态 ────── */
  var SEC_STORE_KEY = "rc.settings.security.v1";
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
      allowAssistFileTransfer: saved && typeof saved.allowAssistFileTransfer === "boolean"
        ? saved.allowAssistFileTransfer : true,
      certStatus: { issued: false }
    });
  }

  function saveSecurityPatch(patch) {
    if (!IS_TAURI || typeof Bridge.saveSecurityPrefs !== "function") {
      try {
        window.localStorage.setItem(SEC_STORE_KEY, JSON.stringify({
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

  /* ── 已保存的被控端系统密码管理（纯 DOM，零明文回显） ────── */
  var savedPwSummary = document.getElementById("saved-pw-summary");
  var savedPwList = document.getElementById("saved-pw-list");
  var btnClearAllSavedPw = document.getElementById("btn-clear-all-saved-pw");
  var deviceNameByKey = {};
  var savedPwRefreshSeq = 0;

  function renderSavedPasswords(items) {
    if (!savedPwSummary || !savedPwList || !btnClearAllSavedPw) return;
    while (savedPwList.firstChild) {
      savedPwList.removeChild(savedPwList.firstChild);
    }
    var list = Array.isArray(items) ? items : [];
    if (list.length === 0) {
      savedPwSummary.textContent = "本机登录钥匙串暂无已保存的被控端系统密码（可在主界面设备信息弹窗中设置）。";
      savedPwList.hidden = true;
      btnClearAllSavedPw.hidden = true;
      return;
    }
    savedPwSummary.textContent =
      "本机登录钥匙串已保存 " + list.length + " 台设备的系统密码（仅存本机，不上传服务器）。";
    btnClearAllSavedPw.hidden = false;
    savedPwList.hidden = false;

    list.forEach(function (item) {
      var dk = String(item.deviceKey || "");
      var row = document.createElement("div");
      row.className = "rc-setting-row";

      var main = document.createElement("div");
      main.className = "rc-setting-row__main";
      var title = document.createElement("div");
      title.className = "rc-setting-row__title";
      title.textContent = deviceNameByKey[dk] || dk;
      var desc = document.createElement("div");
      desc.className = "rc-setting-row__desc";
      desc.textContent = item.hasSavedPassword
        ? (item.autoUnlockEnabled ? "已保存密码 · 连接时自动解锁" : "已保存密码 · 仅手动一键解锁")
        : "未保存密码";
      main.appendChild(title);
      main.appendChild(desc);

      var ctrl = document.createElement("div");
      ctrl.className = "rc-setting-row__control";
      ctrl.style.gap = "8px";

      if (item.hasSavedPassword) {
        var swLabel = document.createElement("label");
        swLabel.className = "rc-switch";
        swLabel.title = "连接时自动解锁锁屏";
        var sw = document.createElement("input");
        sw.type = "checkbox";
        sw.checked = Boolean(item.autoUnlockEnabled);
        var knob = document.createElement("span");
        knob.className = "rc-switch__knob";
        swLabel.appendChild(sw);
        swLabel.appendChild(knob);
        sw.addEventListener("change", function () {
          var nextOn = Boolean(sw.checked);
          sw.disabled = true;
          Bridge.setDeviceAutoUnlockEnabled(dk, nextOn)
            .then(function () {
              toast(nextOn ? "已开启自动解锁" : "已关闭自动解锁");
              refreshSavedPasswords();
            })
            .catch(function (err) {
              sw.checked = !nextOn;
              sw.disabled = false;
              toast("更新自动解锁开关失败：" + String(err || "未知错误"));
            });
        });
        ctrl.appendChild(swLabel);
      }

      var btnDel = document.createElement("button");
      btnDel.type = "button";
      btnDel.className = "rc-btn rc-btn--secondary";
      btnDel.textContent = "清除";
      btnDel.addEventListener("click", function () {
        btnDel.disabled = true;
        Bridge.clearDeviceOsPassword(dk)
          .then(function () {
            toast("已清除设备系统密码");
            refreshSavedPasswords();
          })
          .catch(function (err) {
            btnDel.disabled = false;
            toast("清除密码失败：" + String(err || "未知错误"));
          });
      });
      ctrl.appendChild(btnDel);

      row.appendChild(main);
      row.appendChild(ctrl);
      savedPwList.appendChild(row);
    });
  }

  function refreshSavedPasswords() {
    if (!IS_TAURI || typeof Bridge.listSavedDevicePasswords !== "function") {
      renderSavedPasswords([]);
      return;
    }
    savedPwRefreshSeq += 1;
    var reqSeq = savedPwRefreshSeq;
    var listDevicesPromise =
      typeof Bridge.listMyDevices === "function"
        ? Bridge.listMyDevices().catch(function () { return []; })
        : Promise.resolve([]);
    listDevicesPromise
      .then(function (devs) {
        if (reqSeq !== savedPwRefreshSeq) return null;
        var keys = [];
        deviceNameByKey = {};
        if (Array.isArray(devs)) {
          devs.forEach(function (d) {
            if (!d || d.isLocal) return;
            var rawId = String(d.deviceId || d.deviceKey || "").trim();
            if (rawId) {
              keys.push(rawId);
              var label = d.alias || d.hostname || d.name || rawId;
              deviceNameByKey[rawId] = label;
              var digits = rawId.replace(/[\s-]/g, "");
              if (/^[1-9]\d{8}$/.test(digits)) {
                deviceNameByKey[digits] = label;
              }
            }
          });
        }
        return Bridge.listSavedDevicePasswords(keys);
      })
      .then(function (items) {
        if (reqSeq !== savedPwRefreshSeq || items === null) return;
        renderSavedPasswords(items);
      })
      .catch(function () {
        if (reqSeq !== savedPwRefreshSeq) return;
        renderSavedPasswords([]);
      });
  }

  if (btnClearAllSavedPw) {
    btnClearAllSavedPw.addEventListener("click", function () {
      if (!IS_TAURI || typeof Bridge.clearAllDeviceOsPasswords !== "function") return;
      btnClearAllSavedPw.disabled = true;
      Bridge.clearAllDeviceOsPasswords()
        .then(function () {
          toast("已清除全部已保存的被控端系统密码");
          refreshSavedPasswords();
        })
        .catch(function (err) {
          toast("清除全部密码失败：" + String(err || "未知错误"));
        })
        .then(function () {
          btnClearAllSavedPw.disabled = false;
        });
    });
  }

  refreshSavedPasswords();

})();
