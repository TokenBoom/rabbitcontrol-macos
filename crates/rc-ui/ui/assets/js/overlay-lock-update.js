/* overlay-lock-update.js —— 客户端「安全锁定」三段式交互与本地检查更新弹窗
 *
 * 加载顺序（由 index.html / settings.html 维护）：
 *   1. overlay-lock-update.js —— 本模块（安全锁定遮罩/密码弹窗、semver 工具、检查更新弹窗）
 *   2. overlay.js             —— 图标、Popover/Modal 核心、O1/O2/O3、关于弹窗、window.RCOverlay、boot
 */
(function () {
  "use strict";

  var ns = (globalThis.__rcOverlay = globalThis.__rcOverlay || {});

  /* ── 客户端「安全锁定」三段式交互（确认 → 设置安全密码 → 锁屏遮罩与解锁）── */
  var clientLockState = (ns.clientLockState = ns.clientLockState || {
    locked: false,
    hasPassword: false,
    accountMasked: ""
  });
  var lockScreenEl = null;

  function setBackgroundInert(isLocked) {
    var nodes = document.body ? document.body.children : [];
    for (var i = 0; i < nodes.length; i++) {
      var el = nodes[i];
      if (el === lockScreenEl) continue;
      if (isLocked) {
        el.setAttribute("aria-hidden", "true");
        try {
          el.inert = true;
        } catch (_) {}
      } else {
        el.removeAttribute("aria-hidden");
        try {
          el.inert = false;
        } catch (_) {}
      }
    }
  }

  function renderClientLockScreen(status) {
    if (status && typeof status === "object") {
      clientLockState.locked = Boolean(status.locked);
      clientLockState.hasPassword = Boolean(status.hasPassword);
      clientLockState.accountMasked =
        typeof status.accountMasked === "string" ? status.accountMasked : "";
    }
    if (!clientLockState.locked) {
      if (lockScreenEl && lockScreenEl.parentNode) {
        lockScreenEl.parentNode.removeChild(lockScreenEl);
      }
      lockScreenEl = null;
      setBackgroundInert(false);
      return;
    }
    ns.closeAll();
    if (!lockScreenEl) {
      lockScreenEl = document.createElement("div");
      lockScreenEl.className = "rc-lock-screen";
      lockScreenEl.setAttribute("role", "dialog");
      lockScreenEl.setAttribute("aria-modal", "true");
      lockScreenEl.setAttribute("aria-label", "客户端已锁定");
      document.body.appendChild(lockScreenEl);
    }
    setBackgroundInert(true);
    var SVG_NS = "http://www.w3.org/2000/svg";
    function buildLockShieldSvg() {
      var svg = document.createElementNS(SVG_NS, "svg");
      svg.setAttribute("width", "88");
      svg.setAttribute("height", "96");
      svg.setAttribute("viewBox", "0 0 88 96");
      svg.setAttribute("fill", "none");
      [
        ["path", { d: "M44 4L10 18v26c0 24 14.4 42.4 34 48 19.6-5.6 34-24 34-48V18L44 4z", fill: "rgba(255,255,255,0.92)", stroke: "rgba(255,255,255,1)", "stroke-width": "2" }],
        ["rect", { x: "30", y: "42", width: "28", height: "22", rx: "5", fill: "#2f7bff" }],
        ["path", { d: "M35 42v-7a9 9 0 0 1 18 0v7", stroke: "#2f7bff", "stroke-width": "4", "stroke-linecap": "round" }]
      ].forEach(function (item) {
        var el = document.createElementNS(SVG_NS, item[0]);
        Object.keys(item[1]).forEach(function (k) {
          el.setAttribute(k, item[1][k]);
        });
        svg.appendChild(el);
      });
      return svg;
    }

    var accountLabel = clientLockState.accountMasked || "";
    ns.clearChildren(lockScreenEl);

    var triggerBtn = ns.dom("button", {
      type: "button",
      className: "rc-lock-screen__btn",
      id: "rc-lock-unlock-trigger",
      textContent: "立即解锁"
    });
    var input = ns.dom("input", {
      type: "password",
      className: "rc-lock-input",
      id: "rc-lock-unlock-input",
      maxlength: "16",
      autocomplete: "off",
      placeholder: "请输入 8-16 位安全密码"
    });
    var eyeBtn = ns.dom(
      "button",
      {
        type: "button",
        className: "rc-lock-eye",
        id: "rc-lock-unlock-eye",
        "aria-label": "显示密码"
      },
      ns.iconEl("eye-off", 16)
    );
    var errEl = ns.dom("p", { className: "rc-lock-error", id: "rc-lock-unlock-err", hidden: true });
    var cancelBtn = ns.dom("button", {
      type: "button",
      className: "rc-btn rc-btn--secondary",
      id: "rc-lock-unlock-cancel",
      textContent: "取消"
    });
    var submitBtn = ns.dom("button", {
      type: "submit",
      className: "rc-btn rc-btn--primary",
      id: "rc-lock-unlock-submit",
      textContent: "确认解锁"
    });
    var form = ns.dom("form", { className: "rc-lock-screen__form", id: "rc-lock-unlock-form", hidden: true }, [
      ns.dom("div", { className: "rc-lock-input-wrap" }, [input, eyeBtn]),
      errEl,
      ns.dom("div", { className: "rc-lock-screen__form-actions" }, [cancelBtn, submitBtn])
    ]);

    var bodyChildren = [
      ns.dom("div", { className: "rc-lock-screen__shield", "aria-hidden": "true" }, buildLockShieldSvg()),
      ns.dom("h2", { className: "rc-lock-screen__title", textContent: "客户端已锁定" }),
      ns.dom("p", { className: "rc-lock-screen__desc", textContent: "防止客户端设置被修改，保障数据与使用安全" })
    ];
    if (accountLabel) {
      bodyChildren.push(ns.dom("div", { className: "rc-lock-screen__account", textContent: accountLabel }));
    }
    bodyChildren.push(triggerBtn, form);

    lockScreenEl.appendChild(ns.dom("div", { className: "rc-lock-screen__drag", "data-tauri-drag-region": true }));
    lockScreenEl.appendChild(ns.dom("div", { className: "rc-lock-screen__body" }, bodyChildren));
    if (triggerBtn) {
      window.setTimeout(function () {
        if (clientLockState.locked && triggerBtn && !triggerBtn.hidden) {
          triggerBtn.focus();
        }
      }, 0);
    }

    triggerBtn.addEventListener("click", function () {
      triggerBtn.hidden = true;
      form.hidden = false;
      errEl.hidden = true;
      input.value = "";
      input.focus();
    });
    cancelBtn.addEventListener("click", function () {
      form.hidden = true;
      triggerBtn.hidden = false;
      errEl.hidden = true;
      input.value = "";
    });
    eyeBtn.addEventListener("click", function () {
      var show = input.type === "password";
      input.type = show ? "text" : "password";
      ns.clearChildren(eyeBtn);
      eyeBtn.appendChild(ns.iconEl(show ? "eye" : "eye-off", 16));
      eyeBtn.setAttribute("aria-label", show ? "隐藏密码" : "显示密码");
    });
    form.addEventListener("submit", function (e) {
      e.preventDefault();
      var pw = input.value || "";
      if (!pw) {
        errEl.textContent = "请输入安全密码";
        errEl.hidden = false;
        return;
      }
      if (window.RCBridge && window.RCBridge.isTauri && typeof window.RCBridge.unlockClient === "function") {
        submitBtn.disabled = true;
        errEl.hidden = true;
        window.RCBridge.unlockClient(pw)
          .then(function (next) {
            renderClientLockScreen(next);
            ns.toast("客户端已解锁");
          })
          .catch(function (err) {
            errEl.textContent = String(err || "安全密码错误");
            errEl.hidden = false;
            input.select();
          })
          .then(function () {
            submitBtn.disabled = false;
          });
      } else {
        renderClientLockScreen({ locked: false, hasPassword: true });
        ns.toast("客户端已解锁");
      }
    });
  }

  function openSetLockPasswordModal() {
    var layer = document.createElement("div");
    layer.className = "rc-layer rc-layer--confirm";

    var p1 = ns.dom("input", {
      type: "password",
      className: "rc-lock-input",
      id: "rc-lock-pwd-1",
      maxlength: "16",
      autocomplete: "off",
      placeholder: "请输入 8-16 位安全密码"
    });
    var p2 = ns.dom("input", {
      type: "password",
      className: "rc-lock-input",
      id: "rc-lock-pwd-2",
      maxlength: "16",
      autocomplete: "off",
      placeholder: "请输入 8-16 位安全密码"
    });
    var eye1 = ns.dom("button", { type: "button", className: "rc-lock-eye", "data-eye-for": "rc-lock-pwd-1", "aria-label": "显示密码" }, ns.iconEl("eye-off", 16));
    var eye2 = ns.dom("button", { type: "button", className: "rc-lock-eye", "data-eye-for": "rc-lock-pwd-2", "aria-label": "显示密码" }, ns.iconEl("eye-off", 16));
    var errEl = ns.dom("p", { className: "rc-lock-error", id: "rc-lock-pwd-err", hidden: true });
    var cancelBtn = ns.dom("button", { type: "button", className: "rc-btn rc-btn--secondary", "data-action": "cancel", textContent: "取消" });
    var submitBtn = ns.dom("button", { type: "submit", className: "rc-btn rc-btn--primary", id: "rc-lock-pwd-submit", disabled: true, textContent: "保存并锁定" });
    var form = ns.dom("form", { className: "rc-lock-pwd__form", id: "rc-lock-pwd-form" }, [
      ns.dom("div", { className: "rc-lock-pwd__box" }, [
        ns.dom("label", { className: "rc-lock-pwd__row" }, [
          ns.dom("span", { className: "rc-lock-pwd__label", textContent: "安全密码" }),
          ns.dom("div", { className: "rc-lock-input-wrap" }, [p1, eye1])
        ]),
        ns.dom("label", { className: "rc-lock-pwd__row" }, [
          ns.dom("span", { className: "rc-lock-pwd__label", textContent: "确认密码" }),
          ns.dom("div", { className: "rc-lock-input-wrap" }, [p2, eye2])
        ])
      ]),
      errEl,
      ns.dom("div", { className: "rc-lock-pwd__actions" }, [cancelBtn, submitBtn])
    ]);
    layer.appendChild(
      ns.dom("div", { className: "rc-lock-pwd", role: "dialog", "aria-modal": "true", "aria-labelledby": "rc-lock-pwd-title" }, [
        ns.dom("h2", { className: "rc-lock-pwd__title", id: "rc-lock-pwd-title", textContent: "设置安全密码" }),
        form
      ])
    );

    function updateValid() {
      var v1 = p1.value || "";
      var v2 = p2.value || "";
      var lenOk = v1.length >= 8 && v1.length <= 16;
      var same = v1 === v2;
      if (v2.length > 0 && !same) {
        errEl.textContent = "两次输入的安全密码不一致";
        errEl.hidden = false;
      } else if (v1.length > 0 && !lenOk) {
        errEl.textContent = "安全密码长度需为 8-16 位";
        errEl.hidden = false;
      } else {
        errEl.hidden = true;
      }
      submitBtn.disabled = !(lenOk && same);
    }

    p1.addEventListener("input", updateValid);
    p2.addEventListener("input", updateValid);

    [
      [eye1, p1],
      [eye2, p2]
    ].forEach(function (pair) {
      var btn = pair[0];
      var target = pair[1];
      btn.addEventListener("click", function () {
        var show = target.type === "password";
        target.type = show ? "text" : "password";
        ns.clearChildren(btn);
        btn.appendChild(ns.iconEl(show ? "eye" : "eye-off", 16));
        btn.setAttribute("aria-label", show ? "隐藏密码" : "显示密码");
      });
    });

    cancelBtn.addEventListener("click", function () {
      ns.popModal(layer);
    });

    form.addEventListener("submit", function (e) {
      e.preventDefault();
      var pw = p1.value || "";
      if (pw.length < 8 || pw.length > 16 || pw !== (p2.value || "")) {
        updateValid();
        return;
      }
      if (window.RCBridge && window.RCBridge.isTauri && typeof window.RCBridge.lockClient === "function") {
        submitBtn.disabled = true;
        window.RCBridge.lockClient(pw)
          .then(function (next) {
            ns.popModal(layer);
            renderClientLockScreen(next);
          })
          .catch(function (err) {
            errEl.textContent = String(err || "锁定失败");
            errEl.hidden = false;
            submitBtn.disabled = false;
          });
      } else {
        ns.popModal(layer);
        renderClientLockScreen({ locked: true, hasPassword: true, accountMasked: ns.MOCK.phone });
      }
    });

    ns.pushModal(
      layer,
      function () {
        ns.popModal(layer);
      },
      p1
    );
  }

  function openLockConfirmModal(status) {
    var layer = document.createElement("div");
    layer.className = "rc-layer rc-layer--confirm";
    var cancelBtn = ns.dom("button", {
      type: "button",
      className: "rc-lock-confirm__btn rc-lock-confirm__btn--cancel",
      "data-action": "cancel",
      textContent: "取消"
    });
    var okBtn = ns.dom("button", {
      type: "button",
      className: "rc-lock-confirm__btn rc-lock-confirm__btn--ok",
      "data-action": "ok",
      textContent: "确定"
    });
    layer.appendChild(
      ns.dom("div", { className: "rc-lock-confirm", role: "alertdialog", "aria-modal": "true", "aria-labelledby": "rc-lock-c-title" }, [
        ns.dom("div", { className: "rc-lock-confirm__badge", "aria-hidden": "true", textContent: "!" }),
        ns.dom("h2", { className: "rc-lock-confirm__title", id: "rc-lock-c-title", textContent: "确定要开启客户端锁定吗？" }),
        ns.dom("p", { className: "rc-lock-confirm__desc", textContent: "防止客户端设置被修改，保障数据与使用安全。" }),
        ns.dom("div", { className: "rc-lock-confirm__actions" }, [cancelBtn, okBtn])
      ])
    );

    cancelBtn.addEventListener("click", function () {
      ns.popModal(layer);
    });
    okBtn.addEventListener("click", function () {
      ns.popModal(layer);
      var hasPwd = Boolean(status && status.hasPassword);
      if (!hasPwd) {
        openSetLockPasswordModal();
        return;
      }
      if (window.RCBridge && window.RCBridge.isTauri && typeof window.RCBridge.lockClient === "function") {
        window.RCBridge.lockClient(null)
          .then(function (next) {
            renderClientLockScreen(next);
          })
          .catch(function (err) {
            ns.toast("锁定失败：" + err);
          });
      } else {
        renderClientLockScreen({ locked: true, hasPassword: true, accountMasked: ns.MOCK.phone });
      }
    });

    ns.pushModal(
      layer,
      function () {
        ns.popModal(layer);
      },
      okBtn
    );
  }

  function triggerClientLock() {
    if (window.RCBridge && window.RCBridge.isTauri && typeof window.RCBridge.getClientLockStatus === "function") {
      window.RCBridge.getClientLockStatus()
        .then(function (st) {
          clientLockState.hasPassword = Boolean(st && st.hasPassword);
          clientLockState.locked = Boolean(st && st.locked);
          if (st && typeof st.accountMasked === "string") {
            clientLockState.accountMasked = st.accountMasked;
          }
          openLockConfirmModal(st);
        })
        .catch(function () {
          openLockConfirmModal(clientLockState);
        });
      return;
    }
    openLockConfirmModal(clientLockState);
  }

  /* ── 语义版本号比较与本机检查更新弹窗（O2「检查更新」与关于弹窗复用）── */
  function parseSemver(raw) {
    var clean = String(raw || "").trim().replace(/^[vV]/, "").split("-")[0].split("+")[0];
    var parts = clean.split(".");
    if (parts.length < 2 || parts.length > 3) return null;
    var nums = [];
    for (var i = 0; i < 3; i++) {
      var seg = parts[i] === undefined ? "0" : parts[i];
      if (!/^\d+$/.test(seg)) return null;
      nums.push(parseInt(seg, 10));
    }
    return nums;
  }

  function isNewerVersion(candidate, current) {
    var a = parseSemver(candidate);
    var b = parseSemver(current);
    if (!a || !b) return false;
    for (var i = 0; i < 3; i++) {
      if (a[i] !== b[i]) return a[i] > b[i];
    }
    return false;
  }

  function formatUpdateBytes(bytes) {
    var n = Number(bytes || 0);
    if (!isFinite(n) || n <= 0) return "0 B";
    if (n < 1024) return n + " B";
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + " KB";
    return (n / (1024 * 1024)).toFixed(1) + " MB";
  }

  function openUpdateDialog() {
    if (clientLockState.locked) return;
    if (document.querySelector(".rc-update")) return;
    ns.closePopover();

    var Bridge = window.RCBridge;
    var isTauri = Boolean(Bridge && Bridge.isTauri && typeof Bridge.checkForUpdates === "function");

    var layer = document.createElement("div");
    layer.className = "rc-layer";
    var card = document.createElement("div");
    card.className = "rc-update";
    card.setAttribute("role", "dialog");
    card.setAttribute("aria-modal", "true");
    card.setAttribute("aria-labelledby", "rc-update-title");
    card.tabIndex = -1;

    var head = document.createElement("div");
    head.className = "rc-update__head";
    var titleEl = document.createElement("h2");
    titleEl.className = "rc-update__title";
    titleEl.id = "rc-update-title";
    titleEl.textContent = "检查更新";
    var badgeEl = document.createElement("span");
    badgeEl.className = "rc-update__badge";
    badgeEl.hidden = true;
    head.appendChild(titleEl);
    head.appendChild(badgeEl);

    var summaryEl = document.createElement("p");
    summaryEl.className = "rc-update__summary";
    summaryEl.textContent = "正在连接更新服务器检查最新版本…";

    var notesEl = document.createElement("div");
    notesEl.className = "rc-update__notes rc-md";
    notesEl.hidden = true;

    var progressWrap = document.createElement("div");
    progressWrap.className = "rc-update__progress";
    progressWrap.hidden = true;
    var barTrack = document.createElement("div");
    barTrack.className = "rc-update__bar-track";
    var barFill = document.createElement("div");
    barFill.className = "rc-update__bar-fill";
    barTrack.appendChild(barFill);
    var metaRow = document.createElement("div");
    metaRow.className = "rc-update__meta";
    var metaStageEl = document.createElement("span");
    var metaBytesEl = document.createElement("span");
    metaRow.appendChild(metaStageEl);
    metaRow.appendChild(metaBytesEl);
    progressWrap.appendChild(barTrack);
    progressWrap.appendChild(metaRow);

    var errorEl = document.createElement("div");
    errorEl.className = "rc-update__error";
    errorEl.hidden = true;

    var footer = document.createElement("div");
    footer.className = "rc-update__footer";
    var secondaryBtn = document.createElement("button");
    secondaryBtn.type = "button";
    secondaryBtn.className = "rc-btn rc-btn--secondary";
    secondaryBtn.textContent = "关闭";
    var primaryBtn = document.createElement("button");
    primaryBtn.type = "button";
    primaryBtn.className = "rc-btn rc-btn--primary";
    primaryBtn.hidden = true;
    footer.appendChild(secondaryBtn);
    footer.appendChild(primaryBtn);

    card.appendChild(head);
    card.appendChild(summaryEl);
    card.appendChild(notesEl);
    card.appendChild(progressWrap);
    card.appendChild(errorEl);
    card.appendChild(footer);
    layer.appendChild(card);

    var unlistenProgress = null;
    var activeDownload = false;
    var busyStage = false;
    var closed = false;

    function detachProgressListener() {
      closed = true;
      if (typeof unlistenProgress === "function") {
        try {
          unlistenProgress();
        } catch (err) {
          /* ignore */
        }
        unlistenProgress = null;
      }
    }

    function cleanupAndClose() {
      if (closed) return;
      detachProgressListener();
      ns.popModal(layer);
    }

    function setErrorState(msg) {
      activeDownload = false;
      busyStage = false;
      progressWrap.hidden = true;
      errorEl.hidden = false;
      errorEl.textContent = String(msg || "检查更新失败");
      secondaryBtn.textContent = "关闭";
      secondaryBtn.disabled = false;
      secondaryBtn.onclick = cleanupAndClose;
      primaryBtn.hidden = false;
      primaryBtn.disabled = false;
      primaryBtn.textContent = "重试";
      primaryBtn.onclick = runCheck;
    }

    function applyCheckResult(res) {
      if (closed || activeDownload || busyStage) return;
      errorEl.hidden = true;
      progressWrap.hidden = true;
      if (!res) {
        setErrorState("未收到有效的版本响应");
        return;
      }
      var curVer = String(res.currentVersion || "");
      var latestVer = String(res.latestVersion || "");
      var hasUpd = Boolean(res.hasUpdate);
      var rel = res.release || {};
      var asset = res.selectedAsset || null;

      if (window.RCOverlay && typeof window.RCOverlay.onUpdateCheckResult === "function") {
        window.RCOverlay.onUpdateCheckResult(res);
      }

      if (!hasUpd) {
        titleEl.textContent = "当前已是最新版本";
        badgeEl.hidden = false;
        badgeEl.textContent = "v" + curVer;
        summaryEl.textContent =
          "你正在使用 RabbitControl v" + curVer + "（" + String(res.arch || "") + "），无需更新。";
        notesEl.hidden = true;
        secondaryBtn.textContent = "重新检查";
        secondaryBtn.onclick = runCheck;
        primaryBtn.hidden = false;
        primaryBtn.disabled = false;
        primaryBtn.textContent = "关闭";
        primaryBtn.onclick = cleanupAndClose;
        return;
      }

      titleEl.textContent = "发现新版本";
      badgeEl.hidden = false;
      badgeEl.textContent = "v" + curVer + " → v" + latestVer;
      var sizeHint = asset && asset.size ? "（安装包约 " + formatUpdateBytes(asset.size) + "）" : "";
      summaryEl.textContent =
        "检测到 RabbitControl v" + latestVer + sizeHint + "，下载并校验签名后将自动替换应用并重启。";
      if (rel.notes && String(rel.notes).trim()) {
        notesEl.hidden = false;
        var notesText = String(rel.notes).trim();
        if (window.RCMarkdown && typeof window.RCMarkdown.renderTo === "function") {
          window.RCMarkdown.renderTo(notesEl, notesText);
        } else {
          notesEl.textContent = notesText;
        }
      } else {
        notesEl.hidden = true;
        notesEl.textContent = "";
      }

      secondaryBtn.textContent = "稍后再说";
      secondaryBtn.onclick = cleanupAndClose;

      if (!asset || !asset.sha256) {
        primaryBtn.hidden = true;
        errorEl.hidden = false;
        errorEl.textContent =
          "该版本暂未找到适用于当前架构（" + String(res.arch || "") + "）的已校验安装包。";
        return;
      }

      primaryBtn.hidden = false;
      primaryBtn.disabled = false;
      primaryBtn.textContent = "立即下载并更新";
      primaryBtn.onclick = function () {
        if (!Bridge || typeof Bridge.startSelfUpdate !== "function") return;
        activeDownload = true;
        busyStage = true;
        errorEl.hidden = true;
        progressWrap.hidden = false;
        barFill.style.width = "0%";
        metaStageEl.textContent = "准备下载更新包…";
        metaBytesEl.textContent = "";
        primaryBtn.disabled = true;
        primaryBtn.textContent = "更新中…";
        secondaryBtn.textContent = "取消下载";
        secondaryBtn.onclick = function () {
          if (activeDownload && typeof Bridge.cancelSelfUpdate === "function") {
            secondaryBtn.disabled = true;
            Bridge.cancelSelfUpdate().catch(function () {});
          } else {
            cleanupAndClose();
          }
        };

        Bridge.startSelfUpdate().catch(function (err) {
          if (!closed) setErrorState(String(err || "启动更新失败"));
        });
      };
    }

    function runCheck() {
      if (closed) return;
      activeDownload = false;
      busyStage = false;
      titleEl.textContent = "检查更新";
      badgeEl.hidden = true;
      errorEl.hidden = true;
      notesEl.hidden = true;
      progressWrap.hidden = true;
      summaryEl.textContent = "正在连接 GitHub Releases 检查最新版本…";
      secondaryBtn.disabled = false;
      secondaryBtn.textContent = "关闭";
      secondaryBtn.onclick = cleanupAndClose;
      primaryBtn.hidden = true;
      primaryBtn.disabled = true;
      primaryBtn.onclick = null;

      if (!isTauri) {
        titleEl.textContent = "当前已是最新版本";
        summaryEl.textContent = "浏览器预览模式下暂不连接远端更新服务器。";
        return;
      }

      Bridge.checkForUpdates()
        .then(applyCheckResult)
        .catch(function (err) {
          if (!closed && !activeDownload && !busyStage) {
            setErrorState(String(err || "检查更新失败"));
          }
        });
    }

    if (isTauri && typeof Bridge.onUpdaterProgress === "function") {
      Bridge.onUpdaterProgress(function (p) {
        if (closed || !p || !p.stage) return;
        progressWrap.hidden = false;
        var pct = Math.max(0, Math.min(100, Number(p.progressPct || 0)));
        barFill.style.width = pct + "%";
        metaStageEl.textContent = String(p.message || "处理中…");
        if (p.totalBytes && Number(p.totalBytes) > 0) {
          metaBytesEl.textContent =
            formatUpdateBytes(p.downloadedBytes) + " / " + formatUpdateBytes(p.totalBytes) + " (" + pct + "%)";
        } else if (pct > 0) {
          metaBytesEl.textContent = pct + "%";
        } else {
          metaBytesEl.textContent = "";
        }

        if (p.stage === "downloading" || p.stage === "verifying") {
          activeDownload = true;
          busyStage = true;
          errorEl.hidden = true;
          primaryBtn.hidden = false;
          primaryBtn.disabled = true;
          primaryBtn.textContent = p.stage === "verifying" ? "校验中…" : "更新中…";
          secondaryBtn.disabled = false;
          secondaryBtn.textContent = "取消下载";
          secondaryBtn.onclick = function () {
            if (activeDownload && typeof Bridge.cancelSelfUpdate === "function") {
              secondaryBtn.disabled = true;
              Bridge.cancelSelfUpdate().catch(function () {});
            } else {
              cleanupAndClose();
            }
          };
        } else if (p.stage === "installing" || p.stage === "restarting") {
          activeDownload = false;
          busyStage = true;
          primaryBtn.hidden = false;
          secondaryBtn.disabled = true;
          primaryBtn.disabled = true;
          primaryBtn.textContent = p.stage === "restarting" ? "正在重启…" : "正在安装…";
        } else if (p.stage === "failed") {
          setErrorState(p.error || p.message || "更新失败");
        }
      })
        .then(function (fn) {
          if (closed && typeof fn === "function") {
            fn();
          } else {
            unlistenProgress = fn;
          }
        })
        .catch(function () {});
    }

    ns.pushModal(
      layer,
      function () {
        if (busyStage || activeDownload) return;
        cleanupAndClose();
      },
      card,
      detachProgressListener
    );
    runCheck();
  }

  ns.renderClientLockScreen = renderClientLockScreen;
  ns.triggerClientLock = triggerClientLock;
  ns.isNewerVersion = isNewerVersion;
  ns.formatUpdateBytes = formatUpdateBytes;
  ns.openUpdateDialog = openUpdateDialog;
})();
