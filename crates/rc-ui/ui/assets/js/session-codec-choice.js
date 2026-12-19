/* session-codec-choice.js —— 视频编码器选择菜单（无自动项、按 AV1 > HEVC > H.264 排序并沉底禁选非硬件项）、codec_choice_v1 两阶段确认与硬件能力重检 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  var CODEC_REASON_LABELS = Object.assign(Object.create(null), {
    no_implementation: '不支持硬编/硬解',
    hardware_disabled: '已关闭硬件加速',
    protocol_unsupported: '对端版本不支持',
    resolution_exceeded: '超出硬件分辨率上限',
    probing: '正在检测硬件能力…',
    unknown_capability: '硬件能力未确认',
    runtime_failed: '上次运行失败（可重试）',
    encoder_init_failed: '被控端编码初始化失败',
    decoder_init_failed: '本机解码初始化失败',
    decode_failed: '本机解码运行失败',
    encode_failed: '被控端编码运行失败',
    busy: '设备硬件繁忙，请稍后重试',
    invalid_request: '请求参数无效',
    peer_legacy: '对端为旧版本'
  });

  function isHwSideReady(support, accel) {
    return (
      support === 'supported' &&
      (accel === 'verified_hardware' || accel === 'declared_hardware')
    );
  }

  function formatCodecRestrictionReason(reason, opt) {
    var key = typeof reason === 'string' ? reason.trim().toLowerCase() : '';
    if (key === 'low_performance') return '';
    if (key === 'no_implementation' && opt && typeof opt === 'object') {
      var hostHw = isHwSideReady(opt.host_support, opt.host_acceleration);
      var clientHw = isHwSideReady(opt.client_support, opt.client_acceleration);
      if (!hostHw && clientHw) return '被控端不支持硬编';
      if (hostHw && !clientHw) return '本机不支持硬解';
      if (!hostHw && !clientHw) return '双端不支持硬编/硬解';
      return '不支持硬编/硬解';
    }
    if (Object.prototype.hasOwnProperty.call(CODEC_REASON_LABELS, key)) {
      return CODEC_REASON_LABELS[key];
    }
    return '';
  }

  function formatCodecOptionBadge(codec, opt) {
    var defaultBadge =
      codec === 'av1' ? '优先推荐' : codec === 'hevc' ? '高效编码' : '通用兼容';
    if (!opt || typeof opt !== 'object') return defaultBadge;
    if (!opt.selectable) {
      return formatCodecRestrictionReason(opt.reason, opt) || '不支持硬编/硬解';
    }
    if (opt.reason === 'runtime_failed') return '上次失败 · 可重试';
    var bothHw =
      isHwSideReady(opt.host_support, opt.host_acceleration) &&
      isHwSideReady(opt.client_support, opt.client_acceleration);
    if (bothHw) return '硬件加速';
    return defaultBadge;
  }

  function formatCodecChoiceStatusHint(snap) {
    if (!snap || typeof snap !== 'object') return '';
    var actual = ns.formatCodecLabel(snap.client_rendered_codec || snap.host_actual_codec);
    var desiredLabel = snap.desired_codec ? ns.formatCodecLabel(snap.desired_codec) : actual;
    // 先判断切换状态与失败/回退原因，避免后台 probing 状态遮蔽真实错误或回退提示。
    if (snap.switch_state === 'pending_host') {
      return '正在请求被控端切换至 ' + desiredLabel + '…';
    }
    if (snap.switch_state === 'pending_frame') {
      return '被控端已切换至 ' + ns.formatCodecLabel(snap.host_actual_codec) + '，等待本机出画确认…';
    }
    if (snap.switch_state === 'fallback') {
      // 回退 IDR 尚未出画前 client_rendered_codec 仍指向旧失败格式，目标格式必须取 host_actual_codec。
      var fallbackTarget = ns.formatCodecLabel(snap.host_actual_codec);
      var fbReason = formatCodecRestrictionReason(snap.last_reason);
      return '已回退至 ' + fallbackTarget + (fbReason ? '（' + fbReason + '）' : '');
    }
    if (snap.switch_state === 'rejected') {
      var rejReason = formatCodecRestrictionReason(snap.last_reason);
      return '切换未生效' + (rejReason ? '：' + rejReason : '') + '，保持 ' + actual;
    }
    if (snap.switch_state === 'unavailable') {
      var unavReason = formatCodecRestrictionReason(snap.last_reason);
      return '视频编码通道暂不可用' + (unavReason ? '（' + unavReason + '）' : '');
    }
    if (snap.probing) {
      return '正在后台检测硬件编解码能力…（当前 ' + actual + '）';
    }
    var allDisabled =
      Array.isArray(snap.options) &&
      snap.options.length > 0 &&
      snap.options.every(function (o) {
        return !o || !o.selectable;
      });
    if (
      allDisabled ||
      snap.host_acceleration === 'software' ||
      snap.client_acceleration === 'software'
    ) {
      return '当前使用 ' + actual + '（软件兼容模式）';
    }
    return '';
  }

  function initCodecChoice(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var streamState = state.streamState;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var toast = ns.toast;

    function buildOptMap(snap) {
      var optMap = Object.create(null);
      if (snap && Array.isArray(snap.options)) {
        for (var i = 0; i < snap.options.length; i += 1) {
          var o = snap.options[i];
          var k = o && ns.normalizeCodec(o.codec);
          if (k) optMap[k] = o;
        }
      }
      return optMap;
    }

    function applyCodecChoiceState(snap) {
      if (!snap || typeof snap !== 'object') return;
      state.codecChoiceState = snap;
      if (snap.probing || state.codecReprobePending) {
        state.codecReprobePending = Boolean(snap.probing);
      }
      var activeCodec =
        snap.switch_state === 'pending_frame'
          ? ns.normalizeCodec(snap.client_rendered_codec) || ''
          : snap.switch_state === 'fallback'
            ? ns.normalizeCodec(snap.host_actual_codec || snap.client_rendered_codec)
            : ns.normalizeCodec(snap.client_rendered_codec || snap.host_actual_codec);
      if (activeCodec) {
        streamState.codec = activeCodec;
      }
      if (snap.desired_mode === 'manual' && snap.desired_codec) {
        state.userPinnedCodec = ns.normalizeCodec(snap.desired_codec) || null;
      } else {
        state.userPinnedCodec = null;
      }
      if (
        snap.switch_state === 'confirmed' ||
        snap.switch_state === 'fallback' ||
        snap.switch_state === 'rejected' ||
        snap.switch_state === 'unavailable'
      ) {
        state.pendingUserCodecTarget = null;
      }

      syncCodecMenuUi();
      if (typeof ctx.fn.renderAllResolutionLists === 'function') {
        ctx.fn.renderAllResolutionLists();
      }
      if (
        typeof ctx.fn.applyHudResolutionRows === 'function' &&
        dom.hudRows.length >= 8 &&
        streamState.width > 0 &&
        streamState.height > 0
      ) {
        ctx.fn.applyHudResolutionRows(streamState.width + 'x' + streamState.height);
      }
      if (typeof ctx.fn.renderNetDetailPopover === 'function') {
        ctx.fn.renderNetDetailPopover();
      }

      // Fallback / Confirmed 去重键不绑定 client_rendered_codec，防止暂停/恢复瞬态 null <-> codec 连弹两次 Toast。
      var feedbackKey =
        snap.switch_state === 'fallback'
          ? 'fallback|' +
            String(snap.host_actual_codec || '') +
            '|' +
            String(snap.last_reason || '')
          : snap.switch_state === 'confirmed'
            ? 'confirmed|' +
              String(snap.desired_mode || '') +
              '|' +
              String(snap.desired_codec || '') +
              '|' +
              String(snap.host_actual_codec || '')
            : String(snap.switch_state || '') +
              '|' +
              String(snap.desired_mode || '') +
              '|' +
              String(snap.desired_codec || '') +
              '|' +
              String(snap.host_actual_codec || '') +
              '|' +
              String(snap.client_rendered_codec || '') +
              '|' +
              String(snap.last_reason || '');
      if (feedbackKey !== state.lastCodecChoiceFeedbackKey) {
        state.lastCodecChoiceFeedbackKey = feedbackKey;
        if (snap.switch_state === 'confirmed') {
          if (snap.desired_mode === 'manual') {
            var confirmedLabel = ns.formatCodecLabel(
              snap.client_rendered_codec || snap.host_actual_codec
            );
            toast('已确认切换至 ' + confirmedLabel);
          }
        } else if (
          snap.switch_state === 'fallback' ||
          snap.switch_state === 'rejected' ||
          snap.switch_state === 'unavailable'
        ) {
          var statusHint = formatCodecChoiceStatusHint(snap);
          if (statusHint) toast(statusHint);
        }
      }
    }

    function syncCodecMenuUi() {
      var snap = state.codecChoiceState;
      var cur = typeof ctx.fn.effectiveCodec === 'function' ? ctx.fn.effectiveCodec() : 'h264';
      var optMap = buildOptMap(snap);

      // 自动到哪项就勾选哪项；PendingFrame 严守已出画格式（v1 首帧未上屏不回退 cur），Fallback 指向回退目标，Unavailable 全不勾。
      var checkedTarget = '';
      if (snap) {
        if (snap.switch_state === 'unavailable') {
          checkedTarget = '';
        } else if (snap.switch_state === 'pending_frame') {
          checkedTarget = snap.v1_active
            ? ns.normalizeCodec(snap.client_rendered_codec) || ''
            : ns.normalizeCodec(snap.client_rendered_codec) || cur;
        } else if (snap.switch_state === 'fallback') {
          checkedTarget =
            ns.normalizeCodec(snap.host_actual_codec || snap.client_rendered_codec) || cur;
        } else {
          checkedTarget =
            ns.normalizeCodec(snap.client_rendered_codec || snap.host_actual_codec) || cur;
        }
      } else {
        checkedTarget = cur;
      }

      var canUseHevcFn =
        typeof ctx.fn.canUseHevc === 'function' ? ctx.fn.canUseHevc : function () { return false; };
      var canUseAv1Fn =
        typeof ctx.fn.canUseAv1 === 'function' ? ctx.fn.canUseAv1 : function () { return false; };

      var baseEntries = [
        { codec: 'av1', btn: dom.codecAv1Btn, badge: dom.codecAv1BadgeEl },
        { codec: 'hevc', btn: dom.codecHevcBtn, badge: dom.codecHevcBadgeEl },
        { codec: 'h264', btn: dom.codecH264Btn, badge: dom.codecH264BadgeEl }
      ];

      var enabledEntries = [];
      var disabledEntries = [];

      baseEntries.forEach(function (entry) {
        if (!entry.btn) return;
        var opt = optMap[entry.codec] || null;
        var allowed = opt
          ? Boolean(opt.selectable)
          : entry.codec === 'h264'
            ? true
            : entry.codec === 'hevc'
              ? !IS_TAURI || canUseHevcFn()
              : cur === 'av1' || canUseAv1Fn();
        var checked = allowed && checkedTarget === entry.codec;

        entry.btn.hidden = false;
        entry.btn.setAttribute('aria-checked', checked ? 'true' : 'false');
        entry.btn.setAttribute('aria-disabled', allowed ? 'false' : 'true');
        entry.btn.classList.toggle('is-disabled', !allowed);
        var badgeText = opt
          ? formatCodecOptionBadge(entry.codec, opt)
          : allowed
            ? formatCodecOptionBadge(entry.codec, null)
            : '不支持硬编/硬解';
        if (entry.badge) {
          entry.badge.textContent = badgeText;
        }
        entry.btn.title = allowed
          ? ns.formatCodecLabel(entry.codec) + ' · ' + badgeText
          : ns.formatCodecLabel(entry.codec) + ' 暂不可用：' + badgeText;
        var ck = entry.btn.querySelector('.sn-check');
        if (ck) ck.hidden = !checked;

        if (allowed) {
          enabledEntries.push(entry);
        } else {
          disabledEntries.push(entry);
        }
      });

      // 稳定分区重排：可用项在前（AV1 > HEVC > H.264），不支持硬编/硬解的禁用项移到末尾（组内保持 AV1 > HEVC > H.264）。
      var ordered = enabledEntries.concat(disabledEntries);
      var container = dom.codecOptionListEl;
      if (container && ordered.length > 0) {
        var curChildren = Array.prototype.slice.call(container.children || []);
        var needReorder = curChildren.length !== ordered.length;
        if (!needReorder) {
          for (var j = 0; j < ordered.length; j += 1) {
            if (curChildren[j] !== ordered[j].btn) {
              needReorder = true;
              break;
            }
          }
        }
        if (needReorder) {
          var prevFocused = document.activeElement;
          var shouldRestoreFocus = Boolean(
            prevFocused && typeof container.contains === 'function' && container.contains(prevFocused)
          );
          ordered.forEach(function (entry) {
            container.appendChild(entry.btn);
          });
          if (
            shouldRestoreFocus &&
            document.activeElement !== prevFocused &&
            typeof prevFocused.focus === 'function'
          ) {
            prevFocused.focus();
          }
        }
      }

      if (dom.codecReprobeBtn) {
        var isProbing = Boolean((snap && snap.probing) || state.codecReprobePending);
        dom.codecReprobeBtn.setAttribute('aria-disabled', isProbing ? 'true' : 'false');
        var reprobeLbl = dom.codecReprobeBtn.querySelector('.sn-res-label');
        if (reprobeLbl) {
          reprobeLbl.textContent = isProbing ? '正在重新检测硬件能力…' : '重新检测硬件能力';
        }
      }

      if (dom.codecChoiceHintEl) {
        var hint = formatCodecChoiceStatusHint(snap);
        dom.codecChoiceHintEl.textContent = hint;
        dom.codecChoiceHintEl.hidden = !hint;
      }
    }

    if (dom.codecReprobeBtn) {
      dom.codecReprobeBtn.addEventListener('click', function (e) {
        e.preventDefault();
        if (
          state.codecReprobePending ||
          dom.codecReprobeBtn.getAttribute('aria-disabled') === 'true'
        ) {
          toast('正在检测硬件编解码能力，请稍候…');
          return;
        }
        if (IS_TAURI && typeof Bridge.sessionCommand === 'function') {
          state.codecReprobePending = true;
          syncCodecMenuUi();
          Bridge.sessionCommand({ type: 'trigger_codec_reprobe' })
            .then(function () {
              toast('已发起硬件编解码能力重新检测…');
            })
            .catch(function (err) {
              state.codecReprobePending = false;
              syncCodecMenuUi();
              toast('触发重新检测失败：' + String(err || '未知错误'));
            });
        } else {
          toast('已发起硬件编解码能力重新检测…');
        }
      });
    }

    if (dom.qualityEl) {
      var codecButtons = Array.prototype.slice.call(
        dom.qualityEl.querySelectorAll('.sn-submenu__item[data-group="codec"]')
      );
      codecButtons.forEach(function (opt) {
        opt.addEventListener('click', function () {
          var val = opt.getAttribute('data-value');
          var targetCodec = ns.normalizeCodec(val);
          if (!targetCodec) return;
          var optMap = buildOptMap(state.codecChoiceState);
          var latestOpt = optMap[targetCodec] || null;
          if (
            opt.getAttribute('aria-disabled') === 'true' ||
            (latestOpt && !latestOpt.selectable)
          ) {
            var reasonBadge = opt.querySelector('.sn-res-badge');
            var reasonMsg =
              (latestOpt && formatCodecRestrictionReason(latestOpt.reason, latestOpt)) ||
              (reasonBadge && reasonBadge.textContent) ||
              '不支持硬编/硬解';
            toast(ns.formatCodecLabel(targetCodec) + ' 暂不可用：' + reasonMsg);
            return;
          }
          if (IS_TAURI && typeof Bridge.sessionCommand === 'function') {
            // 绝不在尚未收到后端/出画确认前篡改 streamState.codec 或伪报切换成功
            state.pendingUserCodecTarget = targetCodec;
            state.lastCodecChoiceFeedbackKey = '';
            Bridge.sessionCommand({ type: 'set_codec_choice', mode: 'manual', codec: targetCodec })
              .then(function () {
                toast('正在尝试切换至 ' + ns.formatCodecLabel(targetCodec) + '…');
              })
              .catch(function (err) {
                if (state.pendingUserCodecTarget === targetCodec) {
                  state.pendingUserCodecTarget = null;
                }
                syncCodecMenuUi();
                toast('切换编码器失败：' + String(err || '未知错误'));
              });
          } else {
            state.userPinnedCodec = targetCodec;
            streamState.codec = targetCodec;
            syncCodecMenuUi();
            toast('已切换视频编码器至 ' + ns.formatCodecLabel(targetCodec));
          }
        });
      });

      dom.qualityEl.addEventListener('keydown', function (e) {
        if (!e || (e.key !== 'ArrowDown' && e.key !== 'ArrowUp')) return;
        var items = Array.prototype.slice
          .call(dom.qualityEl.querySelectorAll('[role="menuitemradio"], [role="menuitem"]'))
          .filter(function (el) {
            return !el.hidden;
          });
        if (!items.length) return;
        var idx = items.indexOf(document.activeElement);
        var nextIdx =
          e.key === 'ArrowDown'
            ? idx < 0 || idx >= items.length - 1
              ? 0
              : idx + 1
            : idx <= 0
              ? items.length - 1
              : idx - 1;
        e.preventDefault();
        if (typeof items[nextIdx].focus === 'function') {
          items[nextIdx].focus();
        }
      });
    }

    function resetCodecChoiceRuntimeState(clearPinned, syncUi) {
      if (clearPinned) {
        state.pendingUserCodecTarget = null;
        state.userPinnedCodec = null;
      }
      state.codecChoiceState = null;
      state.codecReprobePending = false;
      state.lastCodecChoiceFeedbackKey = '';
      if (syncUi) {
        syncCodecMenuUi();
      }
    }

    function applyDisplayConfigCodecFields(data) {
      var cfgCodec = ns.normalizeCodec(data.codec);
      var ccSnap = state.codecChoiceState;
      var holdRenderedDuringPendingFrame = Boolean(
        ccSnap && ccSnap.v1_active && ccSnap.switch_state === 'pending_frame'
      );
      if (holdRenderedDuringPendingFrame) {
        if (ccSnap.client_rendered_codec) {
          streamState.codec = ns.normalizeCodec(ccSnap.client_rendered_codec) || streamState.codec;
        }
      } else {
        streamState.codec = cfgCodec;
      }
      streamState.supportedCodecs = Array.isArray(data.supported_codecs)
        ? data.supported_codecs.slice()
        : [];
      if (typeof data.client_supports_hevc === 'boolean') {
        streamState.clientSupportsHevc = data.client_supports_hevc;
      }
      streamState.clientSupportsAv1 =
        typeof data.client_supports_av1 === 'boolean' ? data.client_supports_av1 : false;
      return cfgCodec;
    }

    function notifyLegacyPendingCodecFallback(cfgCodec) {
      if (
        state.pendingUserCodecTarget &&
        !(state.codecChoiceState && state.codecChoiceState.v1_active)
      ) {
        var wantedCodec = state.pendingUserCodecTarget;
        var authoritativeCodec = cfgCodec || 'h264';
        state.pendingUserCodecTarget = null;
        if (authoritativeCodec !== wantedCodec) {
          toast('被控端保持 ' + ns.formatCodecLabel(authoritativeCodec) + ' 编码');
        }
      }
    }

    ctx.fn.applyCodecChoiceState = applyCodecChoiceState;
    ctx.fn.syncCodecMenuUi = syncCodecMenuUi;
    ctx.fn.resetCodecChoiceRuntimeState = resetCodecChoiceRuntimeState;
    ctx.fn.applyDisplayConfigCodecFields = applyDisplayConfigCodecFields;
    ctx.fn.notifyLegacyPendingCodecFallback = notifyLegacyPendingCodecFallback;
    syncCodecMenuUi();
  }

  ns.formatCodecRestrictionReason = formatCodecRestrictionReason;
  ns.formatCodecOptionBadge = formatCodecOptionBadge;
  ns.formatCodecChoiceStatusHint = formatCodecChoiceStatusHint;
  ns.initCodecChoice = initCodecChoice;
})();
