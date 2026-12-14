/* session-codec-choice.js —— 视频编码器选择菜单、codec_choice_v1 两阶段确认与硬件能力重检 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  var CODEC_REASON_LABELS = Object.assign(Object.create(null), {
    no_implementation: '缺少硬件实现',
    hardware_disabled: '已关闭硬件加速',
    protocol_unsupported: '对端版本不支持',
    resolution_exceeded: '超出硬件分辨率上限',
    probing: '正在检测能力…',
    unknown_capability: '可尝试',
    low_performance: '性能评分偏低（可尝试）',
    runtime_failed: '上次运行失败（可重试）',
    encoder_init_failed: '被控端编码初始化失败',
    decoder_init_failed: '本机解码初始化失败',
    decode_failed: '本机解码运行失败',
    encode_failed: '被控端编码运行失败',
    busy: '设备硬件繁忙，请稍后重试',
    invalid_request: '请求参数无效',
    peer_legacy: '对端为旧版本'
  });

  function formatCodecRestrictionReason(reason, opt) {
    var key = typeof reason === 'string' ? reason.trim().toLowerCase() : '';
    if (key === 'no_implementation' && opt && typeof opt === 'object') {
      if (opt.host_support === 'unsupported' && opt.client_support !== 'unsupported') {
        return '被控端缺少硬编';
      }
      if (opt.client_support === 'unsupported' && opt.host_support !== 'unsupported') {
        return '本机缺少硬解';
      }
    }
    if (Object.prototype.hasOwnProperty.call(CODEC_REASON_LABELS, key)) {
      return CODEC_REASON_LABELS[key];
    }
    return '';
  }

  function formatCodecOptionBadge(codec, opt) {
    var defaultBadge =
      codec === 'av1' ? '高清省流' : codec === 'hevc' ? '高刷推荐' : '兼容优先';
    if (!opt || typeof opt !== 'object') return defaultBadge;
    if (!opt.selectable) {
      return formatCodecRestrictionReason(opt.reason, opt) || '当前不可用';
    }
    if (opt.reason === 'runtime_failed') return '上次失败 · 可重试';
    if (opt.reason === 'low_performance') return '性能偏低 · 可尝试';
    if (opt.reason === 'probing') return '检测中 · 可尝试';
    if (opt.reason === 'unknown_capability') return '可尝试';
    var isHw =
      (opt.host_acceleration === 'verified_hardware' ||
        opt.host_acceleration === 'declared_hardware') &&
      (opt.client_acceleration === 'verified_hardware' ||
        opt.client_acceleration === 'declared_hardware');
    if (isHw && opt.recommended) return '硬件加速 · 推荐';
    if (isHw) return '硬件加速';
    return defaultBadge;
  }

  function formatCodecChoiceStatusHint(snap) {
    if (!snap || typeof snap !== 'object') return '';
    var actual = ns.formatCodecLabel(snap.client_rendered_codec || snap.host_actual_codec);
    var desiredLabel =
      snap.desired_mode === 'manual' && snap.desired_codec
        ? ns.formatCodecLabel(snap.desired_codec)
        : '自动选择';
    // 先判断切换状态与失败/回退原因，避免后台 probing 状态遮蔽真实错误或回退提示。
    if (snap.switch_state === 'pending_host') {
      return '正在请求被控端切换至 ' + desiredLabel + '…';
    }
    if (snap.switch_state === 'pending_frame') {
      return '被控端已切换至 ' + ns.formatCodecLabel(snap.host_actual_codec) + '，等待本机出画确认…';
    }
    if (snap.switch_state === 'fallback') {
      var fbReason = formatCodecRestrictionReason(snap.last_reason);
      return '已自动回退至 ' + actual + (fbReason ? '（' + fbReason + '）' : '');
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
    return '';
  }

  function initCodecChoice(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var streamState = state.streamState;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var toast = ns.toast;

    function applyCodecChoiceState(snap) {
      if (!snap || typeof snap !== 'object') return;
      state.codecChoiceState = snap;
      if (snap.probing || state.codecReprobePending) {
        state.codecReprobePending = Boolean(snap.probing);
      }
      var activeCodec =
        snap.switch_state === 'pending_frame' && snap.client_rendered_codec
          ? ns.normalizeCodec(snap.client_rendered_codec)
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

      var feedbackKey =
        String(snap.switch_state || '') +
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
          var confirmedLabel = ns.formatCodecLabel(
            snap.client_rendered_codec || snap.host_actual_codec
          );
          if (snap.desired_mode === 'auto') {
            toast('已切回自动选择（当前 ' + confirmedLabel + '）');
          } else {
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
      var optMap = Object.create(null);
      if (snap && Array.isArray(snap.options)) {
        for (var i = 0; i < snap.options.length; i += 1) {
          var o = snap.options[i];
          var k = o && ns.normalizeCodec(o.codec);
          if (k) optMap[k] = o;
        }
      }
      var isAutoSelected = snap ? snap.desired_mode === 'auto' : !state.userPinnedCodec;
      var selectedCodec = snap
        ? snap.desired_mode === 'manual'
          ? ns.normalizeCodec(snap.desired_codec) || cur
          : ''
        : state.userPinnedCodec
          ? cur
          : '';

      if (dom.codecAutoBtn) {
        dom.codecAutoBtn.hidden = false;
        dom.codecAutoBtn.setAttribute('aria-checked', isAutoSelected ? 'true' : 'false');
        dom.codecAutoBtn.setAttribute('aria-disabled', 'false');
        var autoCheck = dom.codecAutoBtn.querySelector('.sn-check');
        if (autoCheck) autoCheck.hidden = !isAutoSelected;
        if (dom.codecAutoBadgeEl) {
          dom.codecAutoBadgeEl.textContent = cur ? '当前 ' + ns.formatCodecHudTag(cur) : '自动';
        }
      }

      var canUseHevcFn = typeof ctx.fn.canUseHevc === 'function' ? ctx.fn.canUseHevc : function () { return false; };
      var canUseAv1Fn = typeof ctx.fn.canUseAv1 === 'function' ? ctx.fn.canUseAv1 : function () { return false; };

      var entries = [
        { codec: 'av1', btn: dom.codecAv1Btn, badge: dom.codecAv1BadgeEl },
        { codec: 'hevc', btn: dom.codecHevcBtn, badge: dom.codecHevcBadgeEl },
        { codec: 'h264', btn: dom.codecH264Btn, badge: dom.codecH264BadgeEl }
      ];
      entries.forEach(function (entry) {
        if (!entry.btn) return;
        var opt = optMap[entry.codec] || null;
        var checked = !isAutoSelected && selectedCodec === entry.codec;
        var allowed = opt
          ? Boolean(opt.selectable)
          : entry.codec === 'h264'
            ? true
            : entry.codec === 'hevc'
              ? !IS_TAURI || !state.hasDisplayConfig || canUseHevcFn()
              : cur === 'av1' || canUseAv1Fn();
        // 固定展示全部三种编码格式，永不隐藏 AV1 / HEVC / H.264
        entry.btn.hidden = false;
        entry.btn.setAttribute('aria-checked', checked ? 'true' : 'false');
        entry.btn.setAttribute('aria-disabled', allowed ? 'false' : 'true');
        entry.btn.classList.toggle('is-disabled', !allowed);
        var badgeText = opt
          ? formatCodecOptionBadge(entry.codec, opt)
          : allowed
            ? formatCodecOptionBadge(entry.codec, null)
            : '当前不可用';
        if (entry.badge) {
          entry.badge.textContent = badgeText;
        }
        entry.btn.title = allowed
          ? ns.formatCodecLabel(entry.codec) + ' · ' + badgeText
          : ns.formatCodecLabel(entry.codec) + ' 暂不可用：' + badgeText;
        var ck = entry.btn.querySelector('.sn-check');
        if (ck) ck.hidden = !checked;
      });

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
          if (opt.getAttribute('aria-disabled') === 'true') {
            var reasonBadge = opt.querySelector('.sn-res-badge');
            var reasonMsg =
              reasonBadge && reasonBadge.textContent ? reasonBadge.textContent : '当前不可用';
            toast(ns.formatCodecLabel(val) + ' 暂不可用：' + reasonMsg);
            return;
          }
          var isAuto = val === 'auto';
          var targetCodec = isAuto ? null : ns.normalizeCodec(val) || 'h264';
          if (IS_TAURI && typeof Bridge.sessionCommand === 'function') {
            // 绝不在尚未收到后端/出画确认前篡改 streamState.codec 或伪报切换成功
            state.pendingUserCodecTarget = targetCodec;
            var cmdPayload = isAuto
              ? { type: 'set_codec_choice', mode: 'auto' }
              : { type: 'set_codec_choice', mode: 'manual', codec: targetCodec };
            Bridge.sessionCommand(cmdPayload)
              .then(function () {
                toast(
                  isAuto
                    ? '正在切回自动选择视频编码…'
                    : '正在尝试切换至 ' + ns.formatCodecLabel(targetCodec) + '…'
                );
              })
              .catch(function (err) {
                state.pendingUserCodecTarget = null;
                syncCodecMenuUi();
                toast('切换编码器失败：' + String(err || '未知错误'));
              });
          } else {
            state.userPinnedCodec = targetCodec;
            if (targetCodec) streamState.codec = targetCodec;
            syncCodecMenuUi();
            toast(
              isAuto
                ? '已切回自动选择视频编码'
                : '已切换视频编码器至 ' + ns.formatCodecLabel(targetCodec)
            );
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
        ccSnap &&
          ccSnap.v1_active &&
          ccSnap.switch_state === 'pending_frame' &&
          ccSnap.client_rendered_codec
      );
      if (holdRenderedDuringPendingFrame) {
        streamState.codec = ns.normalizeCodec(ccSnap.client_rendered_codec) || cfgCodec;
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
      if (state.pendingUserCodecTarget && !(state.codecChoiceState && state.codecChoiceState.v1_active)) {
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
