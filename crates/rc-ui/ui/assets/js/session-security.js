/* session-security.js —— S2 安全状态气泡、防窥隐私幕布/弹窗、被控端静音、声音、锁屏与 mTLS */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  function initSecurity(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var privacyState = state.privacyState;
    var hostAudioState = state.hostAudioState;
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
    }

    function closePrivacyModal() {
      if (dom.privacyModalBackdrop) dom.privacyModalBackdrop.hidden = true;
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
    }

    function closePrivacyPreview() {
      if (dom.privacyPreviewOverlay) dom.privacyPreviewOverlay.hidden = true;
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

    if (dom.mtlsSwitchEl) {
      dom.mtlsSwitchEl.addEventListener('change', function () {
        var enabled = Boolean(dom.mtlsSwitchEl.checked);
        var previewMsg = enabled
          ? '已开启 mTLS 双向加密握手'
          : '已关闭端到端 mTLS 加密（中转外层仍受 mTLS 保护）';
        if (!IS_TAURI || typeof Bridge.setSessionMtlsMode !== 'function') {
          state.linkSecurityState.encryptConnection = enabled;
          ctx.fn.syncLinkSecurityUi();
          toast(previewMsg);
          return;
        }
        dom.mtlsSwitchEl.disabled = true;
        Bridge.setSessionMtlsMode(enabled)
          .then(function () {
            state.linkSecurityState.encryptConnection = enabled;
            toast(
              enabled
                ? '正在重新协商 mTLS 加密连接…'
                : '正在切换为标准连接（中转外层仍受 mTLS 保护）…'
            );
          })
          .catch(function (err) {
            dom.mtlsSwitchEl.checked = !enabled;
            toast('切换 mTLS 模式失败：' + String(err || '未知错误'));
          })
          .then(function () {
            dom.mtlsSwitchEl.disabled = false;
          });
      });
    }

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
  }

  ns.initSecurity = initSecurity;
})();
