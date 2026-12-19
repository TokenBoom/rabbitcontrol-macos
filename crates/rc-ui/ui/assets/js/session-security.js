/* session-security.js —— S2 安全状态气泡、防窥隐私幕布/弹窗、被控端静音、声音、锁屏与 mTLS */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  function initSecurity(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var privacyState = state.privacyState;
    var hostAudioState = state.hostAudioState;
    if (!state.desktopUnlockState) {
      state.desktopUnlockState = {
        submitting: false,
        autoInFlight: false,
        autoMessage: '',
        error: '',
        cooldownUntil: 0,
        cooldownTimer: null,
        hasSavedPassword: false,
        savedPrivacyMode: 'off',
        privacyDefaultInit: false,
        enablePrivacyAfter: false,
        remember: false,
        configSeq: 0,
        submitSeq: 0,
      };
    }
    var unlockSt = state.desktopUnlockState;
    var unlockPwVisible = false;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var toast = ns.toast;

    /* 「需关注」判定：仅当 防窥模式=关闭 且 自动锁屏=关 时才显示 */
    function syncSecurityState() {
      if (!dom.secPrivacy || !dom.secMute || !dom.secLock) return;
      var privacyOff = dom.secPrivacy.value === 'off';
      var lockOn = Boolean(dom.secLock.checked);
      var hostMutedOn = Boolean(dom.secMute.checked);

      if (dom.warningPill) dom.warningPill.hidden = !(privacyOff && !lockOn);
      if (typeof syncDesktopUnlockUi === 'function') syncDesktopUnlockUi();

      if (dom.secPrivacyDesc) {
        if (dom.secPrivacy.value === 'privacy') {
          dom.secPrivacyDesc.textContent = '被控端屏幕已防护，遮挡屏幕内容';
        } else if (dom.secPrivacy.value === 'black') {
          dom.secPrivacyDesc.textContent = '被控端已黑屏，防止周围窥视';
        } else {
          dom.secPrivacyDesc.textContent = '被控端屏幕内容当前可见';
        }
      }

      if (dom.secMuteValue) dom.secMuteValue.textContent = hostMutedOn ? '已静音' : '已外放';
      if (dom.secLockValue) dom.secLockValue.textContent = lockOn ? '已开启' : '未开启';

      if (dom.soundPlayBtn) {
        var playAudio = !state.remoteAudioMuted;
        dom.soundPlayBtn.setAttribute('aria-checked', playAudio ? 'true' : 'false');
        var sc = dom.soundPlayBtn.querySelector('.sn-check');
        if (sc) sc.hidden = !playAudio;
      }
      if (dom.autoLockExitBtn) {
        dom.autoLockExitBtn.setAttribute('aria-checked', lockOn ? 'true' : 'false');
        var lc = dom.autoLockExitBtn.querySelector('.sn-check');
        if (lc) lc.hidden = !lockOn;
      }
      if (dom.hostMuteBtn) {
        dom.hostMuteBtn.setAttribute('aria-checked', hostMutedOn ? 'true' : 'false');
        var hmc = dom.hostMuteBtn.querySelector('.sn-check');
        if (hmc) hmc.hidden = !hostMutedOn;
      }
      if (dom.hostRestoreAudioBtn) {
        var restoreOn = Boolean(hostAudioState.restoreOnExit);
        dom.hostRestoreAudioBtn.setAttribute('aria-checked', restoreOn ? 'true' : 'false');
        var hrc = dom.hostRestoreAudioBtn.querySelector('.sn-check');
        if (hrc) hrc.hidden = !restoreOn;
      }
      if (dom.privacyModeValEl) {
        dom.privacyModeValEl.textContent =
          dom.secPrivacy.value === 'privacy'
            ? '隐私屏保'
            : dom.secPrivacy.value === 'black'
              ? '黑屏防窥'
              : '不启用';
      }
      if (dom.privacyModeMenuEl) {
        Array.prototype.forEach.call(
          dom.privacyModeMenuEl.querySelectorAll('[data-privacy-opt]'),
          function (btn) {
            var checked = btn.getAttribute('data-privacy-opt') === dom.secPrivacy.value;
            btn.setAttribute('aria-checked', checked ? 'true' : 'false');
            var ck = btn.querySelector('.sn-check');
            if (ck) ck.hidden = !checked;
          }
        );
      }
    }

    function syncPrivacyAndHostAudioUi() {
      if (dom.secPrivacy) {
        dom.secPrivacy.value =
          privacyState.mode === 'privacy' || privacyState.mode === 'black'
            ? privacyState.mode
            : 'off';
      }
      if (dom.secMute) {
        dom.secMute.checked = Boolean(hostAudioState.muted);
      }
      syncSecurityState();
    }

    function applyPrivacyMode(mode, preset, customDataUrl, persist, showToast, rollbackOverride) {
      var prevMode =
        rollbackOverride && typeof rollbackOverride.mode === 'string'
          ? rollbackOverride.mode
          : privacyState.mode;
      var prevPreset =
        rollbackOverride && typeof rollbackOverride.preset === 'string'
          ? rollbackOverride.preset
          : privacyState.preset;
      var prevCustom =
        rollbackOverride && typeof rollbackOverride.customDataUrl === 'string'
          ? rollbackOverride.customDataUrl
          : privacyState.customDataUrl;
      var normMode = mode === 'privacy' || mode === 'black' ? mode : 'off';
      var effPreset = ns.normalizePrivacyPreset(preset || privacyState.preset || 'preset-1');
      privacyState.mode = normMode;
      privacyState.preset = effPreset;
      if (customDataUrl) privacyState.customDataUrl = customDataUrl;
      syncPrivacyAndHostAudioUi();

      if (IS_TAURI && typeof Bridge.setSessionPrivacyMode === 'function') {
        Bridge.setSessionPrivacyMode(
          normMode,
          effPreset,
          effPreset === 'custom' ? privacyState.customDataUrl || null : null,
          persist !== false
        )
          .then(function () {
            if (persist !== false && state.desktopUnlockState) {
              state.desktopUnlockState.savedPrivacyMode = normMode;
              if (typeof syncDesktopUnlockUi === 'function') syncDesktopUnlockUi();
            }
            if (showToast) {
              toast(
                normMode === 'privacy'
                  ? '已开启被控端隐私屏保'
                  : normMode === 'black'
                    ? '已开启被控端黑屏防窥'
                    : '已关闭被控端防窥模式'
              );
            }
          })
          .catch(function (err) {
            privacyState.mode = prevMode;
            privacyState.preset = prevPreset;
            privacyState.customDataUrl = prevCustom;
            syncPrivacyAndHostAudioUi();
            toast('设置防窥模式失败：' + String(err || '未知错误'));
          });
      } else if (showToast) {
        toast(
          normMode === 'privacy'
            ? '已开启被控端隐私屏保'
            : normMode === 'black'
              ? '已开启被控端黑屏防窥'
              : '已关闭被控端防窥模式'
        );
      }
    }

    function applyHostSystemMute(
      muted,
      restoreOnExit,
      persist,
      showToast,
      customSuccessToast,
      rollbackOverride
    ) {
      var prevMuted =
        rollbackOverride && typeof rollbackOverride.muted === 'boolean'
          ? rollbackOverride.muted
          : hostAudioState.muted;
      var prevRestore =
        rollbackOverride && typeof rollbackOverride.restoreOnExit === 'boolean'
          ? rollbackOverride.restoreOnExit
          : hostAudioState.restoreOnExit;
      hostAudioState.muted = Boolean(muted);
      if (typeof restoreOnExit === 'boolean') {
        hostAudioState.restoreOnExit = restoreOnExit;
      }
      syncPrivacyAndHostAudioUi();
      if (IS_TAURI && typeof Bridge.setSessionHostMute === 'function') {
        Bridge.setSessionHostMute(
          hostAudioState.muted,
          hostAudioState.restoreOnExit,
          persist !== false
        )
          .then(function () {
            if (customSuccessToast) {
              toast(customSuccessToast);
            } else if (showToast) {
              toast(hostAudioState.muted ? '已开启被控端静音运行' : '已恢复被控端本机外放');
            }
          })
          .catch(function (err) {
            hostAudioState.muted = prevMuted;
            hostAudioState.restoreOnExit = prevRestore;
            syncPrivacyAndHostAudioUi();
            toast('设置被控端静音失败：' + String(err || '未知错误'));
          });
      } else if (customSuccessToast) {
        toast(customSuccessToast);
      } else if (showToast) {
        toast(hostAudioState.muted ? '已开启被控端静音运行' : '已恢复被控端本机外放');
      }
    }

    function syncPrivacyModalUi() {
      if (!dom.privacyModalBackdrop) return;
      var sel = privacyState.draftPreset || privacyState.preset || 'preset-1';
      var customUrl = privacyState.draftCustomDataUrl || privacyState.customDataUrl || '';
      if (dom.privacyCustomCard) {
        dom.privacyCustomCard.classList.toggle('is-selected', sel === 'custom' && Boolean(customUrl));
      }
      if (dom.privacyCustomImg && dom.privacyCustomEmpty && dom.privacyLastUsedBadge) {
        if (customUrl) {
          dom.privacyCustomImg.src = customUrl;
          dom.privacyCustomImg.hidden = false;
          dom.privacyCustomEmpty.hidden = true;
          dom.privacyLastUsedBadge.hidden = false;
        } else {
          dom.privacyCustomImg.hidden = true;
          dom.privacyCustomEmpty.hidden = false;
          dom.privacyLastUsedBadge.hidden = true;
        }
      }
      if (dom.privacyPresetsGrid) {
        Array.prototype.forEach.call(
          dom.privacyPresetsGrid.querySelectorAll('.sn-privacy-tile'),
          function (tile) {
            tile.classList.toggle('is-selected', tile.getAttribute('data-preset') === sel);
          }
        );
      }
    }

    function openPrivacyModal() {
      if (typeof ctx.fn.releaseActiveInputs === 'function') {
        ctx.fn.releaseActiveInputs(true);
      }
      ctx.fn.closePopover();
      privacyState.draftPreset = privacyState.preset || 'preset-1';
      privacyState.draftCustomDataUrl = privacyState.customDataUrl || '';
      syncPrivacyModalUi();
      if (dom.privacyModalBackdrop) dom.privacyModalBackdrop.hidden = false;
      if (typeof ctx.fn.syncShortcutTapSuspended === 'function') {
        ctx.fn.syncShortcutTapSuspended();
      }
    }

    function closePrivacyModal() {
      if (dom.privacyModalBackdrop) dom.privacyModalBackdrop.hidden = true;
      if (typeof ctx.fn.syncShortcutTapSuspended === 'function') {
        ctx.fn.syncShortcutTapSuspended();
      }
    }

    function openPrivacyPreview() {
      if (!dom.privacyPreviewOverlay || !dom.privacyPreviewSurface) return;
      if (typeof ctx.fn.releaseActiveInputs === 'function') {
        ctx.fn.releaseActiveInputs(true);
      }
      var sel = ns.normalizePrivacyPreset(privacyState.draftPreset || 'preset-1');
      var customUrl = privacyState.draftCustomDataUrl || privacyState.customDataUrl || '';
      dom.privacyPreviewSurface.className = 'sn-privacy-preview-card';
      if (sel === 'custom' && customUrl) {
        if (dom.privacyPreviewImg) {
          dom.privacyPreviewImg.src = customUrl;
          dom.privacyPreviewImg.hidden = false;
        }
        if (dom.privacyPreviewCaption) dom.privacyPreviewCaption.hidden = true;
      } else {
        if (dom.privacyPreviewImg) dom.privacyPreviewImg.hidden = true;
        var artIdx = sel.replace('preset-', '');
        dom.privacyPreviewSurface.classList.add('sn-privacy-art--' + (artIdx || '1'));
        if (dom.privacyPreviewCaption) {
          dom.privacyPreviewCaption.hidden = false;
          var h3 = dom.privacyPreviewCaption.querySelector('h3');
          if (h3) h3.textContent = ns.PRESET_LABELS[sel] || '远程隐私保护中';
        }
      }
      dom.privacyPreviewOverlay.hidden = false;
      if (typeof ctx.fn.syncShortcutTapSuspended === 'function') {
        ctx.fn.syncShortcutTapSuspended();
      }
    }

    function closePrivacyPreview() {
      if (dom.privacyPreviewOverlay) dom.privacyPreviewOverlay.hidden = true;
      if (typeof ctx.fn.syncShortcutTapSuspended === 'function') {
        ctx.fn.syncShortcutTapSuspended();
      }
    }

    function compressImageFileToDataUrl(file, cb) {
      var reader = new FileReader();
      reader.onload = function () {
        var img = new Image();
        img.onload = function () {
          var maxW = 1280;
          var maxH = 720;
          var scale = Math.min(1, maxW / Math.max(1, img.width), maxH / Math.max(1, img.height));
          var w = Math.max(2, Math.round(img.width * scale));
          var h = Math.max(2, Math.round(img.height * scale));
          var canvas = document.createElement('canvas');
          canvas.width = w;
          canvas.height = h;
          var ctx2d = canvas.getContext('2d');
          ctx2d.drawImage(img, 0, 0, w, h);
          var quality = 0.78;
          var out = canvas.toDataURL('image/jpeg', quality);
          /* 控制端显示控制单帧上限 256 KiB：压缩 base64 至 <= 220 KiB 确保可靠送达。 */
          while (out.length > 220000 && quality > 0.25) {
            quality -= 0.1;
            out = canvas.toDataURL('image/jpeg', quality);
          }
          cb(null, out);
        };
        img.onerror = function () {
          cb('无法解析所选图片文件');
        };
        img.src = String(reader.result || '');
      };
      reader.onerror = function () {
        cb('读取图片文件失败');
      };
      reader.readAsDataURL(file);
    }

    function applyLockOnExit(enabled, persist, showToast) {
      var prevChecked = dom.secLock ? Boolean(dom.secLock.checked) : false;
      var on = Boolean(enabled);
      if (dom.secLock) dom.secLock.checked = on;
      syncSecurityState();
      if (persist && IS_TAURI && typeof Bridge.saveStreamPrefs === 'function') {
        Bridge.saveStreamPrefs({ lockOnExit: on })
          .then(function () {
            if (showToast) {
              toast(on ? '已开启远程结束后被控端自动锁屏' : '已关闭远程结束后被控端自动锁屏');
            }
          })
          .catch(function (err) {
            if (dom.secLock) dom.secLock.checked = prevChecked;
            syncSecurityState();
            toast('保存自动锁屏设置失败：' + String(err || '未知错误'));
          });
      } else if (showToast) {
        toast(on ? '已开启远程结束后被控端自动锁屏' : '已关闭远程结束后被控端自动锁屏');
      }
    }

    function lockRemoteScreenNow() {
      if (state.watchMode) {
        toast('观看模式下无法锁定被控端');
        return false;
      }
      if (!IS_TAURI || !state.realSessionActive) {
        toast('锁屏指令将在远控连接后生效');
        return false;
      }
      Bridge.sessionCommand({ type: 'lock_remote_screen' })
        .then(function () {
          toast('已发送锁屏指令至被控端');
        })
        .catch(function (err) {
          toast('发送锁屏指令失败：' + String(err || '未知错误'));
        });
      return true;
    }

    function applyRemoteAudioMuted(muted, showToast) {
      var prevMuted = state.remoteAudioMuted;
      var nextMuted = Boolean(muted);
      state.remoteAudioMuted = nextMuted;
      syncSecurityState();
      if (IS_TAURI && typeof Bridge.sessionCommand === 'function') {
        Bridge.sessionCommand({
          type: 'set_audio_muted',
          muted: nextMuted
        })
          .then(function () {
            if (showToast) {
              toast(nextMuted ? '已暂停播放远端声音' : '已恢复播放远端声音');
            }
          })
          .catch(function (err) {
            state.remoteAudioMuted = prevMuted;
            syncSecurityState();
            toast('切换远端声音失败：' + String(err || '未知错误'));
          });
      } else if (showToast) {
        toast(nextMuted ? '已暂停播放远端声音' : '已恢复播放远端声音');
      }
    }

    /* ── 事件绑定 ──────────────────────────────────────────────── */
    if (dom.secPrivacy && dom.secMute && dom.secLock) {
      dom.secPrivacy.addEventListener('change', function () {
        applyPrivacyMode(dom.secPrivacy.value, privacyState.preset, null, true, true);
      });
      dom.secMute.addEventListener('change', function () {
        applyHostSystemMute(Boolean(dom.secMute.checked), hostAudioState.restoreOnExit, true, true);
      });
      dom.secLock.addEventListener('change', function () {
        applyLockOnExit(Boolean(dom.secLock.checked), true, IS_TAURI);
      });
      syncPrivacyAndHostAudioUi();
    }

    if (dom.hostMuteBtn) {
      dom.hostMuteBtn.addEventListener('click', function (e) {
        e.preventDefault();
        applyHostSystemMute(!hostAudioState.muted, hostAudioState.restoreOnExit, true, true);
        ctx.fn.closePopover();
      });
    }
    if (dom.hostRestoreAudioBtn) {
      dom.hostRestoreAudioBtn.addEventListener('click', function (e) {
        e.preventDefault();
        var nextRestore = !hostAudioState.restoreOnExit;
        applyHostSystemMute(
          hostAudioState.muted,
          nextRestore,
          true,
          false,
          nextRestore ? '已开启：远程结束后恢复被控端声音设置' : '已关闭：远程结束后不再恢复声音设置'
        );
        ctx.fn.closePopover();
      });
    }
    if (dom.privacyModeMenuItem && dom.privacyModeMenuEl) {
      var openPrivSub = function () {
        ctx.fn.cancelNestedClose();
        ctx.fn.openNestedMenu(dom.privacyModeMenuItem, dom.privacyModeMenuEl);
      };
      dom.privacyModeMenuItem.addEventListener('pointerenter', openPrivSub);
      dom.privacyModeMenuItem.addEventListener('focus', openPrivSub);
      dom.privacyModeMenuItem.addEventListener('click', function (e) {
        e.preventDefault();
        openPrivSub();
      });
      dom.privacyModeMenuEl.addEventListener('pointerenter', function () {
        ctx.fn.cancelNestedClose();
      });
      Array.prototype.forEach.call(
        dom.privacyModeMenuEl.querySelectorAll('[data-privacy-opt]'),
        function (btn) {
          btn.addEventListener('click', function (e) {
            e.preventDefault();
            var modeVal = btn.getAttribute('data-privacy-opt') || 'off';
            applyPrivacyMode(modeVal, privacyState.preset, null, true, true);
            ctx.fn.closePopover();
          });
        }
      );
    }
    if (dom.openPrivacyModalBtn) {
      dom.openPrivacyModalBtn.addEventListener('click', function (e) {
        e.preventDefault();
        openPrivacyModal();
      });
    }
    if (dom.privacyModalCloseBtn) dom.privacyModalCloseBtn.addEventListener('click', closePrivacyModal);
    if (dom.privacyCancelBtn) dom.privacyCancelBtn.addEventListener('click', closePrivacyModal);
    if (dom.privacyModalBackdrop) {
      dom.privacyModalBackdrop.addEventListener('click', function (e) {
        if (e.target === dom.privacyModalBackdrop) closePrivacyModal();
      });
    }
    if (dom.privacyUploadBtn && dom.privacyFileInput) {
      dom.privacyUploadBtn.addEventListener('click', function () {
        dom.privacyFileInput.value = '';
        dom.privacyFileInput.click();
      });
      dom.privacyFileInput.addEventListener('change', function () {
        var file = dom.privacyFileInput.files && dom.privacyFileInput.files[0];
        if (!file) return;
        compressImageFileToDataUrl(file, function (err, dataUrl) {
          if (err || !dataUrl) {
            toast(err || '处理图片失败');
            return;
          }
          privacyState.draftCustomDataUrl = dataUrl;
          privacyState.draftPreset = 'custom';
          syncPrivacyModalUi();
          if (IS_TAURI && typeof Bridge.savePrivacyCustomImage === 'function') {
            Bridge.savePrivacyCustomImage(dataUrl)
              .then(function (savedUrl) {
                if (savedUrl) {
                  privacyState.customDataUrl = savedUrl;
                  privacyState.draftCustomDataUrl = savedUrl;
                }
                syncPrivacyModalUi();
                toast('自定义屏保图片已保存');
              })
              .catch(function (saveErr) {
                toast('保存自定义图片失败：' + String(saveErr || '未知错误'));
              });
          }
        });
      });
    }
    if (dom.privacyCustomCard) {
      dom.privacyCustomCard.addEventListener('click', function () {
        if (privacyState.draftCustomDataUrl || privacyState.customDataUrl) {
          privacyState.draftPreset = 'custom';
          syncPrivacyModalUi();
        } else if (dom.privacyFileInput) {
          dom.privacyFileInput.value = '';
          dom.privacyFileInput.click();
        }
      });
    }
    if (dom.privacyPresetsGrid) {
      Array.prototype.forEach.call(
        dom.privacyPresetsGrid.querySelectorAll('.sn-privacy-tile'),
        function (tile) {
          tile.addEventListener('click', function () {
            privacyState.draftPreset = tile.getAttribute('data-preset') || 'preset-1';
            syncPrivacyModalUi();
          });
        }
      );
    }
    if (dom.privacyPreviewBtn) dom.privacyPreviewBtn.addEventListener('click', openPrivacyPreview);
    if (dom.privacyPreviewCloseBtn) {
      dom.privacyPreviewCloseBtn.addEventListener('click', closePrivacyPreview);
    }
    if (dom.privacyPreviewOverlay) {
      dom.privacyPreviewOverlay.addEventListener('click', function (e) {
        if (e.target === dom.privacyPreviewOverlay) closePrivacyPreview();
      });
    }
    if (dom.privacyConfirmBtn) {
      dom.privacyConfirmBtn.addEventListener('click', function () {
        var sel = privacyState.draftPreset || 'preset-1';
        var customUrl = privacyState.draftCustomDataUrl || privacyState.customDataUrl || '';
        if (sel === 'custom' && !customUrl) {
          toast('请先选择自定义屏保图片，或选择一个内置预设');
          return;
        }
        closePrivacyModal();
        applyPrivacyMode('privacy', sel, sel === 'custom' ? customUrl : null, true, true);
      });
    }
    if (dom.securitySubEl) {
      Array.prototype.forEach.call(
        dom.securitySubEl.querySelectorAll('.sn-submenu__item, .sn-submenu__row'),
        function (mi) {
          if (mi !== dom.privacyModeMenuItem) {
            mi.addEventListener('pointerenter', function () {
              ctx.fn.scheduleNestedClose();
            });
          }
        }
      );
    }

    if (dom.soundPlayBtn) {
      dom.soundPlayBtn.addEventListener('click', function (e) {
        e.preventDefault();
        var nextPlay = dom.soundPlayBtn.getAttribute('aria-checked') !== 'true';
        applyRemoteAudioMuted(!nextPlay, true);
        ctx.fn.closePopover();
      });
    }

    if (dom.watchOnlyMenuBtn) {
      dom.watchOnlyMenuBtn.addEventListener('click', function (e) {
        e.preventDefault();
        var nextWatch = !state.watchMode;
        if (IS_TAURI && typeof Bridge.setSessionWatchOnly === 'function') {
          var preRelease =
            nextWatch && typeof ctx.fn.releaseActiveInputs === 'function'
              ? Promise.resolve(ctx.fn.releaseActiveInputs(true)).catch(function () {})
              : Promise.resolve();
          preRelease
            .then(function () {
              return Bridge.setSessionWatchOnly(nextWatch);
            })
            .then(function () {
              ctx.fn.setWatchMode(nextWatch);
              toast(nextWatch ? '已开启观看模式（禁止操作）' : '已恢复远程操作控制');
            })
            .catch(function (err) {
              toast('切换观看模式失败：' + String(err || '未知错误'));
            });
        } else {
          ctx.fn.setWatchMode(nextWatch);
          toast(nextWatch ? '已开启观看模式（预览）' : '已恢复远程操作控制（预览）');
        }
        ctx.fn.closePopover();
      });
    }

    if (dom.lockNowBtn) {
      dom.lockNowBtn.addEventListener('click', function (e) {
        e.preventDefault();
        ctx.fn.closePopover();
        lockRemoteScreenNow();
      });
    }

    if (dom.autoLockExitBtn && dom.secLock) {
      dom.autoLockExitBtn.addEventListener('click', function (e) {
        e.preventDefault();
        applyLockOnExit(!Boolean(dom.secLock.checked), true, true);
        ctx.fn.closePopover();
      });
    }

    /* ── S2 安全盾：本人自控锁屏远程密码解锁 + 顶部非遮挡快捷提示条 ── */

    function clearUnlockCooldownTimer() {
      if (unlockSt.cooldownTimer !== null) {
        window.clearInterval(unlockSt.cooldownTimer);
        unlockSt.cooldownTimer = null;
      }
    }

    function remainingUnlockCooldownSecs() {
      var rem = Math.ceil((unlockSt.cooldownUntil - Date.now()) / 1000);
      return rem > 0 ? rem : 0;
    }

    function startUnlockCooldown(secs) {
      clearUnlockCooldownTimer();
      var s = Number(secs || 0);
      if (!Number.isFinite(s) || s <= 0) {
        unlockSt.cooldownUntil = 0;
        return;
      }
      unlockSt.cooldownUntil = Date.now() + s * 1000;
      unlockSt.cooldownTimer = window.setInterval(function () {
        if (remainingUnlockCooldownSecs() <= 0) {
          clearUnlockCooldownTimer();
          unlockSt.cooldownUntil = 0;
        }
        syncDesktopUnlockUi();
      }, 500);
    }

    function canShowDesktopUnlock() {
      return Boolean(
        state.realSessionActive &&
          state.sessionLifecycleState === 'active' &&
          !state.watchMode &&
          state.hostScreenLocked &&
          !state.hostLoginWindow &&
          state.supportsDesktopUnlock
      );
    }

    function syncUnlockEyeIcon() {
      if (!dom.secUnlockPassword || !dom.secUnlockEye) return;
      dom.secUnlockPassword.type = unlockPwVisible ? 'text' : 'password';
      var useEl = dom.secUnlockEye.querySelector('use');
      var href = unlockPwVisible ? '#i-eye' : '#i-eye-off';
      if (useEl) {
        useEl.setAttribute('href', href);
        useEl.setAttributeNS('http://www.w3.org/1999/xlink', 'xlink:href', href);
      }
      var label = unlockPwVisible ? '隐藏密码' : '显示密码';
      dom.secUnlockEye.setAttribute('aria-pressed', unlockPwVisible ? 'true' : 'false');
      dom.secUnlockEye.setAttribute('aria-label', label);
      dom.secUnlockEye.title = label;
    }

    function clearDesktopUnlockInput() {
      if (dom.secUnlockPassword) {
        if (document.activeElement === dom.secUnlockPassword) {
          dom.secUnlockPassword.blur();
        }
        dom.secUnlockPassword.value = '';
      }
      unlockPwVisible = false;
      syncUnlockEyeIcon();
    }

    function resolveUnlockPrivacyMode() {
      if (
        privacyState.mode === 'black' ||
        (privacyState.mode === 'off' && unlockSt.savedPrivacyMode === 'black')
      ) {
        return 'black';
      }
      return 'privacy';
    }

    function loadDesktopUnlockConfig() {
      if (!IS_TAURI || !Bridge || typeof Bridge.windowModeGetSecurityConfig !== 'function') {
        return;
      }
      unlockSt.configSeq += 1;
      var seq = unlockSt.configSeq;
      Bridge.windowModeGetSecurityConfig()
        .then(function (cfg) {
          if (seq !== unlockSt.configSeq || !cfg || typeof cfg !== 'object') return;
          unlockSt.hasSavedPassword = Boolean(cfg.hasSavedPassword);
          var savedMode =
            cfg.savedPrivacyMode === 'black' || cfg.savedPrivacyMode === 'privacy'
              ? cfg.savedPrivacyMode
              : 'off';
          unlockSt.savedPrivacyMode = savedMode;
          if (!unlockSt.privacyDefaultInit) {
            unlockSt.privacyDefaultInit = true;
            unlockSt.enablePrivacyAfter = savedMode !== 'off';
          }
          syncDesktopUnlockUi();
        })
        .catch(function () {});
    }

    function syncDesktopUnlockUi() {
      var eligible = canShowDesktopUnlock();
      var secPopOpen = Boolean(state.openPopover && state.openPopover.el === dom.securityEl);
      var coolSecs = remainingUnlockCooldownSecs();

      if (dom.stageLockBanner) {
        var autoBusy = Boolean(unlockSt.autoInFlight);
        var showBanner = Boolean(
          (autoBusy && state.realSessionActive && !state.watchMode) ||
            (eligible &&
              !state.hostCaptureSuspended &&
              !state.hostNoDisplayOutput &&
              !state.hostLockBannerDismissed &&
              !secPopOpen)
        );
        dom.stageLockBanner.hidden = !showBanner;
        if (dom.stageLockBannerText) {
          dom.stageLockBannerText.textContent = autoBusy
            ? (unlockSt.autoMessage || '检测到锁屏，正在自动解锁…')
            : state.hostLockUsername
              ? '被控端已锁屏（' + state.hostLockUsername + '）'
              : '被控端已锁屏';
        }
        if (dom.btnStageLockUnlock) dom.btnStageLockUnlock.hidden = autoBusy;
        if (dom.btnStageLockCancelAuto) dom.btnStageLockCancelAuto.hidden = !autoBusy;
        if (dom.btnStageLockDismiss) dom.btnStageLockDismiss.hidden = autoBusy;
      }

      if (!dom.secUnlockPanel) return;
      dom.secUnlockPanel.hidden = !eligible;
      if (!eligible) return;

      var busy = Boolean(unlockSt.submitting || unlockSt.autoInFlight);
      if (dom.secUnlockDesc) {
        dom.secUnlockDesc.textContent = state.hostLockUsername
          ? '系统账号：' + state.hostLockUsername + ' · 本人自控输入系统密码解锁'
          : '仅限本人账号自控，输入系统密码解锁桌面';
      }
      if (dom.secUnlockPassword) {
        dom.secUnlockPassword.disabled = busy;
      }
      if (dom.secUnlockEye) {
        dom.secUnlockEye.disabled = busy;
      }
      if (dom.secUnlockPrivacyChk) {
        dom.secUnlockPrivacyChk.checked = Boolean(unlockSt.enablePrivacyAfter);
        dom.secUnlockPrivacyChk.disabled = busy;
      }
      if (dom.secUnlockPrivacyText) {
        dom.secUnlockPrivacyText.textContent =
          resolveUnlockPrivacyMode() === 'black'
            ? '解锁后立即开启黑屏防窥'
            : '解锁后立即开启隐私屏保';
      }
      if (dom.secUnlockRememberChk) {
        dom.secUnlockRememberChk.checked = Boolean(unlockSt.remember);
        dom.secUnlockRememberChk.disabled = busy;
      }
      if (dom.secUnlockErr) {
        dom.secUnlockErr.hidden = !unlockSt.error;
        dom.secUnlockErr.textContent = unlockSt.error || '';
      }
      if (dom.secUnlockSubmit) {
        dom.secUnlockSubmit.disabled = Boolean(busy || coolSecs > 0);
        dom.secUnlockSubmit.textContent = busy
          ? '正在解锁…'
          : coolSecs > 0
            ? '请等待 ' + coolSecs + ' 秒'
            : '解锁桌面';
      }
      if (dom.secUnlockSaved) {
        dom.secUnlockSaved.hidden = !unlockSt.hasSavedPassword;
        dom.secUnlockSaved.disabled = Boolean(busy || coolSecs > 0);
      }
    }

    function resetDesktopUnlockState(preserveHostScreenState) {
      clearUnlockCooldownTimer();
      unlockSt.submitting = false;
      unlockSt.autoInFlight = false;
      unlockSt.autoMessage = '';
      unlockSt.error = '';
      unlockSt.cooldownUntil = 0;
      unlockSt.remember = false;
      unlockSt.savedPrivacyMode = 'off';
      unlockSt.privacyDefaultInit = false;
      unlockSt.enablePrivacyAfter = false;
      unlockSt.hasSavedPassword = false;
      unlockSt.configSeq += 1;
      unlockSt.submitSeq += 1;
      clearDesktopUnlockInput();
      if (!preserveHostScreenState) {
        state.hostScreenLocked = false;
        state.hostCaptureSuspended = false;
        state.hostNoDisplayOutput = false;
        state.hostNoDisplayHint = '';
        state.hostLoginWindow = false;
        state.hostLockUsername = '';
        state.supportsDesktopUnlock = false;
        state.hostLockBannerDismissed = false;
        state.hostScreenStateReceivedWhilePending = false;
      } else if (state.hostScreenLocked && !state.hostLoginWindow && state.supportsDesktopUnlock) {
        loadDesktopUnlockConfig();
      }
      syncDesktopUnlockUi();
    }

    function handleHostScreenStateUpdate(data) {
      var wasLocked = Boolean(state.hostScreenLocked || state.hostLoginWindow);
      var wasUnlockEligible = Boolean(
        state.hostScreenLocked && !state.hostLoginWindow && state.supportsDesktopUnlock
      );
      state.hostScreenLocked = Boolean(data.locked);
      state.hostCaptureSuspended = Boolean(data.capture_suspended);
      state.hostNoDisplayOutput = Boolean(data.no_display_output);
      state.hostNoDisplayHint =
        typeof data.no_display_hint === 'string' ? data.no_display_hint.trim() : '';
      state.hostLoginWindow = Boolean(data.login_window);
      state.hostLockUsername = typeof data.username === 'string' ? data.username : '';
      state.supportsDesktopUnlock = Boolean(data.supports_desktop_unlock);
      if (state.sessionLifecycleState !== 'active') {
        state.hostScreenStateReceivedWhilePending = true;
      }
      var nowLocked = Boolean(state.hostScreenLocked || state.hostLoginWindow);
      var nowUnlockEligible = Boolean(
        state.hostScreenLocked && !state.hostLoginWindow && state.supportsDesktopUnlock
      );
      if ((!wasLocked && nowLocked) || (!wasUnlockEligible && nowUnlockEligible)) {
        state.hostLockBannerDismissed = false;
        unlockSt.error = '';
        if (nowUnlockEligible) {
          loadDesktopUnlockConfig();
        }
      } else if ((wasLocked && !nowLocked) || (wasUnlockEligible && !nowUnlockEligible)) {
        clearUnlockCooldownTimer();
        unlockSt.submitting = false;
        unlockSt.autoInFlight = false;
        unlockSt.autoMessage = '';
        unlockSt.error = '';
        unlockSt.cooldownUntil = 0;
        unlockSt.submitSeq += 1;
        state.hostLockBannerDismissed = false;
        clearDesktopUnlockInput();
      }
      ctx.fn.syncStageHintForHostScreenState();
      syncDesktopUnlockUi();
    }

    function handleAutoUnlockStateUpdate(payload) {
      var inFlight = Boolean(payload && payload.inFlight);
      unlockSt.autoInFlight = inFlight;
      unlockSt.autoMessage =
        inFlight && payload && typeof payload.message === 'string' ? payload.message : '';
      if (inFlight) {
        state.hostLockBannerDismissed = false;
        unlockSt.error = '';
      }
      syncDesktopUnlockUi();
    }

    function handleDesktopUnlockResultUpdate(data) {
      unlockSt.submitSeq += 1;
      unlockSt.submitting = false;
      unlockSt.autoInFlight = false;
      unlockSt.autoMessage = '';
      if (data && data.ok) {
        unlockSt.error = '';
        startUnlockCooldown(0);
        clearDesktopUnlockInput();
        toast(data.already_unlocked ? '被控端桌面已处于解锁状态' : '被控端桌面已解锁');
        loadDesktopUnlockConfig();
        if (state.openPopover && state.openPopover.el === dom.securityEl) {
          ctx.fn.closePopover();
        }
      } else {
        clearDesktopUnlockInput();
        unlockSt.error = String((data && data.error) || '解锁失败，请重试');
        var retry = Number((data && data.retry_after_secs) || 0);
        if (retry > 0) startUnlockCooldown(retry);
        if (data && data.invalid_password) loadDesktopUnlockConfig();
      }
      syncDesktopUnlockUi();
    }

    function onSecurityPopoverOpened() {
      if (canShowDesktopUnlock()) {
        loadDesktopUnlockConfig();
      }
      syncDesktopUnlockUi();
    }

    if (dom.stageLockBanner) {
      ['pointerdown', 'pointerup', 'mousedown', 'mouseup', 'click'].forEach(function (evName) {
        dom.stageLockBanner.addEventListener(evName, function (e) {
          e.stopPropagation();
        });
      });
    }
    if (dom.btnStageLockUnlock) {
      dom.btnStageLockUnlock.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        if (!dom.securityEl || !dom.shieldBtn) return;
        if (!state.openPopover || state.openPopover.el !== dom.securityEl) {
          ctx.fn.openPopover(dom.securityEl, dom.shieldBtn, 'center');
        } else {
          onSecurityPopoverOpened();
        }
        window.setTimeout(function () {
          if (dom.secUnlockPassword && !dom.secUnlockPassword.disabled) {
            dom.secUnlockPassword.focus();
          }
        }, 20);
      });
    }
    if (dom.btnStageLockCancelAuto) {
      dom.btnStageLockCancelAuto.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        unlockSt.autoInFlight = false;
        unlockSt.autoMessage = '';
        syncDesktopUnlockUi();
        if (IS_TAURI && Bridge && typeof Bridge.cancelAutoDesktopUnlock === 'function') {
          Bridge.cancelAutoDesktopUnlock().catch(function () {});
        }
      });
    }
    if (dom.btnStageLockDismiss) {
      dom.btnStageLockDismiss.addEventListener('click', function (e) {
        e.preventDefault();
        e.stopPropagation();
        state.hostLockBannerDismissed = true;
        syncDesktopUnlockUi();
      });
    }
    if (dom.secUnlockEye) {
      dom.secUnlockEye.addEventListener('click', function () {
        if (dom.secUnlockEye.disabled) return;
        unlockPwVisible = !unlockPwVisible;
        syncUnlockEyeIcon();
        if (dom.secUnlockPassword) dom.secUnlockPassword.focus();
      });
    }
    if (dom.secUnlockPrivacyChk) {
      dom.secUnlockPrivacyChk.addEventListener('change', function () {
        unlockSt.enablePrivacyAfter = Boolean(dom.secUnlockPrivacyChk.checked);
      });
    }
    if (dom.secUnlockRememberChk) {
      dom.secUnlockRememberChk.addEventListener('change', function () {
        unlockSt.remember = Boolean(dom.secUnlockRememberChk.checked);
      });
    }
    if (dom.secUnlockForm) {
      dom.secUnlockForm.addEventListener('submit', function (e) {
        e.preventDefault();
        if (unlockSt.submitting) return;
        if (remainingUnlockCooldownSecs() > 0) {
          unlockSt.error = '请等待 ' + remainingUnlockCooldownSecs() + ' 秒后再试';
          syncDesktopUnlockUi();
          return;
        }
        var pw = dom.secUnlockPassword ? dom.secUnlockPassword.value || '' : '';
        if (!pw) {
          unlockSt.error = '请输入被控端系统登录密码';
          syncDesktopUnlockUi();
          return;
        }
        if (!IS_TAURI || !Bridge || typeof Bridge.windowModeUnlockDesktop !== 'function') {
          clearDesktopUnlockInput();
          toast('浏览器预览模式：已模拟解锁桌面');
          return;
        }
        unlockSt.submitSeq += 1;
        var reqSeq = unlockSt.submitSeq;
        unlockSt.submitting = true;
        unlockSt.error = '';
        clearDesktopUnlockInput();
        syncDesktopUnlockUi();
        var targetMode = resolveUnlockPrivacyMode();
        Bridge.windowModeUnlockDesktop(
          pw,
          state.hostLockUsername || null,
          Boolean(unlockSt.remember),
          Boolean(unlockSt.enablePrivacyAfter),
          unlockSt.enablePrivacyAfter ? targetMode : null
        ).catch(function (err) {
          if (reqSeq !== unlockSt.submitSeq) return;
          unlockSt.submitting = false;
          clearDesktopUnlockInput();
          unlockSt.error = String(err || '提交解锁请求失败');
          syncDesktopUnlockUi();
        });
      });
    }
    if (dom.secUnlockSaved) {
      dom.secUnlockSaved.addEventListener('click', function () {
        if (unlockSt.submitting || remainingUnlockCooldownSecs() > 0) return;
        if (!IS_TAURI || !Bridge || typeof Bridge.windowModeUnlockDesktopWithSavedPassword !== 'function') {
          return;
        }
        unlockSt.submitSeq += 1;
        var reqSeq = unlockSt.submitSeq;
        unlockSt.submitting = true;
        unlockSt.error = '';
        clearDesktopUnlockInput();
        syncDesktopUnlockUi();
        var targetMode = resolveUnlockPrivacyMode();
        Bridge.windowModeUnlockDesktopWithSavedPassword(
          state.hostLockUsername || null,
          Boolean(unlockSt.enablePrivacyAfter),
          unlockSt.enablePrivacyAfter ? targetMode : null
        )
          .then(function (submitted) {
            if (reqSeq !== unlockSt.submitSeq) return;
            if (!submitted) {
              unlockSt.submitting = false;
              clearDesktopUnlockInput();
              loadDesktopUnlockConfig();
              if (canShowDesktopUnlock()) {
                unlockSt.error = '本机钥匙串中暂无此设备的已保存密码，请手动输入';
              }
              syncDesktopUnlockUi();
            }
          })
          .catch(function (err) {
            if (reqSeq !== unlockSt.submitSeq) return;
            unlockSt.submitting = false;
            clearDesktopUnlockInput();
            unlockSt.error = String(err || '读取钥匙串密码失败');
            syncDesktopUnlockUi();
          });
      });
    }
    if (typeof Bridge.onAutoUnlockState === 'function') {
      Bridge.onAutoUnlockState(function (payload) {
        handleAutoUnlockStateUpdate(payload);
      });
    }
    window.addEventListener('beforeunload', clearUnlockCooldownTimer);

    ctx.fn.syncSecurityState = syncSecurityState;
    ctx.fn.syncPrivacyAndHostAudioUi = syncPrivacyAndHostAudioUi;
    ctx.fn.applyPrivacyMode = applyPrivacyMode;
    ctx.fn.applyHostSystemMute = applyHostSystemMute;
    ctx.fn.syncPrivacyModalUi = syncPrivacyModalUi;
    ctx.fn.openPrivacyModal = openPrivacyModal;
    ctx.fn.closePrivacyModal = closePrivacyModal;
    ctx.fn.openPrivacyPreview = openPrivacyPreview;
    ctx.fn.closePrivacyPreview = closePrivacyPreview;
    ctx.fn.applyLockOnExit = applyLockOnExit;
    ctx.fn.lockRemoteScreenNow = lockRemoteScreenNow;
    ctx.fn.applyRemoteAudioMuted = applyRemoteAudioMuted;
    ctx.fn.clearDesktopUnlockInput = clearDesktopUnlockInput;
    ctx.fn.syncDesktopUnlockUi = syncDesktopUnlockUi;
    ctx.fn.resetDesktopUnlockState = resetDesktopUnlockState;
    ctx.fn.handleHostScreenStateUpdate = handleHostScreenStateUpdate;
    ctx.fn.handleAutoUnlockStateUpdate = handleAutoUnlockStateUpdate;
    ctx.fn.handleDesktopUnlockResultUpdate = handleDesktopUnlockResultUpdate;
    ctx.fn.onSecurityPopoverOpened = onSecurityPopoverOpened;
  }

  ns.initSecurity = initSecurity;
})();
