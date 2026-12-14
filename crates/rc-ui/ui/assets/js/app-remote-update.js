/* app-remote-update.js —— 自动更新版本缓存与主窗无头远程升级控制器（A1 + A3） */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  var SILENT_UPDATE_CHECK_TTL_MS = 10 * 60 * 1000;
  var SILENT_UPDATE_RETRY_BACKOFF_MS = 60 * 1000;

  function isNewerSemver(ctx, candidate, current) {
    if (ctx.Overlay && typeof ctx.Overlay.isNewerVersion === "function") {
      return ctx.Overlay.isNewerVersion(candidate, current);
    }
    return false;
  }

  function isVersionAtLeast(ctx, current, target) {
    var cur = String(current || "").trim();
    var tgt = String(target || "").trim();
    var semverRe = /^v?\d+\.\d+\.\d+/i;
    if (!semverRe.test(cur) || !semverRe.test(tgt)) {
      return false;
    }
    return !isNewerSemver(ctx, tgt, cur);
  }

  function formatBytesHuman(ctx, bytes) {
    if (ctx.Overlay && typeof ctx.Overlay.formatUpdateBytes === "function") {
      return ctx.Overlay.formatUpdateBytes(bytes);
    }
    return String(bytes || 0) + " B";
  }

  function normalizeRemoteUpdateOs(os) {
    var lower = String(os || "").trim().toLowerCase();
    if (lower === "macos" || lower === "darwin") return "macos";
    if (lower === "windows" || lower === "win" || lower === "win32") return "windows";
    return "";
  }

  function isRemoteUpdateSupportedOs(os) {
    return Boolean(normalizeRemoteUpdateOs(os));
  }

  function getCachedReleaseForOs(ctx, os) {
    var norm = normalizeRemoteUpdateOs(os);
    if (!norm || !ctx || !ctx.runtime) return null;
    var byOs = ctx.runtime.latestReleasesByOs;
    if (byOs && byOs[norm] && byOs[norm].version) {
      return byOs[norm];
    }
    if (norm === "macos" && ctx.runtime.latestRelease && ctx.runtime.latestRelease.version) {
      return ctx.runtime.latestRelease;
    }
    return null;
  }

  function setCachedReleaseForOs(ctx, os, rel) {
    var norm = normalizeRemoteUpdateOs(os);
    if (!norm || !ctx || !ctx.runtime || !rel || !rel.version) return;
    if (!ctx.runtime.latestReleasesByOs) {
      ctx.runtime.latestReleasesByOs = {};
    }
    ctx.runtime.latestReleasesByOs[norm] = rel;
    if (norm === "macos") {
      ctx.runtime.latestRelease = rel;
    }
  }

  function getDeviceLatestRelease(ctx, device) {
    if (!device) return null;
    var rawOs = device.os ? String(device.os) : "macos";
    return getCachedReleaseForOs(ctx, rawOs);
  }

  function hasControllableRemoteDeviceForOs(ctx, targetOs) {
    var norm = normalizeRemoteUpdateOs(targetOs);
    if (!norm || !ctx || !ctx.state || !Array.isArray(ctx.state.myDevices)) return false;
    return ctx.state.myDevices.some(function (d) {
      return Boolean(
        d &&
          d.isMine &&
          !d.isLocal &&
          d.allowRemoteControl !== false &&
          normalizeRemoteUpdateOs(d.os) === norm
      );
    });
  }

  function hasDeviceUpdate(ctx, device) {
    if (
      !ctx.IS_TAURI ||
      !device ||
      !device.isMine ||
      device.isLocal ||
      !device.online ||
      !device.allowRemoteControl
    ) {
      return false;
    }
    var latestRelease = getDeviceLatestRelease(ctx, device);
    if (!latestRelease || !latestRelease.version) return false;
    if (!device.appVersion) return false;
    return isNewerSemver(ctx, latestRelease.version, device.appVersion);
  }

  function updateLocalAppUpdateButton(ctx, releaseOverride, currentVersionOverride) {
    var btn = document.getElementById("btnLocalAppUpdate");
    if (!btn) return;
    if (!ctx || !ctx.IS_TAURI) {
      btn.hidden = true;
      return;
    }
    var latestRelease =
      releaseOverride !== undefined ? releaseOverride : ctx.runtime.latestRelease;
    var currentVersion =
      currentVersionOverride !== undefined
        ? currentVersionOverride
        : ctx.runtime.localAppVersion;
    if (
      !latestRelease ||
      !latestRelease.version ||
      !currentVersion ||
      !isNewerSemver(ctx, latestRelease.version, currentVersion)
    ) {
      btn.hidden = true;
      return;
    }
    var label = "发现新版本 v" + latestRelease.version + "，点击升级本机程序";
    btn.title = label;
    btn.setAttribute("aria-label", label);
    btn.hidden = false;
  }

  function ensureLocalAppVersionThenSync(ctx) {
    if (ctx.runtime.localAppVersion) {
      updateLocalAppUpdateButton(ctx);
      return;
    }
    if (!ctx.IS_TAURI || typeof ctx.Bridge.getAppInfo !== "function") {
      updateLocalAppUpdateButton(ctx);
      return;
    }
    ctx.Bridge.getAppInfo()
      .then(function (info) {
        if (info && info.version) {
          ctx.runtime.localAppVersion = String(info.version);
        }
        updateLocalAppUpdateButton(ctx);
      })
      .catch(function () {
        updateLocalAppUpdateButton(ctx);
      });
  }

  function getSilentCheckBucket(ctx, normOs) {
    if (!ctx.runtime.silentUpdateStateByOs) {
      ctx.runtime.silentUpdateStateByOs = {};
    }
    var bucket = ctx.runtime.silentUpdateStateByOs[normOs];
    if (!bucket) {
      bucket =
        normOs === "macos"
          ? {
              inFlight: Boolean(ctx.runtime.silentUpdateCheckInFlight),
              lastCheckAt: Number(ctx.runtime.lastSilentUpdateCheckAt || 0),
              lastAttemptAt: Number(ctx.runtime.lastSilentUpdateAttemptAt || 0)
            }
          : { inFlight: false, lastCheckAt: 0, lastAttemptAt: 0 };
      ctx.runtime.silentUpdateStateByOs[normOs] = bucket;
    }
    return bucket;
  }

  function runSilentUpdateCheckForOs(ctx, targetOs, force) {
    var norm = normalizeRemoteUpdateOs(targetOs || "macos");
    if (!norm || !ctx.IS_TAURI || typeof ctx.Bridge.checkForUpdates !== "function") return;
    var bucket = getSilentCheckBucket(ctx, norm);
    if (bucket.inFlight) return;
    var now = Date.now();
    if (!force) {
      if (bucket.lastCheckAt > 0 && now - bucket.lastCheckAt < SILENT_UPDATE_CHECK_TTL_MS) {
        return;
      }
      if (bucket.lastAttemptAt > 0 && now - bucket.lastAttemptAt < SILENT_UPDATE_RETRY_BACKOFF_MS) {
        return;
      }
    }
    bucket.inFlight = true;
    bucket.lastAttemptAt = now;
    if (norm === "macos") {
      ctx.runtime.silentUpdateCheckInFlight = true;
      ctx.runtime.lastSilentUpdateAttemptAt = now;
    }
    var checkPromise =
      norm === "macos" ? ctx.Bridge.checkForUpdates() : ctx.Bridge.checkForUpdates(norm);
    checkPromise
      .then(function (res) {
        var doneAt = Date.now();
        bucket.lastCheckAt = doneAt;
        if (norm === "macos") {
          ctx.runtime.lastSilentUpdateCheckAt = doneAt;
          if (res && res.currentVersion) {
            ctx.runtime.localAppVersion = String(res.currentVersion);
          }
        }
        if (res && res.release && res.release.version) {
          setCachedReleaseForOs(ctx, norm, res.release);
          if (ctx.state.route === "p3") ns.renderP3(ctx);
          if (ctx.state.route === "p1") {
            ns.renderP1(ctx);
            ns.renderTitlebar(ctx);
          }
        }
        if (norm === "macos") {
          ensureLocalAppVersionThenSync(ctx);
        }
      })
      .catch(function () {})
      .then(function () {
        bucket.inFlight = false;
        if (norm === "macos") {
          ctx.runtime.silentUpdateCheckInFlight = false;
        }
      });
  }

  function runSilentUpdateCheckIfStale(ctx, force) {
    runSilentUpdateCheckForOs(ctx, "macos", force);
    if (hasControllableRemoteDeviceForOs(ctx, "windows")) {
      runSilentUpdateCheckForOs(ctx, "windows", force);
    }
  }

  function runSilentUpdateCheckOnce(ctx) {
    runSilentUpdateCheckIfStale(ctx, false);
  }

  function cleanupMainRemoteUpdate(ctx, disconnectHeadless) {
    var updCtx = ctx.runtime.activeMainRemoteUpdate;
    if (!updCtx) return;
    updCtx.cancelled = true;
    ctx.runtime.activeMainRemoteUpdate = null;
    if (updCtx.waitTimer) {
      window.clearTimeout(updCtx.waitTimer);
      updCtx.waitTimer = 0;
    }
    if (updCtx.pollTimer) {
      window.clearInterval(updCtx.pollTimer);
      updCtx.pollTimer = 0;
    }
    if (updCtx.restartTimeoutTimer) {
      window.clearTimeout(updCtx.restartTimeoutTimer);
      updCtx.restartTimeoutTimer = 0;
    }
    if (typeof updCtx.unlisten === "function") {
      try {
        updCtx.unlisten();
      } catch (err) {
        /* ignore */
      }
      updCtx.unlisten = null;
    }
    if (
      disconnectHeadless &&
      updCtx.openedHeadless &&
      updCtx.openResolved &&
      updCtx.sessionId > 0 &&
      ctx.IS_TAURI
    ) {
      var liveSess =
        typeof ns.findActiveSessionById === "function"
          ? ns.findActiveSessionById(ctx, updCtx.sessionId)
          : null;
      if (!liveSess || !liveSess.mediaActive) {
        if (typeof ctx.Bridge.disconnectSession === "function") {
          ctx.Bridge.disconnectSession(updCtx.sessionId, false).catch(function () {});
        } else if (typeof ctx.Bridge.sessionCommand === "function") {
          ctx.Bridge.sessionCommand({ type: "disconnect" }, updCtx.sessionId).catch(function () {});
        }
      }
    }
  }

  function notifyMainRemoteUpdateDeviceStatus(ctx, device) {
    var updCtx = ctx.runtime.activeMainRemoteUpdate;
    if (!updCtx || !device || updCtx.deviceId !== device.id) return;
    if (
      (updCtx.stage === "restarting" || updCtx.stage === "restarting_timeout") &&
      device.online &&
      device.appVersion &&
      isVersionAtLeast(ctx, device.appVersion, updCtx.targetVersion)
    ) {
      if (updCtx.complete) updCtx.complete(device.appVersion);
    }
  }

  function openMainRemoteUpdateModal(ctx, device) {
    if (!ctx.IS_TAURI || !device || !device.deviceId || device.isLocal) return;
    var targetOs = normalizeRemoteUpdateOs(device.os || "macos");
    if (!targetOs) {
      ns.toast(ctx, "暂不支持远程更新该操作系统设备");
      return;
    }
    if (!ns.canEnterDeviceControlPage(device)) {
      if (ns.isRemoteControlDisabled(device)) {
        ns.toast(ctx, "设备「" + device.name + "」未开启允许远程控制，请先在设备端开启");
      }
      return;
    }
    if (!device.online) {
      ns.toast(ctx, "设备「" + device.name + "」当前离线，无法远程更新");
      return;
    }

    var wrap = ns.el("div", "rc-modal__update-wrap");
    var verBadge = ns.el("div", "rc-modal__ver-badge", "正在获取最新版本信息…");
    var descEl = ns.el(
      "p",
      "rc-modal__desc",
      "升级完成后被控端将自动重启并恢复在线，整个过程在后台完成，不会弹出远控桌面窗口。"
    );
    var notesEl = ns.el("div", "rc-modal__notes rc-md");
    notesEl.hidden = true;

    var progWrap = ns.el("div", "rc-modal__progress");
    progWrap.hidden = true;
    var track = ns.el("div", "rc-modal__bar-track");
    var fill = ns.el("div", "rc-modal__bar-fill");
    track.appendChild(fill);
    var meta = ns.el("div", "rc-modal__progress-meta");
    var stageEl = ns.el("span", null, "准备连接被控端…");
    var bytesEl = ns.el("span", null, "");
    meta.appendChild(stageEl);
    meta.appendChild(bytesEl);
    progWrap.appendChild(track);
    progWrap.appendChild(meta);

    var errEl = ns.el("div", "rc-modal__error");
    errEl.hidden = true;

    wrap.appendChild(verBadge);
    wrap.appendChild(descEl);
    wrap.appendChild(notesEl);
    wrap.appendChild(progWrap);
    wrap.appendChild(errEl);

    var actions = ns.el("div", "rc-modal__actions");
    var cancelBtn = ns.el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var okBtn = ns.el("button", "rc-btn rc-btn--primary", "确认升级");
    okBtn.type = "button";
    okBtn.disabled = true;
    actions.appendChild(cancelBtn);
    actions.appendChild(okBtn);

    var resolvedRelease = null;
    var modalClosed = false;
    var releaseLoadGen = 0;

    function showErr(msg) {
      if (modalClosed) return;
      errEl.hidden = false;
      errEl.textContent = String(msg || "远程更新失败");
      okBtn.hidden = false;
      okBtn.disabled = false;
      okBtn.textContent = "重试";
      cancelBtn.hidden = false;
      cancelBtn.disabled = false;
      cancelBtn.textContent = "关闭";
    }

    function applyRelease(rel) {
      if (modalClosed) return;
      resolvedRelease = rel;
      setCachedReleaseForOs(ctx, targetOs, rel);
      errEl.hidden = true;
      var curLabel = device.appVersion ? "v" + device.appVersion : "当前版本";
      verBadge.textContent = curLabel + " → v" + rel.version;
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
      if (device.appVersion && !isNewerSemver(ctx, rel.version, device.appVersion)) {
        descEl.textContent =
          "设备「" + device.name + "」当前已是最新版本（v" + device.appVersion + "），无需升级。";
        okBtn.hidden = true;
        cancelBtn.textContent = "关闭";
        return;
      }
      okBtn.hidden = false;
      okBtn.disabled = false;
      okBtn.textContent = "确认升级";
    }

    function loadLatestRelease() {
      if (modalClosed || typeof ctx.Bridge.checkForUpdates !== "function") return;
      var myGen = ++releaseLoadGen;
      errEl.hidden = true;
      verBadge.textContent = "正在获取最新版本信息…";
      okBtn.disabled = true;
      okBtn.textContent = "检查中…";
      var req =
        targetOs === "macos"
          ? ctx.Bridge.checkForUpdates()
          : ctx.Bridge.checkForUpdates(targetOs);
      req
        .then(function (res) {
          if (modalClosed || myGen !== releaseLoadGen) return;
          if (res && res.release && res.release.version) {
            applyRelease(res.release);
          } else {
            showErr("未获取到有效的最新版本信息");
          }
        })
        .catch(function (err) {
          if (modalClosed || myGen !== releaseLoadGen) return;
          showErr("检查更新失败：" + String(err));
        });
    }

    function abortAndCleanupModal() {
      if (modalClosed) return;
      modalClosed = true;
      var active = ctx.runtime.activeMainRemoteUpdate;
      if (
        active &&
        active.stage !== "restarting" &&
        active.stage !== "restarting_timeout" &&
        active.stage !== "succeeded" &&
        active.stage !== "installing"
      ) {
        if (
          active.sessionId > 0 &&
          typeof ctx.Bridge.cancelRemoteUpdate === "function"
        ) {
          ctx.Bridge.cancelRemoteUpdate(active.sessionId).catch(function () {});
        }
        cleanupMainRemoteUpdate(ctx, true);
      } else {
        cleanupMainRemoteUpdate(ctx, false);
      }
    }

    cancelBtn.addEventListener("click", function () {
      abortAndCleanupModal();
      ns.closeModal(ctx);
    });

    okBtn.addEventListener("click", function () {
      var curActive = ctx.runtime.activeMainRemoteUpdate;
      if (curActive && curActive.stage === "restarting_timeout") {
        curActive.stage = "restarting";
        okBtn.disabled = true;
        okBtn.textContent = "检查中…";
        stageEl.textContent = "正在重新检查被控端版本与在线状态…";
        if (curActive.restartCheck) {
          curActive.restartCheck();
        }
        return;
      }
      if (!resolvedRelease || !resolvedRelease.version) {
        loadLatestRelease();
        return;
      }
      var latestDevice = ns.findMyDeviceById(ctx, device.deviceId) || device;
      if (ns.isRemoteControlDisabled(latestDevice)) {
        showErr("设备「" + latestDevice.name + "」已关闭允许远程控制，请先在设备端开启");
        return;
      }
      cleanupMainRemoteUpdate(ctx, false);
      errEl.hidden = true;
      progWrap.hidden = false;
      fill.style.width = "0%";
      stageEl.textContent = "正在静默建立加密控制通道…";
      bytesEl.textContent = "";
      okBtn.hidden = false;
      okBtn.disabled = true;
      okBtn.textContent = "升级中…";
      cancelBtn.hidden = false;
      cancelBtn.disabled = false;
      cancelBtn.textContent = "取消升级";

      var targetVer = String(resolvedRelease.version);
      var existingSess = ns.findActiveSessionForDevice(ctx, device);
      var alreadyConnected = Boolean(existingSess && existingSess.active);
      var updCtx = {
        deviceId: device.id,
        device: device,
        sessionId: alreadyConnected && existingSess.sessionId > 0 ? existingSess.sessionId : 0,
        targetVersion: targetVer,
        openedHeadless: !alreadyConnected,
        openResolved: alreadyConnected,
        cancelled: false,
        triggered: false,
        stage: "connecting",
        waitTimer: 0,
        pollTimer: 0,
        pollInFlight: false,
        restartTimeoutTimer: 0,
        restartCheck: null,
        unlisten: null,
        complete: function (newVer) {
          if (
            modalClosed ||
            updCtx.cancelled ||
            ctx.runtime.activeMainRemoteUpdate !== updCtx ||
            updCtx.stage === "succeeded"
          ) {
            return;
          }
          var cleanVer = String(newVer || updCtx.targetVersion || "").replace(/^v/i, "");
          updCtx.stage = "succeeded";
          if (cleanVer) {
            device.appVersion = cleanVer;
            device.online = true;
            var listed = ns.findMyDeviceById(ctx, device.deviceId || device.id);
            if (listed) {
              listed.appVersion = cleanVer;
              listed.online = true;
            }
          }
          ns.paintSidebarRows(ctx);
          if (ctx.state.route === "p3") ns.renderP3(ctx);
          if (ctx.state.route === "p1") {
            ns.renderP1(ctx);
            ns.renderTitlebar(ctx);
          }
          progWrap.hidden = false;
          errEl.hidden = true;
          fill.style.width = "100%";
          stageEl.textContent = "升级完成，设备已上线（v" + cleanVer + "）";
          bytesEl.textContent = "100%";
          okBtn.hidden = true;
          cancelBtn.hidden = false;
          cancelBtn.disabled = false;
          cancelBtn.textContent = "完成";
          cleanupMainRemoteUpdate(ctx, true);
          ns.refreshMyDevices(ctx, true);
          ns.toast(ctx, "设备「" + device.name + "」已升级至 v" + cleanVer);
        }
      };
      ctx.runtime.activeMainRemoteUpdate = updCtx;

      function checkPostRestartStatus() {
        if (
          modalClosed ||
          updCtx.cancelled ||
          ctx.runtime.activeMainRemoteUpdate !== updCtx ||
          (updCtx.stage !== "restarting" && updCtx.stage !== "restarting_timeout")
        ) {
          return;
        }
        var latest = ns.findMyDeviceById(ctx, updCtx.deviceId);
        if (
          latest &&
          latest.online &&
          latest.appVersion &&
          isVersionAtLeast(ctx, latest.appVersion, updCtx.targetVersion)
        ) {
          updCtx.complete(latest.appVersion);
          return;
        }
        if (updCtx.pollInFlight) return;
        updCtx.pollInFlight = true;
        var hvPromise =
          typeof ctx.Bridge.getSessionHostVersion === "function" && updCtx.sessionId > 0
            ? ctx.Bridge.getSessionHostVersion(updCtx.sessionId).catch(function () {
                return null;
              })
            : Promise.resolve(null);
        Promise.all([
          hvPromise,
          ns.refreshMyDevices(ctx, true).catch(function () {
            return null;
          })
        ])
          .then(function (results) {
            updCtx.pollInFlight = false;
            if (
              modalClosed ||
              updCtx.cancelled ||
              ctx.runtime.activeMainRemoteUpdate !== updCtx ||
              updCtx.stage === "succeeded"
            ) {
              return;
            }
            var hv = results[0];
            if (hv && hv.version && isVersionAtLeast(ctx, hv.version, updCtx.targetVersion)) {
              updCtx.complete(hv.version);
            }
          })
          .catch(function () {
            updCtx.pollInFlight = false;
          });
      }

      function startRestartPolling() {
        if (modalClosed || updCtx.cancelled || ctx.runtime.activeMainRemoteUpdate !== updCtx) return;
        checkPostRestartStatus();
        if (!updCtx.pollTimer) {
          updCtx.pollTimer = window.setInterval(checkPostRestartStatus, 3000);
        }
        if (!updCtx.restartTimeoutTimer) {
          updCtx.restartTimeoutTimer = window.setTimeout(function () {
            updCtx.restartTimeoutTimer = 0;
            if (
              modalClosed ||
              updCtx.cancelled ||
              ctx.runtime.activeMainRemoteUpdate !== updCtx ||
              updCtx.stage !== "restarting"
            ) {
              return;
            }
            if (updCtx.pollTimer) {
              window.clearInterval(updCtx.pollTimer);
              updCtx.pollTimer = 0;
            }
            updCtx.stage = "restarting_timeout";
            stageEl.textContent = "等待被控端恢复在线超时，若目标已重启可点击「刷新状态」或关闭弹窗";
            cancelBtn.hidden = false;
            cancelBtn.disabled = false;
            cancelBtn.textContent = "关闭";
            okBtn.hidden = false;
            okBtn.disabled = false;
            okBtn.textContent = "刷新状态";
          }, 120000);
        }
      }
      updCtx.restartCheck = startRestartPolling;

      function tryTriggerWithHostVersion(hv) {
        if (
          modalClosed ||
          updCtx.cancelled ||
          ctx.runtime.activeMainRemoteUpdate !== updCtx ||
          updCtx.triggered
        ) {
          return;
        }
        if (!hv || typeof hv !== "object") return;
        updCtx.triggered = true;
        if (updCtx.waitTimer) {
          window.clearTimeout(updCtx.waitTimer);
          updCtx.waitTimer = 0;
        }
        if (hv.os && normalizeRemoteUpdateOs(hv.os) !== targetOs) {
          cleanupMainRemoteUpdate(ctx, true);
          showErr("目标设备系统类型与检查结果不一致，请重新打开更新弹窗重试");
          return;
        }
        if (!hv.isOwnerSession) {
          cleanupMainRemoteUpdate(ctx, true);
          showErr("安全限制：仅本人同账号自控会话允许远程升级被控端");
          return;
        }
        if (!hv.updateCapable) {
          cleanupMainRemoteUpdate(ctx, true);
          showErr(
            targetOs === "windows"
              ? "目标 Windows 设备当前版本或运行环境暂不支持远程自动升级（请先在该设备手动升级至支持远程更新的版本，并确保已安装系统后台服务）"
              : "目标设备当前环境暂不支持自动安装更新"
          );
          return;
        }
        if (hv.version && !isNewerSemver(ctx, targetVer, hv.version)) {
          cleanupMainRemoteUpdate(ctx, true);
          stageEl.textContent = "目标设备已是最新版本（v" + hv.version + "）";
          fill.style.width = "100%";
          okBtn.hidden = true;
          cancelBtn.hidden = false;
          cancelBtn.disabled = false;
          cancelBtn.textContent = "关闭";
          return;
        }
        stageEl.textContent = "已校验机主权限，正在下发升级指令…";
        ctx.Bridge.triggerRemoteUpdate(targetVer, updCtx.sessionId || null).catch(function (err) {
          if (ctx.runtime.activeMainRemoteUpdate !== updCtx || updCtx.cancelled) return;
          cleanupMainRemoteUpdate(ctx, true);
          showErr(err);
        });
      }

      function onUpdateEvent(upd) {
        if (
          modalClosed ||
          updCtx.cancelled ||
          ctx.runtime.activeMainRemoteUpdate !== updCtx ||
          !upd ||
          !upd.kind
        ) {
          return;
        }
        if (!updCtx.openResolved || updCtx.sessionId <= 0) {
          return;
        }
        var evSid = Number(upd.sessionId || 0);
        if (evSid > 0 && evSid !== updCtx.sessionId) {
          return;
        }
        var data = upd.data || upd;
        if (upd.kind === "host_version") {
          if (updCtx.stage === "restarting" || updCtx.stage === "restarting_timeout") {
            if (data && data.version && isVersionAtLeast(ctx, data.version, updCtx.targetVersion)) {
              updCtx.complete(data.version);
            }
            return;
          }
          tryTriggerWithHostVersion(data);
          return;
        }
        if (upd.kind === "negotiated") {
          if (
            (updCtx.stage === "restarting" || updCtx.stage === "restarting_timeout") &&
            updCtx.sessionId > 0 &&
            typeof ctx.Bridge.getSessionHostVersion === "function"
          ) {
            ctx.Bridge.getSessionHostVersion(updCtx.sessionId)
              .then(function (hv) {
                if (hv && hv.version && isVersionAtLeast(ctx, hv.version, updCtx.targetVersion)) {
                  updCtx.complete(hv.version);
                }
              })
              .catch(function () {});
          }
          return;
        }
        if (upd.kind === "remote_update_status") {
          if (updCtx.stage === "succeeded") return;
          var st = String(data.stage || "");
          if (st === "succeeded") {
            updCtx.complete(data.targetVersion || updCtx.targetVersion);
            return;
          }
          updCtx.stage = st;
          var pct = Math.max(0, Math.min(100, Number(data.progressPct || 0)));
          fill.style.width = pct + "%";
          stageEl.textContent = String(data.message || "处理中…");
          if (data.totalBytes && Number(data.totalBytes) > 0) {
            bytesEl.textContent =
              formatBytesHuman(ctx, data.downloadedBytes) +
              " / " +
              formatBytesHuman(ctx, data.totalBytes) +
              " (" +
              pct +
              "%)";
          } else if (pct > 0) {
            bytesEl.textContent = pct + "%";
          }
          if (st === "downloading" || st === "relaying" || st === "verifying") {
            cancelBtn.hidden = false;
            cancelBtn.disabled = false;
            cancelBtn.textContent = "取消升级";
            okBtn.hidden = false;
            okBtn.disabled = true;
            okBtn.textContent = st === "relaying" ? "中转推送中…" : "升级中…";
          } else if (st === "installing") {
            cancelBtn.hidden = true;
            cancelBtn.disabled = true;
            okBtn.hidden = false;
            okBtn.disabled = true;
            okBtn.textContent = "安装中…";
          } else if (st === "restarting") {
            cancelBtn.hidden = false;
            cancelBtn.disabled = false;
            cancelBtn.textContent = "后台等待";
            okBtn.hidden = false;
            okBtn.disabled = true;
            okBtn.textContent = "等待重连…";
            startRestartPolling();
          } else if (st === "failed") {
            cleanupMainRemoteUpdate(ctx, true);
            showErr(data.error || data.message || "被控端更新失败");
          }
          return;
        }
        if (upd.kind === "ended") {
          if (updCtx.stage === "restarting") {
            startRestartPolling();
            return;
          }
          if (updCtx.stage !== "restarting_timeout" && updCtx.stage !== "succeeded") {
            cleanupMainRemoteUpdate(ctx, false);
            showErr("远程连接已断开：" + String(data.reason || "请稍后重试"));
          }
        }
      }

      ctx.Bridge.onSessionUpdate(onUpdateEvent)
        .then(function (unlisten) {
          if (modalClosed || updCtx.cancelled || ctx.runtime.activeMainRemoteUpdate !== updCtx) {
            if (typeof unlisten === "function") unlisten();
            return;
          }
          updCtx.unlisten = unlisten;

          updCtx.waitTimer = window.setTimeout(function () {
            if (ctx.runtime.activeMainRemoteUpdate === updCtx && !updCtx.triggered) {
              cleanupMainRemoteUpdate(ctx, true);
              showErr("等待被控端上报版本超时（目标设备可能为旧版本，请先手动升级一次）");
            }
          }, 15000);

          if (alreadyConnected) {
            ctx.Bridge.getSessionHostVersion(updCtx.sessionId || null)
              .then(function (hv) {
                if (hv) tryTriggerWithHostVersion(hv);
              })
              .catch(function () {});
          } else {
            ctx.Bridge.openSession({
              target: device.deviceId,
              watchOnly: false,
              preferHardware: true,
              clipboardEnabled: false,
              audioEnabled: false,
              deviceName: device.name,
              headless: true
            })
              .then(function (openRes) {
                updCtx.openResolved = true;
                var openedSid =
                  openRes && Number.isInteger(Number(openRes.sessionId)) && Number(openRes.sessionId) > 0
                    ? Number(openRes.sessionId)
                    : 0;
                if (openedSid > 0) {
                  updCtx.sessionId = openedSid;
                  if (openRes && openRes.reused) {
                    updCtx.openedHeadless = false;
                  }
                }
                if (modalClosed || updCtx.cancelled || ctx.runtime.activeMainRemoteUpdate !== updCtx) {
                  if (updCtx.openedHeadless && updCtx.sessionId > 0) {
                    var cancelledLiveSess =
                      typeof ns.findActiveSessionById === "function"
                        ? ns.findActiveSessionById(ctx, updCtx.sessionId)
                        : null;
                    if (!cancelledLiveSess || !cancelledLiveSess.mediaActive) {
                      if (typeof ctx.Bridge.disconnectSession === "function") {
                        ctx.Bridge.disconnectSession(updCtx.sessionId, false).catch(function () {});
                      } else if (typeof ctx.Bridge.sessionCommand === "function") {
                        ctx.Bridge.sessionCommand({ type: "disconnect" }, updCtx.sessionId).catch(function () {});
                      }
                    }
                  }
                  return null;
                }
                return ctx.Bridge.getSessionHostVersion(updCtx.sessionId || null);
              })
              .then(function (hv) {
                if (hv) tryTriggerWithHostVersion(hv);
              })
              .catch(function (err) {
                if (modalClosed || updCtx.cancelled || ctx.runtime.activeMainRemoteUpdate !== updCtx) {
                  return;
                }
                cleanupMainRemoteUpdate(ctx, false);
                showErr("静默连接被控端失败：" + String(err));
              });
          }
        })
        .catch(function (err) {
          if (modalClosed || updCtx.cancelled || ctx.runtime.activeMainRemoteUpdate !== updCtx) return;
          cleanupMainRemoteUpdate(ctx, false);
          showErr(err);
        });
    });

    ns.showModal(ctx, {
      title: "远程升级「" + device.name + "」",
      content: wrap,
      actions: actions,
      dismissible: false,
      onCancel: abortAndCleanupModal
    });

    var cachedTargetRelease = getCachedReleaseForOs(ctx, targetOs);
    if (cachedTargetRelease && cachedTargetRelease.version) {
      applyRelease(cachedTargetRelease);
    } else {
      loadLatestRelease();
    }
  }

  ns.isNewerSemver = isNewerSemver;
  ns.isVersionAtLeast = isVersionAtLeast;
  ns.formatBytesHuman = formatBytesHuman;
  ns.normalizeRemoteUpdateOs = normalizeRemoteUpdateOs;
  ns.isRemoteUpdateSupportedOs = isRemoteUpdateSupportedOs;
  ns.getCachedReleaseForOs = getCachedReleaseForOs;
  ns.setCachedReleaseForOs = setCachedReleaseForOs;
  ns.getDeviceLatestRelease = getDeviceLatestRelease;
  ns.hasControllableRemoteDeviceForOs = hasControllableRemoteDeviceForOs;
  ns.hasDeviceUpdate = hasDeviceUpdate;
  ns.updateLocalAppUpdateButton = updateLocalAppUpdateButton;
  ns.runSilentUpdateCheckForOs = runSilentUpdateCheckForOs;
  ns.runSilentUpdateCheckIfStale = runSilentUpdateCheckIfStale;
  ns.runSilentUpdateCheckOnce = runSilentUpdateCheckOnce;
  ns.cleanupMainRemoteUpdate = cleanupMainRemoteUpdate;
  ns.notifyMainRemoteUpdateDeviceStatus = notifyMainRemoteUpdateDeviceStatus;
  ns.openMainRemoteUpdateModal = openMainRemoteUpdateModal;
})();
