/* session-remote-update.js —— S1 远程升级被控端确认弹窗、进度条与 Markdown 更新说明 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  function initRemoteUpdate(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var remoteUpdateState = state.remoteUpdateState;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var toast = ns.toast;

    var postRestartVerifyTimer = 0;
    var remoteUpdateReleaseLookupInFlight = false;
    var remoteUpdateReleaseLookupGen = 0;
    var remoteUpdateReleaseLookupOs = '';
    var cancelInFlight = false;
    var remoteUpdateOpGen = 0;

    function normalizeRemoteUpdateOs(os) {
      var lower = String(os || '').trim().toLowerCase();
      if (lower === 'macos' || lower === 'darwin') return 'macos';
      if (lower === 'windows' || lower === 'win' || lower === 'win32') return 'windows';
      return '';
    }

    function resolveHostOs(hv) {
      if (!hv || typeof hv !== 'object') return '';
      if (!hv.os) return 'macos';
      return normalizeRemoteUpdateOs(hv.os);
    }

    function getMatchedRelease(hv) {
      var rel = remoteUpdateState.latestRelease;
      if (!rel || !rel.version) return null;
      var hostOs = resolveHostOs(hv);
      var relOs = remoteUpdateState.releaseOs
        ? normalizeRemoteUpdateOs(remoteUpdateState.releaseOs)
        : 'macos';
      if (hostOs && relOs && hostOs !== relOs) return null;
      return rel;
    }

    function cancelPostRestartVerifyTimer() {
      if (postRestartVerifyTimer) {
        window.clearTimeout(postRestartVerifyTimer);
        postRestartVerifyTimer = 0;
      }
    }

    function syncRemoteUpdateUi() {
      var hv = remoteUpdateState.hostVersion;
      var rel = getMatchedRelease(hv);
      var targetVer = (rel && rel.version) || remoteUpdateState.targetVersion || '';
      /* 安全红线（A3）：非本人自控会话严禁展示任何升级图标与入口 */
      var isOwnerCapable = Boolean(hv && hv.isOwnerSession === true && hv.updateCapable === true);
      var hasNewer = Boolean(isOwnerCapable && targetVer && ns.isNewerSemver(targetVer, hv.version));
      var visible = isOwnerCapable && (hasNewer || remoteUpdateState.inProgress);

      if (dom.btnRemoteUpdate) {
        dom.btnRemoteUpdate.hidden = !visible;
        if (visible && targetVer) {
          dom.btnRemoteUpdate.title = remoteUpdateState.inProgress
            ? '被控端正在升级至 v' + targetVer
            : '被控端可升级至 v' + targetVer + '（当前 v' + hv.version + '），点击确认升级';
        }
      }
      if (dom.menuRemoteUpdateSep) dom.menuRemoteUpdateSep.hidden = !visible;
      if (dom.btnMenuRemoteUpdate) dom.btnMenuRemoteUpdate.hidden = !visible;
      if (dom.menuRemoteUpdateLabel && targetVer) {
        dom.menuRemoteUpdateLabel.textContent = remoteUpdateState.inProgress
          ? '正在升级被控端…'
          : '升级被控端至 v' + targetVer;
      }
      var awaitingPostRestartHostVersion =
        remoteUpdateState.inProgress && remoteUpdateState.stage === 'restarting' && !hv;
      if (
        !isOwnerCapable &&
        dom.remoteUpdateModalBackdrop &&
        !dom.remoteUpdateModalBackdrop.hidden &&
        !awaitingPostRestartHostVersion
      ) {
        dom.remoteUpdateModalBackdrop.hidden = true;
      }
    }

    function closeRemoteUpdateModal() {
      if (!dom.remoteUpdateModalBackdrop) return;
      if (remoteUpdateState.stage === 'installing') return;
      if (!remoteUpdateState.inProgress) {
        remoteUpdateState.lastError = '';
      }
      dom.remoteUpdateModalBackdrop.hidden = true;
      if (typeof ctx.fn.syncShortcutTapSuspended === 'function') {
        ctx.fn.syncShortcutTapSuspended();
      }
    }

    function setRemoteUpdateNotes(notes) {
      if (!dom.remoteUpdateNotes) return;
      var text = notes ? String(notes).trim() : '';
      if (!text) {
        dom.remoteUpdateNotes.hidden = true;
        dom.remoteUpdateNotes.textContent = '';
        return;
      }
      dom.remoteUpdateNotes.hidden = false;
      if (window.RCMarkdown && typeof window.RCMarkdown.renderTo === 'function') {
        window.RCMarkdown.renderTo(dom.remoteUpdateNotes, text);
      } else {
        dom.remoteUpdateNotes.textContent = text;
      }
    }

    function ensureLatestReleaseForHost(hv, allowRemoteFetch) {
      var hostOs = resolveHostOs(hv);
      if (!hostOs) {
        remoteUpdateState.latestRelease = null;
        remoteUpdateState.releaseOs = '';
        syncRemoteUpdateUi();
        return;
      }
      if (getMatchedRelease(hv)) return;
      if (remoteUpdateState.latestRelease) {
        remoteUpdateState.latestRelease = null;
        remoteUpdateState.releaseOs = '';
      }
      if (!IS_TAURI || !Bridge) return;
      if (remoteUpdateReleaseLookupInFlight && remoteUpdateReleaseLookupOs === hostOs) return;

      var myGen = ++remoteUpdateReleaseLookupGen;
      remoteUpdateReleaseLookupInFlight = true;
      remoteUpdateReleaseLookupOs = hostOs;

      function applyRelease(candidate) {
        if (myGen !== remoteUpdateReleaseLookupGen) return false;
        var curHostOs = resolveHostOs(remoteUpdateState.hostVersion);
        if (curHostOs && curHostOs !== hostOs) return false;
        if (!candidate || !candidate.version) return false;
        remoteUpdateState.latestRelease = candidate;
        remoteUpdateState.releaseOs = hostOs;
        if (!remoteUpdateState.targetVersion) {
          remoteUpdateState.targetVersion = String(candidate.version);
        }
        var hvNow = remoteUpdateState.hostVersion;
        if (dom.remoteUpdateVerPill && hvNow && hvNow.version) {
          dom.remoteUpdateVerPill.textContent = 'v' + hvNow.version + ' → v' + candidate.version;
        }
        if (candidate.notes && String(candidate.notes).trim()) {
          setRemoteUpdateNotes(candidate.notes);
        }
        syncRemoteUpdateUi();
        return true;
      }

      var cachedPromise =
        typeof Bridge.getCachedRelease === 'function'
          ? (hostOs === 'macos'
              ? Bridge.getCachedRelease()
              : Bridge.getCachedRelease(hostOs)
            ).catch(function () {
              return null;
            })
          : Promise.resolve(null);

      cachedPromise
        .then(function (cached) {
          if (myGen !== remoteUpdateReleaseLookupGen) return;
          if (applyRelease(cached)) return;
          if (allowRemoteFetch !== false && typeof Bridge.checkForUpdates === 'function') {
            var checkReq =
              hostOs === 'macos'
                ? Bridge.checkForUpdates()
                : Bridge.checkForUpdates(hostOs);
            return checkReq
              .then(function (res) {
                if (res && res.release) {
                  applyRelease(res.release);
                }
              })
              .catch(function () {});
          }
        })
        .then(
          function () {
            if (myGen === remoteUpdateReleaseLookupGen) {
              remoteUpdateReleaseLookupInFlight = false;
              remoteUpdateReleaseLookupOs = '';
            }
          },
          function () {
            if (myGen === remoteUpdateReleaseLookupGen) {
              remoteUpdateReleaseLookupInFlight = false;
              remoteUpdateReleaseLookupOs = '';
            }
          }
        );
    }

    function refreshLatestReleaseForModal() {
      ensureLatestReleaseForHost(remoteUpdateState.hostVersion, true);
    }

    function openRemoteUpdateModal() {
      if (!dom.remoteUpdateModalBackdrop) return;
      var hv = remoteUpdateState.hostVersion;
      var rel = getMatchedRelease(hv);
      var targetVer = (rel && rel.version) || remoteUpdateState.targetVersion || '';
      if (
        !hv ||
        hv.isOwnerSession !== true ||
        !hv.updateCapable ||
        (!targetVer && !remoteUpdateState.inProgress)
      ) {
        return;
      }
      if (typeof ctx.fn.releaseActiveInputs === 'function') {
        ctx.fn.releaseActiveInputs(true);
      }
      ctx.fn.closePopover();
      if (dom.remoteUpdateVerPill) {
        dom.remoteUpdateVerPill.textContent = targetVer
          ? 'v' + hv.version + ' → v' + targetVer
          : 'v' + hv.version + ' → 最新版';
      }
      var hostOs = resolveHostOs(hv) || 'macos';
      if (dom.remoteUpdateArch) {
        dom.remoteUpdateArch.textContent = (hv.os || 'macos') + ' · ' + (hv.arch || '');
      }
      if (dom.remoteUpdateDesc) {
        if (hostOs === 'windows') {
          dom.remoteUpdateDesc.textContent = hv.serviceInstalled
            ? '升级期间被控端将下载并校验官方安装包，静默升级完成后会自动重启后台服务并无缝恢复当前远控连接。若被控端直连下载失败，将自动由本机中转推送安装包。'
            : '升级期间被控端将下载并校验官方安装包并静默安装（若非管理员运行，需先在被控端安装系统级后台服务）。';
        } else {
          dom.remoteUpdateDesc.textContent = hv.serviceInstalled
            ? '升级期间被控端将下载并校验官方签名包，安装完成后会自动重启后台服务并无缝恢复当前远控连接。若被控端直连下载失败，将自动由本机中转推送安装包。'
            : '升级期间被控端将下载并校验官方签名包，安装完成后会自动重启并尝试恢复连接（若应用目录无写权限，需先在被控端安装系统级后台服务）。';
        }
      }
      setRemoteUpdateNotes(rel && rel.notes);
      if (!rel) {
        refreshLatestReleaseForModal();
      }
      if (!remoteUpdateState.inProgress) {
        if (dom.remoteUpdateProgress) dom.remoteUpdateProgress.hidden = true;
        if (dom.remoteUpdateError) {
          if (remoteUpdateState.lastError) {
            dom.remoteUpdateError.hidden = false;
            dom.remoteUpdateError.textContent = remoteUpdateState.lastError;
          } else {
            dom.remoteUpdateError.hidden = true;
          }
        }
        if (dom.remoteUpdateConfirmBtn) {
          dom.remoteUpdateConfirmBtn.hidden = false;
          dom.remoteUpdateConfirmBtn.disabled = false;
          dom.remoteUpdateConfirmBtn.textContent = remoteUpdateState.lastError ? '重试升级' : '确认升级';
        }
        if (dom.remoteUpdateCancelBtn) {
          dom.remoteUpdateCancelBtn.hidden = false;
          dom.remoteUpdateCancelBtn.disabled = false;
          dom.remoteUpdateCancelBtn.textContent = remoteUpdateState.lastError ? '关闭' : '取消';
        }
      }
      dom.remoteUpdateModalBackdrop.hidden = false;
      if (typeof ctx.fn.syncShortcutTapSuspended === 'function') {
        ctx.fn.syncShortcutTapSuspended();
      }
    }

    function applyRemoteUpdateStatus(data) {
      if (!data || typeof data !== 'object') return;
      var st = String(data.stage || '');
      remoteUpdateState.stage = st;
      if (data.targetVersion) {
        remoteUpdateState.targetVersion = String(data.targetVersion);
      }
      var pct = Math.max(0, Math.min(100, Number(data.progressPct || 0)));

      if (dom.remoteUpdateProgress) dom.remoteUpdateProgress.hidden = false;
      if (dom.remoteUpdateBarFill) dom.remoteUpdateBarFill.style.width = pct + '%';
      if (dom.remoteUpdateStage) {
        dom.remoteUpdateStage.textContent = String(data.message || '正在升级被控端…');
      }
      if (dom.remoteUpdateBytes) {
        if (data.totalBytes && Number(data.totalBytes) > 0) {
          dom.remoteUpdateBytes.textContent =
            ns.formatUpdateBytes(data.downloadedBytes) +
            ' / ' +
            ns.formatUpdateBytes(data.totalBytes) +
            ' (' +
            pct +
            '%)';
        } else if (pct > 0) {
          dom.remoteUpdateBytes.textContent = pct + '%';
        } else {
          dom.remoteUpdateBytes.textContent = '';
        }
      }

      if (st === 'downloading' || st === 'relaying' || st === 'verifying') {
        remoteUpdateState.inProgress = true;
        remoteUpdateState.lastError = '';
        if (dom.remoteUpdateError) dom.remoteUpdateError.hidden = true;
        if (dom.remoteUpdateConfirmBtn) {
          dom.remoteUpdateConfirmBtn.hidden = false;
          dom.remoteUpdateConfirmBtn.disabled = true;
          dom.remoteUpdateConfirmBtn.textContent = st === 'relaying' ? '中转推送中…' : '升级中…';
        }
        if (dom.remoteUpdateCancelBtn) {
          dom.remoteUpdateCancelBtn.hidden = false;
          dom.remoteUpdateCancelBtn.disabled = cancelInFlight;
          dom.remoteUpdateCancelBtn.textContent = '取消升级';
        }
      } else if (st === 'installing') {
        cancelInFlight = false;
        remoteUpdateOpGen += 1;
        remoteUpdateState.inProgress = true;
        remoteUpdateState.lastError = '';
        if (dom.remoteUpdateError) dom.remoteUpdateError.hidden = true;
        if (dom.remoteUpdateConfirmBtn) {
          dom.remoteUpdateConfirmBtn.hidden = false;
          dom.remoteUpdateConfirmBtn.disabled = true;
          dom.remoteUpdateConfirmBtn.textContent = '安装中…';
        }
        if (dom.remoteUpdateCancelBtn) {
          dom.remoteUpdateCancelBtn.hidden = true;
          dom.remoteUpdateCancelBtn.disabled = true;
        }
      } else if (st === 'restarting') {
        cancelInFlight = false;
        remoteUpdateOpGen += 1;
        remoteUpdateState.inProgress = true;
        remoteUpdateState.lastError = '';
        if (dom.remoteUpdateError) dom.remoteUpdateError.hidden = true;
        if (dom.remoteUpdateConfirmBtn) {
          dom.remoteUpdateConfirmBtn.hidden = false;
          dom.remoteUpdateConfirmBtn.disabled = true;
          dom.remoteUpdateConfirmBtn.textContent = '等待重连…';
        }
        if (dom.remoteUpdateCancelBtn) {
          dom.remoteUpdateCancelBtn.hidden = false;
          dom.remoteUpdateCancelBtn.disabled = false;
          dom.remoteUpdateCancelBtn.textContent = '隐藏窗口';
        }
        toast('被控端已完成安装，正在重启并自动重连…');
      } else if (st === 'succeeded') {
        cancelInFlight = false;
        remoteUpdateOpGen += 1;
      } else if (st === 'failed') {
        cancelInFlight = false;
        remoteUpdateOpGen += 1;
        var errMsg = String(data.error || data.message || '被控端升级失败');
        remoteUpdateState.inProgress = false;
        remoteUpdateState.lastError = errMsg;
        if (dom.remoteUpdateError) {
          dom.remoteUpdateError.hidden = false;
          dom.remoteUpdateError.textContent = errMsg;
        }
        if (dom.remoteUpdateModalBackdrop && dom.remoteUpdateModalBackdrop.hidden) {
          toast('被控端升级失败：' + errMsg);
        }
        if (dom.remoteUpdateConfirmBtn) {
          dom.remoteUpdateConfirmBtn.hidden = false;
          dom.remoteUpdateConfirmBtn.disabled = false;
          dom.remoteUpdateConfirmBtn.textContent = '重试升级';
        }
        if (dom.remoteUpdateCancelBtn) {
          dom.remoteUpdateCancelBtn.hidden = false;
          dom.remoteUpdateCancelBtn.disabled = false;
          dom.remoteUpdateCancelBtn.textContent = '关闭';
        }
      }
      syncRemoteUpdateUi();
    }

    function schedulePostRestartVerifyFallback() {
      if (
        remoteUpdateState.inProgress &&
        remoteUpdateState.stage === 'restarting' &&
        !remoteUpdateState.hostVersion
      ) {
        cancelPostRestartVerifyTimer();
        postRestartVerifyTimer = window.setTimeout(function () {
          postRestartVerifyTimer = 0;
          if (
            remoteUpdateState.inProgress &&
            remoteUpdateState.stage === 'restarting' &&
            !remoteUpdateState.hostVersion
          ) {
            remoteUpdateState.inProgress = false;
            remoteUpdateState.stage = 'idle';
            remoteUpdateState.targetVersion = '';
            remoteUpdateState.lastError = '';
            if (dom.remoteUpdateModalBackdrop) dom.remoteUpdateModalBackdrop.hidden = true;
            syncRemoteUpdateUi();
          }
        }, 8000);
      }
      syncRemoteUpdateUi();
    }

    function handleHostVersionUpdate(data) {
      cancelPostRestartVerifyTimer();
      remoteUpdateState.hostVersion = data;
      if (remoteUpdateState.inProgress && remoteUpdateState.stage === 'restarting') {
        if (!data || data.isOwnerSession !== true) {
          remoteUpdateState.inProgress = false;
          remoteUpdateState.stage = 'idle';
          remoteUpdateState.targetVersion = '';
          remoteUpdateState.lastError = '';
          if (dom.remoteUpdateModalBackdrop) dom.remoteUpdateModalBackdrop.hidden = true;
          syncRemoteUpdateUi();
          return;
        }
        if (data.version) {
          var matchedRel = getMatchedRelease(data);
          var expectedTarget =
            remoteUpdateState.targetVersion ||
            (matchedRel && matchedRel.version) ||
            '';
          if (expectedTarget && !ns.isNewerSemver(expectedTarget, data.version)) {
            remoteUpdateState.inProgress = false;
            remoteUpdateState.stage = 'succeeded';
            remoteUpdateState.lastError = '';
            closeRemoteUpdateModal();
            toast('被控端已成功升级至 v' + data.version);
          } else if (expectedTarget) {
            var staleMsg =
              '被控端重连后仍为旧版本 v' +
              data.version +
              '（目标 v' +
              expectedTarget +
              '），升级未生效，可重试';
            applyRemoteUpdateStatus({
              stage: 'failed',
              progressPct: 0,
              message: staleMsg,
              error: staleMsg
            });
            return;
          } else {
            remoteUpdateState.inProgress = false;
            remoteUpdateState.stage = 'idle';
            remoteUpdateState.lastError = '';
            closeRemoteUpdateModal();
          }
        }
      }
      if (data && data.isOwnerSession === true && data.updateCapable === true) {
        ensureLatestReleaseForHost(data, true);
      }
      syncRemoteUpdateUi();
    }

    function resetRemoteUpdateState(keepIfSwitching) {
      remoteUpdateState.hostVersion = null;
      if (!keepIfSwitching) {
        cancelInFlight = false;
        remoteUpdateOpGen += 1;
        remoteUpdateReleaseLookupGen += 1;
        remoteUpdateReleaseLookupInFlight = false;
        remoteUpdateReleaseLookupOs = '';
        cancelPostRestartVerifyTimer();
        remoteUpdateState.inProgress = false;
        remoteUpdateState.stage = 'idle';
        remoteUpdateState.targetVersion = '';
        remoteUpdateState.lastError = '';
        if (dom.remoteUpdateModalBackdrop) dom.remoteUpdateModalBackdrop.hidden = true;
      }
      syncRemoteUpdateUi();
    }

    if (dom.btnRemoteUpdate) {
      dom.btnRemoteUpdate.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        openRemoteUpdateModal();
      });
    }
    if (dom.btnMenuRemoteUpdate) {
      dom.btnMenuRemoteUpdate.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        openRemoteUpdateModal();
      });
    }
    if (dom.remoteUpdateCloseBtn) {
      dom.remoteUpdateCloseBtn.addEventListener('click', closeRemoteUpdateModal);
    }
    function isCancellableStage(st) {
      return st === 'downloading' || st === 'relaying' || st === 'verifying';
    }

    if (dom.remoteUpdateCancelBtn) {
      dom.remoteUpdateCancelBtn.addEventListener('click', function () {
        if (
          remoteUpdateState.inProgress &&
          isCancellableStage(remoteUpdateState.stage) &&
          Bridge &&
          typeof Bridge.cancelRemoteUpdate === 'function'
        ) {
          if (cancelInFlight || dom.remoteUpdateCancelBtn.disabled) return;
          var opGen = remoteUpdateOpGen;
          cancelInFlight = true;
          dom.remoteUpdateCancelBtn.disabled = true;
          var isCancelStillApplicable = function () {
            return (
              opGen === remoteUpdateOpGen &&
              remoteUpdateState.inProgress &&
              isCancellableStage(remoteUpdateState.stage)
            );
          };
          var pending;
          try {
            pending = Promise.resolve(Bridge.cancelRemoteUpdate());
          } catch (syncErr) {
            pending = Promise.reject(syncErr);
          }
          pending
            .then(function () {
              if (opGen === remoteUpdateOpGen) cancelInFlight = false;
              if (!isCancelStillApplicable()) return;
              dom.remoteUpdateCancelBtn.disabled = false;
              remoteUpdateState.inProgress = false;
              remoteUpdateState.stage = 'idle';
              remoteUpdateState.lastError = '';
              if (dom.remoteUpdateError) dom.remoteUpdateError.hidden = true;
              syncRemoteUpdateUi();
              closeRemoteUpdateModal();
            })
            .catch(function (err) {
              if (opGen === remoteUpdateOpGen) cancelInFlight = false;
              if (!isCancelStillApplicable()) return;
              dom.remoteUpdateCancelBtn.disabled = false;
              var detail = '请重试';
              try {
                if (typeof err === 'string' && err) detail = err;
                else if (err && typeof err.message === 'string' && err.message) detail = err.message;
                else if (err != null) detail = String(err);
              } catch (_) {}
              var msg = '取消升级失败：' + detail;
              remoteUpdateState.lastError = msg;
              if (dom.remoteUpdateError) {
                dom.remoteUpdateError.textContent = msg;
                dom.remoteUpdateError.hidden = false;
              }
              syncRemoteUpdateUi();
            });
          return;
        }
        closeRemoteUpdateModal();
      });
    }
    if (dom.remoteUpdateConfirmBtn) {
      dom.remoteUpdateConfirmBtn.addEventListener('click', function () {
        var rel = getMatchedRelease(remoteUpdateState.hostVersion);
        var targetVer = (rel && rel.version) || remoteUpdateState.targetVersion || '';
        if (!Bridge || typeof Bridge.triggerRemoteUpdate !== 'function' || !targetVer) {
          return;
        }
        cancelInFlight = false;
        remoteUpdateOpGen += 1;
        remoteUpdateState.inProgress = true;
        remoteUpdateState.stage = 'downloading';
        remoteUpdateState.targetVersion = String(targetVer);
        remoteUpdateState.lastError = '';
        if (dom.remoteUpdateError) dom.remoteUpdateError.hidden = true;
        if (dom.remoteUpdateProgress) dom.remoteUpdateProgress.hidden = false;
        if (dom.remoteUpdateBarFill) dom.remoteUpdateBarFill.style.width = '0%';
        if (dom.remoteUpdateStage) dom.remoteUpdateStage.textContent = '正在下发升级指令至被控端…';
        if (dom.remoteUpdateBytes) dom.remoteUpdateBytes.textContent = '';
        dom.remoteUpdateConfirmBtn.hidden = false;
        dom.remoteUpdateConfirmBtn.disabled = true;
        dom.remoteUpdateConfirmBtn.textContent = '升级中…';
        if (dom.remoteUpdateCancelBtn) {
          dom.remoteUpdateCancelBtn.hidden = false;
          dom.remoteUpdateCancelBtn.disabled = false;
          dom.remoteUpdateCancelBtn.textContent = '取消升级';
        }
        syncRemoteUpdateUi();

        Bridge.triggerRemoteUpdate(targetVer).catch(function (err) {
          applyRemoteUpdateStatus({
            stage: 'failed',
            progressPct: 0,
            message: String(err || '触发远程更新失败'),
            error: String(err || '触发远程更新失败')
          });
        });
      });
    }

    ctx.fn.cancelPostRestartVerifyTimer = cancelPostRestartVerifyTimer;
    ctx.fn.syncRemoteUpdateUi = syncRemoteUpdateUi;
    ctx.fn.closeRemoteUpdateModal = closeRemoteUpdateModal;
    ctx.fn.setRemoteUpdateNotes = setRemoteUpdateNotes;
    ctx.fn.ensureLatestReleaseForHost = ensureLatestReleaseForHost;
    ctx.fn.refreshLatestReleaseForModal = refreshLatestReleaseForModal;
    ctx.fn.openRemoteUpdateModal = openRemoteUpdateModal;
    ctx.fn.applyRemoteUpdateStatus = applyRemoteUpdateStatus;
    ctx.fn.schedulePostRestartVerifyFallback = schedulePostRestartVerifyFallback;
    ctx.fn.handleHostVersionUpdate = handleHostVersionUpdate;
    ctx.fn.resetRemoteUpdateState = resetRemoteUpdateState;
  }

  ns.initRemoteUpdate = initRemoteUpdate;
})();
