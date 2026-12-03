/* session-quality.js —— 码率/帧率/视频编码器菜单、高刷甜点评估与质量提示 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  function initQuality(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var streamState = state.streamState;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var toast = ns.toast;
    var BITRATE_BPS = ns.BITRATE_BPS;

    function recommendedAutoBitrateBps(w, h, fps) {
      var wn = Math.max(640, Math.round(Number(w) || 0));
      var hn = Math.max(360, Math.round(Number(h) || 0));
      var fn = Math.max(15, Math.round(Number(fps) || 0));
      var pixelRate = wn * hn * fn;
      if (pixelRate >= 700000000) return 36000000;
      if (pixelRate >= 450000000) return 24000000;
      if (pixelRate >= 300000000) return 16000000;
      if (pixelRate >= 150000000) return 14000000;
      return 10000000;
    }

    function maybeSyncAutoBitrate() {
      if (
        !IS_TAURI ||
        !state.prefsLoaded ||
        state.currentBitratePreset !== 'auto' ||
        !state.realSessionActive ||
        state.sessionLifecycleState !== 'active' ||
        state.watchMode ||
        !(streamState.width > 0 && streamState.height > 0)
      ) {
        return;
      }
      var bps = recommendedAutoBitrateBps(
        streamState.width,
        streamState.height,
        streamState.fps
      );
      if (bps === state.lastAutoBitrateSentBps) return;
      state.lastAutoBitrateSentBps = bps;
      Bridge.sessionCommand({ type: 'set_bitrate', bps: bps }).catch(function () {
        if (state.lastAutoBitrateSentBps === bps) {
          state.lastAutoBitrateSentBps = 0;
        }
      });
    }

    function syncBitrateMenuUi(presetOrBps) {
      if (!dom.qualityEl || presetOrBps == null || presetOrBps === '') return;
      var bitrateOpts = Array.prototype.slice.call(
        dom.qualityEl.querySelectorAll('.sn-submenu__item[data-group="bitrate"]')
      );
      if (!bitrateOpts.length) return;
      var activeOpt = null;
      if (typeof presetOrBps === 'string') {
        var key = presetOrBps.trim().toLowerCase();
        bitrateOpts.forEach(function (opt) {
          if (opt.getAttribute('data-value') === key) {
            activeOpt = opt;
          }
        });
      }
      if (!activeOpt) {
        var bps = Number(presetOrBps);
        if (!isFinite(bps) || bps <= 0) return;
        var closestDiff = Infinity;
        bitrateOpts.forEach(function (opt) {
          var val = opt.getAttribute('data-value');
          if (val === 'auto') return;
          var optBps = BITRATE_BPS[val];
          if (!isFinite(optBps)) return;
          var diff = Math.abs(bps - optBps);
          if (diff < closestDiff) {
            closestDiff = diff;
            activeOpt = opt;
          }
        });
      }
      if (!activeOpt) return;
      var matchedPreset = activeOpt.getAttribute('data-value');
      if (matchedPreset) {
        state.currentBitratePreset = matchedPreset;
      }
      bitrateOpts.forEach(function (opt) {
        var checked = opt === activeOpt;
        opt.setAttribute('aria-checked', checked ? 'true' : 'false');
        var check = opt.querySelector('.sn-check');
        if (check) check.hidden = !checked;
      });
    }

    function getAllFpsOptions() {
      var list = [];
      if (dom.qualityEl) {
        list = list.concat(
          Array.prototype.slice.call(
            dom.qualityEl.querySelectorAll('.sn-submenu__item[data-group="fps"]')
          )
        );
      }
      if (dom.fpsMoreEl) {
        list = list.concat(
          Array.prototype.slice.call(
            dom.fpsMoreEl.querySelectorAll('.sn-submenu__item[data-group="fps"]')
          )
        );
      }
      return list;
    }

    function syncFpsMenuLimits() {
      if (!dom.qualityEl && !dom.fpsMoreEl) return;
      var maxFps = Number(streamState.maxFps);
      var hasCap = isFinite(maxFps) && maxFps > 0;
      var capLabel = hasCap ? Math.round(maxFps) : 0;
      var fpsOpts = getAllFpsOptions();
      fpsOpts.forEach(function (opt) {
        var v = Number(opt.getAttribute('data-value'));
        var exceeded = hasCap && isFinite(v) && v > maxFps;
        opt.setAttribute('aria-disabled', exceeded ? 'true' : 'false');
        opt.classList.toggle('is-disabled', exceeded);
        opt.title = exceeded ? '超过显示器上限 ' + capLabel + 'Hz' : '';
      });
      if (dom.fpsMoreMenuItem && dom.fpsMoreEl) {
        var moreOpts = Array.prototype.slice.call(
          dom.fpsMoreEl.querySelectorAll('.sn-submenu__item[data-group="fps"]')
        );
        var allMoreExceeded =
          hasCap &&
          moreOpts.length > 0 &&
          moreOpts.every(function (opt) {
            return opt.getAttribute('aria-disabled') === 'true';
          });
        dom.fpsMoreMenuItem.title = allMoreExceeded
          ? '更多高刷档位均超过显示器上限 ' + capLabel + 'Hz'
          : '';
      }
    }

    function syncFpsMenuUi(fps) {
      if (!dom.qualityEl && !dom.fpsMoreEl) return;
      syncFpsMenuLimits();
      var target = Number(fps);
      if (!isFinite(target) || target <= 0) return;
      var fpsOpts = getAllFpsOptions();
      if (!fpsOpts.length) return;
      var enabledOpts = fpsOpts.filter(function (opt) {
        return opt.getAttribute('aria-disabled') !== 'true';
      });
      var candidates = enabledOpts.length ? enabledOpts : fpsOpts;
      var matchedOpt = null;
      var closestOpt = null;
      var closestDiff = Infinity;
      var closestVal = Infinity;
      candidates.forEach(function (opt) {
        var v = Number(opt.getAttribute('data-value'));
        if (!isFinite(v)) return;
        if (Math.round(target) === v) {
          matchedOpt = opt;
        }
        var diff = Math.abs(target - v);
        if (diff < closestDiff || (diff === closestDiff && v < closestVal)) {
          closestDiff = diff;
          closestVal = v;
          closestOpt = opt;
        }
      });
      var activeOpt = matchedOpt || closestOpt;
      fpsOpts.forEach(function (opt) {
        var checked = opt === activeOpt;
        opt.setAttribute('aria-checked', checked ? 'true' : 'false');
        var check = opt.querySelector('.sn-check');
        if (check) check.hidden = !checked;
      });
      var inMore = Boolean(dom.fpsMoreEl && activeOpt && dom.fpsMoreEl.contains(activeOpt));
      if (dom.fpsMoreCheckEl) {
        dom.fpsMoreCheckEl.hidden = !inMore;
      }
      if (dom.fpsMoreValEl) {
        if (inMore && activeOpt) {
          dom.fpsMoreValEl.textContent = activeOpt.getAttribute('data-value') + ' 帧';
          dom.fpsMoreValEl.hidden = false;
        } else {
          dom.fpsMoreValEl.textContent = '';
          dom.fpsMoreValEl.hidden = true;
        }
      }
    }

    function effectiveCodec() {
      return ns.normalizeCodec(streamState.codec) || 'h264';
    }

    function hostSupportsHevc() {
      if (ns.normalizeCodec(streamState.codec) === 'hevc') return true;
      return (
        Array.isArray(streamState.supportedCodecs) &&
        streamState.supportedCodecs.some(function (c) {
          return ns.normalizeCodec(c) === 'hevc';
        })
      );
    }

    function canUseHevc() {
      return hostSupportsHevc() && Boolean(streamState.clientSupportsHevc);
    }

    function hostSupportsAv1() {
      if (ns.normalizeCodec(streamState.codec) === 'av1') return true;
      return (
        Array.isArray(streamState.supportedCodecs) &&
        streamState.supportedCodecs.some(function (c) {
          return ns.normalizeCodec(c) === 'av1';
        })
      );
    }

    function canUseAv1() {
      return hostSupportsAv1() && Boolean(streamState.clientSupportsAv1);
    }

    function isWithinHighRefreshSweetSpot(w, h, fps, codec) {
      var wn = Number(w) || 0;
      var hn = Number(h) || 0;
      var fn = Number(fps) || 0;
      if (fn < ns.HIGH_REFRESH_FPS_THRESHOLD || wn <= 0 || hn <= 0) return true;
      var c = ns.normalizeCodec(codec) || 'h264';
      if (c === 'hevc' || c === 'av1') return true;
      return wn * hn * fn <= ns.H264_HIGH_REFRESH_MAX_PIXEL_RATE;
    }

    function selectRecommendedPreset(presets, fps, codec) {
      if (!Array.isArray(presets) || !presets.length) return null;
      var best = null;
      var bestPixels = -1;
      var minPreset = null;
      var minPixels = Infinity;
      presets.forEach(function (p) {
        var pw = Number(p && p.width) || 0;
        var ph = Number(p && p.height) || 0;
        if (pw <= 0 || ph <= 0) return;
        var px = pw * ph;
        var pNative = p.is_native ? 1 : 0;
        var pHidpi = p.is_hidpi ? 1 : 0;
        if (
          !minPreset ||
          px < minPixels ||
          (px === minPixels &&
            (pNative > (minPreset.is_native ? 1 : 0) ||
              (pNative === (minPreset.is_native ? 1 : 0) &&
                pHidpi > (minPreset.is_hidpi ? 1 : 0))))
        ) {
          minPreset = p;
          minPixels = px;
        }
        if (!isWithinHighRefreshSweetSpot(pw, ph, fps, codec)) return;
        var bNative = best && best.is_native ? 1 : 0;
        var bHidpi = best && best.is_hidpi ? 1 : 0;
        if (
          !best ||
          px > bestPixels ||
          (px === bestPixels &&
            (pNative > bNative || (pNative === bNative && pHidpi >= bHidpi)))
        ) {
          best = p;
          bestPixels = px;
        }
      });
      if (best) return { width: Number(best.width), height: Number(best.height) };
      if (minPreset) return { width: Number(minPreset.width), height: Number(minPreset.height) };
      return null;
    }

    function evaluateHighRefreshAdvisoryLocal(w, h, fps, codec) {
      var wn = Number(w) || 0;
      var hn = Number(h) || 0;
      var fn = Number(fps) || 0;
      var c = ns.normalizeCodec(codec) || 'h264';
      if (fn < ns.HIGH_REFRESH_FPS_THRESHOLD || wn <= 0 || hn <= 0) {
        return { level: 'optimal', reason: 'optimal', can_enable_hevc: false };
      }
      if (c === 'hevc' || c === 'av1') {
        return { level: 'optimal', reason: 'optimal', can_enable_hevc: false };
      }
      var rate = wn * hn * fn;
      var presets = Array.isArray(streamState.presets) ? streamState.presets : [];
      if (rate <= ns.H264_HIGH_REFRESH_MAX_PIXEL_RATE) {
        return { level: 'optimal', reason: 'optimal', can_enable_hevc: false };
      }
      if (canUseHevc()) {
        return {
          level: 'suggest_hevc',
          reason: 'h264_suggest_hevc',
          can_enable_hevc: true,
          recommended_width: wn,
          recommended_height: hn
        };
      }
      var recH264 = selectRecommendedPreset(presets, fn, 'h264');
      return {
        level: 'above_sweet_spot',
        reason: 'h264_no_hevc',
        can_enable_hevc: false,
        recommended_width: recH264 ? recH264.width : null,
        recommended_height: recH264 ? recH264.height : null
      };
    }

    function formatRecommendedTarget(adv) {
      var rw = adv && Number(adv.recommended_width);
      var rh = adv && Number(adv.recommended_height);
      var targetCodec = adv && adv.can_enable_hevc ? 'hevc' : effectiveCodec();
      var nativeInSweetSpot =
        streamState.nativeWidth > 0 &&
        streamState.nativeHeight > 0 &&
        isWithinHighRefreshSweetSpot(
          streamState.nativeWidth,
          streamState.nativeHeight,
          streamState.fps,
          targetCodec
        );
      if (isFinite(rw) && rw > 0 && isFinite(rh) && rh > 0) {
        if (
          streamState.nativeWidth > 0 &&
          Math.abs(rw - streamState.nativeWidth) <= 2 &&
          Math.abs(rh - streamState.nativeHeight) <= 2
        ) {
          return '原生 ' + rw + '×' + rh;
        }
        return nativeInSweetSpot ? rw + '×' + rh + ' 或原生分辨率' : rw + '×' + rh;
      }
      if (nativeInSweetSpot) {
        return '原生 ' + streamState.nativeWidth + '×' + streamState.nativeHeight;
      }
      return '较低分辨率';
    }

    function formatHudResolution(resText, snap) {
      var clean = String(resText || '').trim();
      if (!clean) return '';
      var hasSnapDisplay =
        snap && Number(snap.display_width) > 0 && Number(snap.display_height) > 0;
      var dispW = hasSnapDisplay ? Number(snap.display_width) : streamState.displayWidth;
      var dispH = hasSnapDisplay ? Number(snap.display_height) : streamState.displayHeight;
      var dispHidpi = hasSnapDisplay ? Boolean(snap.display_hidpi) : streamState.displayHidpi;
      var body = clean;
      if (snap && snap.resolution_label && (hasSnapDisplay || streamState.displayWidth === 0)) {
        body = String(snap.resolution_label).trim() || clean;
      } else {
        var m = clean.match(/^(\d+)\s*[x×]\s*(\d+)$/i);
        if (m) {
          var sw = Number(m[1]);
          var sh = Number(m[2]);
          body =
            dispHidpi && dispW > 0 && dispH > 0 && (dispW !== sw || dispH !== sh)
              ? dispW + '×' + dispH + ' HiDPI (' + sw + 'x' + sh + ')'
              : sw + 'x' + sh;
        }
      }
      var tag = ns.formatCodecHudTag(streamState.codec);
      if (!tag) return body;
      return body + ' · ' + tag;
    }

    function syncCodecMenuUi() {
      var cur = effectiveCodec();
      var av1Visible = cur === 'av1' || hostSupportsAv1();
      var av1Allowed = cur === 'av1' || canUseAv1();
      if (dom.codecAv1Btn) {
        var isAv1 = cur === 'av1';
        dom.codecAv1Btn.hidden = !av1Visible;
        dom.codecAv1Btn.setAttribute('aria-checked', isAv1 ? 'true' : 'false');
        dom.codecAv1Btn.setAttribute('aria-disabled', av1Allowed ? 'false' : 'true');
        dom.codecAv1Btn.title = av1Allowed
          ? 'AV1 硬件编解码：高压缩率与屏幕内容锐化，适合办公与弱网/中继'
          : '当前主机或本机解码端不支持 AV1 硬件编解码';
        var av1c = dom.codecAv1Btn.querySelector('.sn-check');
        if (av1c) av1c.hidden = !isAv1;
      }
      var hevcAllowed = !IS_TAURI || !state.hasDisplayConfig || canUseHevc();
      if (dom.codecHevcBtn) {
        var isHevc = cur === 'hevc';
        dom.codecHevcBtn.setAttribute('aria-checked', isHevc ? 'true' : 'false');
        dom.codecHevcBtn.setAttribute('aria-disabled', hevcAllowed ? 'false' : 'true');
        dom.codecHevcBtn.title = hevcAllowed
          ? 'HEVC (H.265) 硬件编码：高分辨率与 120Hz+ 高刷推荐'
          : '当前主机或本机解码端不支持 HEVC 硬件编解码';
        var hc = dom.codecHevcBtn.querySelector('.sn-check');
        if (hc) hc.hidden = !isHevc;
      }
      if (dom.codecH264Btn) {
        var isH264 = cur === 'h264';
        dom.codecH264Btn.setAttribute('aria-checked', isH264 ? 'true' : 'false');
        var ac = dom.codecH264Btn.querySelector('.sn-check');
        if (ac) ac.hidden = !isH264;
      }
    }

    function syncStillRefinementUi() {
      var on = Boolean(state.stillRefinementEnabled);
      var unsupportedByPeer = state.peerSupportsStillRefinement === false;
      if (dom.stillRefinementBtn) {
        dom.stillRefinementBtn.setAttribute('aria-checked', on ? 'true' : 'false');
        dom.stillRefinementBtn.classList.toggle('is-peer-unsupported', unsupportedByPeer);
        dom.stillRefinementBtn.title = unsupportedByPeer
          ? '当前被控端暂不支持静止画面无损文字锐化；开关偏好仍会保留并在连接支持的设备时生效'
          : '画面静止约 0.5 秒后无损锐化模糊文字与细节（静态零额外编码开销）';
        var ck = dom.stillRefinementBtn.querySelector('.sn-check');
        if (ck) ck.hidden = !on;
      }
      if (dom.stillRefinementStatusEl) {
        dom.stillRefinementStatusEl.hidden = !unsupportedByPeer;
      }
    }

    function syncPeerStillRefinementFromHostVersion(hv) {
      if (!hv || typeof hv !== 'object') return;
      if (typeof hv.stillRefinementSupported === 'boolean') {
        state.peerSupportsStillRefinement = hv.stillRefinementSupported;
      } else if (hv.os === 'macos' && typeof hv.version === 'string' && hv.version) {
        state.peerSupportsStillRefinement = !ns.isNewerSemver('0.2.15', hv.version);
      }
      syncStillRefinementUi();
    }

    function applyStillRefinementEnabled(enabled, persist, showToast) {
      var prev = Boolean(state.stillRefinementEnabled);
      var next = Boolean(enabled);
      state.stillRefinementEnabled = next;
      syncStillRefinementUi();
      if (IS_TAURI) {
        var ops = [];
        if (persist !== false && typeof Bridge.saveStreamPrefs === 'function') {
          ops.push(Bridge.saveStreamPrefs({ stillRefinementEnabled: next }));
        }
        if (
          state.realSessionActive &&
          state.sessionLifecycleState === 'active' &&
          typeof Bridge.sessionCommand === 'function'
        ) {
          ops.push(
            Bridge.sessionCommand({
              type: 'set_still_refinement_enabled',
              enabled: next
            })
          );
        }
        if (ops.length > 0) {
          Promise.all(ops)
            .then(function () {
              if (!showToast) return;
              if (state.peerSupportsStillRefinement === false) {
                toast(
                  next
                    ? '已保存静止画面无损文字锐化设置（当前被控端暂不支持，将在支持的设备生效）'
                    : '已关闭静止画面无损文字锐化'
                );
              } else {
                toast(next ? '已开启静止画面无损文字锐化' : '已关闭静止画面无损文字锐化');
              }
            })
            .catch(function (err) {
              state.stillRefinementEnabled = prev;
              syncStillRefinementUi();
              toast('设置静止画面文字锐化失败：' + String(err || '未知错误'));
            });
          return;
        }
      }
      if (showToast) {
        toast(next ? '已开启静止画面无损文字锐化' : '已关闭静止画面无损文字锐化');
      }
    }

    function formatAdaptiveNoticeText() {
      var reason = streamState.adaptiveReason;
      if (!reason) return '';
      if (reason === 'encode_overload_fps') {
        if (streamState.requestedFps && streamState.requestedFps > streamState.fps) {
          return (
            '被控端编码算力吃紧，帧率已自适应调整：' +
            streamState.requestedFps +
            ' fps → ' +
            streamState.fps +
            ' fps'
          );
        }
        return '被控端编码算力吃紧，帧率已自适应调整至 ' + streamState.fps + ' fps';
      }
      if (reason === 'encode_overload_res') {
        if (streamState.requestedWidth && streamState.requestedHeight) {
          return (
            '被控端编码算力吃紧，流分辨率已自适应调整：' +
            streamState.requestedWidth +
            '×' +
            streamState.requestedHeight +
            ' → ' +
            streamState.width +
            '×' +
            streamState.height
          );
        }
        return (
          '被控端编码算力吃紧，流分辨率已自适应调整至 ' +
          streamState.width +
          '×' +
          streamState.height
        );
      }
      return '';
    }

    function syncAdvisoryHints() {
      var msg = formatAdaptiveNoticeText();
      if (!msg && (!IS_TAURI || state.hasDisplayConfig)) {
        var adv = evaluateHighRefreshAdvisoryLocal(
          streamState.width,
          streamState.height,
          streamState.fps,
          effectiveCodec()
        );
        if (adv && adv.level !== 'optimal') {
          var recText = formatRecommendedTarget(adv);
          if (adv.reason === 'h264_suggest_hevc') {
            msg = '当前 H.264 超出高刷甜点，开启 HEVC 即可跑满高刷帧率。';
          } else if (adv.reason === 'h264_no_hevc') {
            msg =
              '当前 H.264 在此分辨率高刷下受硬编限制，追求满帧建议切至 ' + recText + '。';
          }
        }
      }
      [dom.qualityAdvisoryHintEl, dom.screenAdvisoryHintEl, dom.screenResAdvisoryHintEl].forEach(
        function (el) {
          if (!el) return;
          if (msg) {
            el.textContent = msg;
            el.hidden = false;
          } else {
            el.textContent = '';
            el.hidden = true;
          }
        }
      );
    }

    function buildHighRefreshSwitchToast(targetW, targetH, targetFps, prevCodec, actionLabel) {
      var autoUpgradedHevc =
        prevCodec === 'h264' &&
        state.userPinnedCodec !== 'h264' &&
        canUseHevc() &&
        !isWithinHighRefreshSweetSpot(targetW, targetH, targetFps, 'h264');
      var nextCodec = autoUpgradedHevc ? 'hevc' : prevCodec;
      var adv = evaluateHighRefreshAdvisoryLocal(targetW, targetH, targetFps, nextCodec);
      var recText = formatRecommendedTarget(adv);
      if (autoUpgradedHevc) {
        return {
          autoHevc: true,
          text: actionLabel + '，已自动开启 HEVC 以保障高刷流畅度'
        };
      }
      if (adv.level === 'above_sweet_spot' && adv.reason === 'h264_no_hevc') {
        return {
          autoHevc: false,
          text:
            actionLabel +
            '；当前 H.264 受硬编限制（约 60fps），满帧建议选 ' +
            recText
        };
      }
      return { autoHevc: false, text: '' };
    }

    /* ── 画质子菜单 & 更多帧率三级菜单选项事件绑定 ────────────── */
    if (dom.qualityEl || dom.fpsMoreEl) {
      if (dom.qualityEl) {
        Array.prototype.forEach.call(
          dom.qualityEl.querySelectorAll('.sn-submenu__item'),
          function (item) {
            if (item === dom.fpsMoreMenuItem) return;
            item.addEventListener('pointerenter', function () {
              ctx.fn.scheduleNestedClose();
            });
          }
        );
        var qualityBlock = dom.qualityEl.querySelector('.sn-submenu__block');
        if (qualityBlock) {
          qualityBlock.addEventListener('pointerenter', function () {
            ctx.fn.scheduleNestedClose();
          });
        }
      }
      var options = [];
      if (dom.qualityEl) {
        options = options.concat(
          Array.prototype.slice.call(
            dom.qualityEl.querySelectorAll('.sn-submenu__item[data-group]')
          )
        );
      }
      if (dom.fpsMoreEl) {
        options = options.concat(
          Array.prototype.slice.call(
            dom.fpsMoreEl.querySelectorAll('.sn-submenu__item[data-group]')
          )
        );
      }
      if (dom.stillRefinementBtn) {
        dom.stillRefinementBtn.addEventListener('click', function (e) {
          e.preventDefault();
          applyStillRefinementEnabled(!state.stillRefinementEnabled, true, true);
        });
        syncStillRefinementUi();
      }
      options.forEach(function (opt) {
        opt.addEventListener('click', function () {
          var group = opt.getAttribute('data-group');
          var val = opt.getAttribute('data-value');
          if (!group) return;
          if (opt.getAttribute('aria-disabled') === 'true') {
            if (group === 'codec' && val === 'hevc') {
              toast('当前主机或本机解码端暂不支持 HEVC 硬件编解码');
            } else if (group === 'codec' && val === 'av1') {
              toast('当前主机或本机解码端暂不支持 AV1 硬件编解码');
            }
            return;
          }
          options.forEach(function (other) {
            if (other.getAttribute('data-group') !== group) return;
            var checked = other === opt;
            other.setAttribute('aria-checked', checked ? 'true' : 'false');
            var check = other.querySelector('.sn-check');
            if (check) check.hidden = !checked;
          });
          if (group === 'codec') {
            var targetCodec = ns.normalizeCodec(val) || 'h264';
            if (state.hasDisplayConfig && ns.normalizeCodec(streamState.codec) === targetCodec) {
              syncCodecMenuUi();
              return;
            }
            var prevRawCodecChoice = streamState.codec;
            var prevPinnedCodec = state.userPinnedCodec;
            state.userPinnedCodec = targetCodec;
            streamState.codec = targetCodec;
            syncCodecMenuUi();
            ctx.fn.renderAllResolutionLists();
            if (dom.hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
              dom.hudRows[7].textContent = formatHudResolution(
                streamState.width + 'x' + streamState.height
              );
            }
            if (IS_TAURI) {
              state.pendingUserCodecTarget = targetCodec;
              Bridge.sessionCommand({
                type: 'set_codec',
                codec: targetCodec
              }).catch(function (err) {
                state.pendingUserCodecTarget = null;
                streamState.codec = prevRawCodecChoice;
                state.userPinnedCodec = prevPinnedCodec;
                syncCodecMenuUi();
                ctx.fn.renderAllResolutionLists();
                if (dom.hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
                  dom.hudRows[7].textContent = formatHudResolution(
                    streamState.width + 'x' + streamState.height
                  );
                }
                toast('切换编码器失败：' + String(err || '未知错误'));
              });
            }
            var advAfterCodec = evaluateHighRefreshAdvisoryLocal(
              streamState.width,
              streamState.height,
              streamState.fps,
              targetCodec
            );
            var codecLabel = ns.formatCodecLabel(targetCodec);
            if (targetCodec === 'h264' && advAfterCodec.level !== 'optimal') {
              toast(
                advAfterCodec.can_enable_hevc
                  ? '已切换至 H.264；当前高分高刷可能受硬编限制，满帧建议开启 HEVC 或切至 ' +
                      formatRecommendedTarget(advAfterCodec)
                  : '已切换至 H.264；当前高分高刷可能受硬编限制，满帧建议切至 ' +
                      formatRecommendedTarget(advAfterCodec)
              );
            } else {
              toast('已切换视频编码器至 ' + codecLabel);
            }
            return;
          }
          if (group === 'fps') {
            var fpsNum = Number(val);
            var prevFpsVal = streamState.fps;
            var prevFpsRawCodec = streamState.codec;
            var prevAdaptiveReason = streamState.adaptiveReason;
            var prevRequestedWidth = streamState.requestedWidth;
            var prevRequestedHeight = streamState.requestedHeight;
            var prevRequestedFps = streamState.requestedFps;
            var prevLastAdaptiveNoticeKey = state.lastAdaptiveNoticeKey;
            var prevCodec = effectiveCodec();
            state.streamConfigVersion += 1;
            var reqVersion = state.streamConfigVersion;
            streamState.adaptiveReason = null;
            streamState.requestedWidth = null;
            streamState.requestedHeight = null;
            streamState.requestedFps = null;
            state.lastAdaptiveNoticeKey = '';
            if (isFinite(fpsNum) && fpsNum > 0) {
              streamState.fps = fpsNum;
              syncFpsMenuUi(fpsNum);
            }
            var fpsFeedback = buildHighRefreshSwitchToast(
              streamState.width,
              streamState.height,
              fpsNum,
              prevCodec,
              '已切换目标帧率至 ' + val + ' fps'
            );
            if (fpsFeedback.autoHevc) {
              streamState.codec = 'hevc';
              syncCodecMenuUi();
              if (dom.hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
                dom.hudRows[7].textContent = formatHudResolution(
                  streamState.width + 'x' + streamState.height
                );
              }
            }
            ctx.fn.renderAllResolutionLists();
            if (IS_TAURI) {
              if (typeof Bridge.saveStreamPrefs === 'function' && isFinite(fpsNum) && fpsNum > 0) {
                Bridge.saveStreamPrefs({ fps: fpsNum }).catch(function () {});
              }
              Bridge.sessionCommand({
                type: 'set_stream_params',
                width: 0,
                height: 0,
                fps: Number(val)
              }).catch(function (err) {
                if (state.streamConfigVersion !== reqVersion) {
                  toast('切换帧率失败：' + String(err || '未知错误'));
                  return;
                }
                streamState.fps = prevFpsVal;
                streamState.codec = prevFpsRawCodec;
                streamState.adaptiveReason = prevAdaptiveReason;
                streamState.requestedWidth = prevRequestedWidth;
                streamState.requestedHeight = prevRequestedHeight;
                streamState.requestedFps = prevRequestedFps;
                state.lastAdaptiveNoticeKey = prevLastAdaptiveNoticeKey;
                syncFpsMenuUi(prevFpsVal);
                syncCodecMenuUi();
                ctx.fn.renderAllResolutionLists();
                if (dom.hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
                  dom.hudRows[7].textContent = formatHudResolution(
                    streamState.width + 'x' + streamState.height
                  );
                }
                toast('切换帧率失败：' + String(err || '未知错误'));
              });
            }
            toast(fpsFeedback.text || '已切换目标帧率至 ' + val + ' fps');
            return;
          }
          if (group === 'bitrate') {
            var prevPreset = state.currentBitratePreset || 'auto';
            var prevAutoBps = state.lastAutoBitrateSentBps || 0;
            if (val === 'auto') {
              state.currentBitratePreset = 'auto';
              var autoBps =
                streamState.width > 0 && streamState.height > 0
                  ? recommendedAutoBitrateBps(
                      streamState.width,
                      streamState.height,
                      streamState.fps
                    )
                  : 14000000;
              if (IS_TAURI) {
                state.lastAutoBitrateSentBps = autoBps;
                var revertAuto = function (err) {
                  if (state.currentBitratePreset === 'auto') {
                    syncBitrateMenuUi(prevPreset);
                  }
                  state.lastAutoBitrateSentBps = prevAutoBps;
                  toast('切换码率失败：' + String(err || '未知错误'));
                };
                var opsAuto = [];
                if (typeof Bridge.saveStreamPrefs === 'function') {
                  opsAuto.push(
                    Bridge.saveStreamPrefs({
                      bitratePreset: 'auto',
                      bitrateBps: autoBps
                    })
                  );
                }
                if (state.realSessionActive && state.sessionLifecycleState === 'active') {
                  opsAuto.push(Bridge.sessionCommand({ type: 'set_bitrate', bps: autoBps }));
                }
                if (opsAuto.length > 0) {
                  Promise.all(opsAuto)
                    .then(function () {
                      toast('已切换码率：自动 (' + Math.round(autoBps / 1000000) + ' Mbps)');
                    })
                    .catch(revertAuto);
                } else {
                  toast('已切换码率：自动 (' + Math.round(autoBps / 1000000) + ' Mbps)');
                }
                return;
              }
            } else if (BITRATE_BPS[val]) {
              state.currentBitratePreset = val;
              state.lastAutoBitrateSentBps = 0;
              if (IS_TAURI) {
                var targetBps = BITRATE_BPS[val];
                var revertFixed = function (err) {
                  if (state.currentBitratePreset === val) {
                    syncBitrateMenuUi(prevPreset);
                  }
                  state.lastAutoBitrateSentBps = prevAutoBps;
                  toast('切换码率失败：' + String(err || '未知错误'));
                };
                var opsFixed = [];
                if (typeof Bridge.saveStreamPrefs === 'function') {
                  opsFixed.push(
                    Bridge.saveStreamPrefs({
                      bitratePreset: val,
                      bitrateBps: targetBps
                    })
                  );
                }
                if (state.realSessionActive && state.sessionLifecycleState === 'active') {
                  opsFixed.push(Bridge.sessionCommand({ type: 'set_bitrate', bps: targetBps }));
                }
                if (opsFixed.length > 0) {
                  Promise.all(opsFixed)
                    .then(function () {
                      toast('已切换码率');
                    })
                    .catch(revertFixed);
                } else {
                  toast('已切换码率');
                }
                return;
              }
            }
          }
          /* 浏览器预览码率切换：仅改勾选态 + Toast（§6 S3 / T21 U3） */
          toast('画质将在下次连接生效');
        });
      });
    }

    ctx.fn.recommendedAutoBitrateBps = recommendedAutoBitrateBps;
    ctx.fn.maybeSyncAutoBitrate = maybeSyncAutoBitrate;
    ctx.fn.syncBitrateMenuUi = syncBitrateMenuUi;
    ctx.fn.getAllFpsOptions = getAllFpsOptions;
    ctx.fn.syncFpsMenuLimits = syncFpsMenuLimits;
    ctx.fn.syncFpsMenuUi = syncFpsMenuUi;
    ctx.fn.effectiveCodec = effectiveCodec;
    ctx.fn.hostSupportsHevc = hostSupportsHevc;
    ctx.fn.canUseHevc = canUseHevc;
    ctx.fn.hostSupportsAv1 = hostSupportsAv1;
    ctx.fn.canUseAv1 = canUseAv1;
    ctx.fn.isWithinHighRefreshSweetSpot = isWithinHighRefreshSweetSpot;
    ctx.fn.selectRecommendedPreset = selectRecommendedPreset;
    ctx.fn.evaluateHighRefreshAdvisoryLocal = evaluateHighRefreshAdvisoryLocal;
    ctx.fn.formatRecommendedTarget = formatRecommendedTarget;
    ctx.fn.formatAdaptiveNoticeText = formatAdaptiveNoticeText;
    ctx.fn.formatHudResolution = formatHudResolution;
    ctx.fn.syncCodecMenuUi = syncCodecMenuUi;
    ctx.fn.syncStillRefinementUi = syncStillRefinementUi;
    ctx.fn.syncPeerStillRefinementFromHostVersion = syncPeerStillRefinementFromHostVersion;
    ctx.fn.applyStillRefinementEnabled = applyStillRefinementEnabled;
    ctx.fn.syncAdvisoryHints = syncAdvisoryHints;
    ctx.fn.buildHighRefreshSwitchToast = buildHighRefreshSwitchToast;
  }

  ns.initQuality = initQuality;
})();
