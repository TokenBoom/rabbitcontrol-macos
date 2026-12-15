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

    var STILL_REFINE_DEFAULT_OFF_BITRATE_BPS = 30000000;

    function defaultStillRefinementForBitrate(bps) {
      return Number(bps) < STILL_REFINE_DEFAULT_OFF_BITRATE_BPS;
    }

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
      var prevStill = Boolean(state.stillRefinementEnabled);
      var syncStill = !state.stillRefinementUserOverride;
      var nextStill = syncStill ? defaultStillRefinementForBitrate(bps) : prevStill;
      var forceResync = syncStill && Boolean(state.stillRefinementNeedsResync);
      var stillChanged = syncStill && nextStill !== prevStill;
      var shouldSendStill = stillChanged || forceResync;
      var opSeq = state.stillRefinementOpSeq;
      var ops = [Bridge.sessionCommand({ type: 'set_bitrate', bps: bps })];
      if (syncStill) {
        state.stillRefinementOpSeq += 1;
        opSeq = state.stillRefinementOpSeq;
      }
      if (shouldSendStill) {
        state.stillRefinementEnabled = nextStill;
        state.stillRefinementNeedsResync = false;
        syncStillRefinementUi();
        ops.push(
          Bridge.sessionCommand({
            type: 'set_still_refinement_enabled',
            enabled: nextStill
          })
        );
      }
      Promise.all(ops).catch(function () {
        if (state.lastAutoBitrateSentBps === bps) {
          state.lastAutoBitrateSentBps = 0;
        }
        if (
          shouldSendStill &&
          !state.stillRefinementUserOverride &&
          state.stillRefinementOpSeq === opSeq
        ) {
          state.stillRefinementEnabled = prevStill;
          state.stillRefinementNeedsResync = forceResync;
          syncStillRefinementUi();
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

    var BASE_FPS_PRESETS = [30, 60, 90, 120, 144];

    function buildFpsOptions(maxFps) {
      var raw = Number(maxFps);
      var cap = isFinite(raw) && raw > 0 ? Math.round(raw) : 0;
      if (!(cap > 0)) {
        return BASE_FPS_PRESETS.slice()
          .sort(function (a, b) {
            return b - a;
          })
          .map(function (v) {
            return { fps: v, isNative: false };
          });
      }
      var values = BASE_FPS_PRESETS.filter(function (v) {
        return v <= cap;
      });
      if (values.indexOf(cap) === -1) {
        values.push(cap);
      }
      values.sort(function (a, b) {
        return b - a;
      });
      return values.map(function (v) {
        return { fps: v, isNative: v === cap };
      });
    }

    function getAllFpsOptions() {
      var host = dom.fpsOptionsListEl || dom.qualityEl;
      if (!host) return [];
      return Array.prototype.slice.call(
        host.querySelectorAll('.sn-submenu__item[data-group="fps"]')
      );
    }

    function syncFpsMenuUi(fps) {
      var fpsOpts = getAllFpsOptions();
      if (!fpsOpts.length) return;
      var target = Number(fps);
      if (!isFinite(target) || target <= 0) {
        target = Number(streamState.fps) || 60;
      }
      var matchedOpt = null;
      var closestOpt = null;
      var closestDiff = Infinity;
      var closestVal = Infinity;
      fpsOpts.forEach(function (opt) {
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
    }

    function renderFpsMenuOptions() {
      if (!dom.fpsOptionsListEl) return;
      while (dom.fpsOptionsListEl.firstChild) {
        dom.fpsOptionsListEl.removeChild(dom.fpsOptionsListEl.firstChild);
      }
      var items = buildFpsOptions(streamState.maxFps);
      items.forEach(function (item) {
        var btn = document.createElement('button');
        btn.setAttribute('type', 'button');
        btn.setAttribute('class', 'sn-submenu__item');
        btn.setAttribute('role', 'menuitemradio');
        btn.setAttribute('data-group', 'fps');
        btn.setAttribute('data-value', String(item.fps));
        btn.setAttribute('aria-checked', 'false');

        var ck = document.createElement('span');
        ck.setAttribute('class', 'sn-check');
        ck.hidden = true;
        ck.appendChild(ns.createSvgIcon('i-check', 14));
        btn.appendChild(ck);

        var label = document.createElement('span');
        label.setAttribute('class', 'sn-res-label');
        label.textContent = item.fps + ' 帧';
        btn.appendChild(label);

        if (item.isNative) {
          var badge = document.createElement('span');
          badge.setAttribute('class', 'sn-res-badge');
          badge.textContent = '屏幕原生';
          btn.appendChild(badge);
        }

        dom.fpsOptionsListEl.appendChild(btn);
      });
      syncFpsMenuUi(streamState.fps);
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

    function formatHudResolutionLines(resText, snap) {
      var clean = String(resText || '').trim();
      if (!clean) return { line1: '', line2: '' };
      var hasSnapDisplay =
        snap && Number(snap.display_width) > 0 && Number(snap.display_height) > 0;
      var dispW = hasSnapDisplay ? Number(snap.display_width) : streamState.displayWidth;
      var dispH = hasSnapDisplay ? Number(snap.display_height) : streamState.displayHeight;
      var dispHidpi = hasSnapDisplay ? Boolean(snap.display_hidpi) : streamState.displayHidpi;
      var tag = ns.formatCodecHudTag(streamState.codec);

      if (snap && snap.resolution_label && (hasSnapDisplay || streamState.displayWidth === 0)) {
        var lbl = String(snap.resolution_label).trim();
        var hidpiMatch = lbl.match(
          /^(\d+)\s*[x×]\s*(\d+)\s+HiDPI\s*\((\d+)\s*[x×]\s*(\d+)\)$/i
        );
        if (hidpiMatch) {
          var physText = hidpiMatch[3] + '×' + hidpiMatch[4];
          return {
            line1: hidpiMatch[1] + '×' + hidpiMatch[2] + ' HiDPI',
            line2: tag ? physText + ' · ' + tag : physText
          };
        }
        var simpleLblMatch = lbl.match(/^(\d+)\s*[x×]\s*(\d+)$/i);
        var simpleLbl = simpleLblMatch ? simpleLblMatch[1] + '×' + simpleLblMatch[2] : lbl || clean;
        return {
          line1: tag ? simpleLbl + ' · ' + tag : simpleLbl,
          line2: ''
        };
      }

      var m = clean.match(/^(\d+)\s*[x×]\s*(\d+)$/i);
      if (m) {
        var sw = Number(m[1]);
        var sh = Number(m[2]);
        if (dispHidpi && dispW > 0 && dispH > 0 && (dispW !== sw || dispH !== sh)) {
          var phys = sw + '×' + sh;
          return {
            line1: dispW + '×' + dispH + ' HiDPI',
            line2: tag ? phys + ' · ' + tag : phys
          };
        }
        var single = sw + '×' + sh;
        return {
          line1: tag ? single + ' · ' + tag : single,
          line2: ''
        };
      }
      return {
        line1: tag ? clean + ' · ' + tag : clean,
        line2: ''
      };
    }

    function formatHudResolution(resText, snap) {
      var lines = formatHudResolutionLines(resText, snap);
      return lines.line2 ? lines.line1 + ' ' + lines.line2 : lines.line1;
    }

    function applyHudResolutionRows(resText, snap) {
      if (dom.hudRows.length < 8) return;
      var lines = formatHudResolutionLines(resText, snap);
      dom.hudRows[7].textContent = lines.line1;
      if (dom.hudRows.length >= 9) {
        if (lines.line2) {
          dom.hudRows[8].textContent = lines.line2;
          dom.hudRows[8].hidden = false;
        } else {
          dom.hudRows[8].textContent = '';
          dom.hudRows[8].hidden = true;
        }
      }
    }

    function syncCodecMenuUi() {
      if (typeof ctx.fn.syncCodecMenuUi === 'function' && ctx.fn.syncCodecMenuUi !== syncCodecMenuUi) {
        ctx.fn.syncCodecMenuUi();
      }
    }

    function syncStillRefinementUi() {
      var on = Boolean(state.stillRefinementEnabled);
      var pausedByGameMode = state.codecSelectionPref === 'ultra_low_latency';
      var unsupportedByPeer = state.peerSupportsStillRefinement === false;
      if (dom.stillRefinementBtn) {
        dom.stillRefinementBtn.setAttribute('aria-checked', on ? 'true' : 'false');
        dom.stillRefinementBtn.setAttribute('aria-disabled', pausedByGameMode ? 'true' : 'false');
        dom.stillRefinementBtn.classList.toggle('is-disabled', pausedByGameMode);
        dom.stillRefinementBtn.classList.toggle(
          'is-peer-unsupported',
          !pausedByGameMode && unsupportedByPeer
        );
        dom.stillRefinementBtn.title = pausedByGameMode
          ? '游戏模式已自动暂停静止画面无损文字锐化，切回自动均衡或办公清晰后恢复'
          : unsupportedByPeer
            ? '当前被控端暂不支持静止画面无损文字锐化；开关偏好仍会保留并在连接支持的设备时生效'
            : '画面静止约 0.5 秒后无损锐化模糊文字与细节（静态零额外编码开销）';
        var ck = dom.stillRefinementBtn.querySelector('.sn-check');
        if (ck) ck.hidden = !on;
      }
      if (dom.stillRefinementStatusEl) {
        if (pausedByGameMode) {
          dom.stillRefinementStatusEl.textContent = '游戏模式已暂停';
          dom.stillRefinementStatusEl.hidden = false;
        } else if (unsupportedByPeer) {
          dom.stillRefinementStatusEl.textContent = '对端暂不支持';
          dom.stillRefinementStatusEl.hidden = false;
        } else {
          dom.stillRefinementStatusEl.textContent = '对端暂不支持';
          dom.stillRefinementStatusEl.hidden = true;
        }
      }
    }

    function syncCodecPrefUi(pref) {
      var mode = ns.normalizeCodecPref(pref != null ? pref : state.codecSelectionPref);
      state.codecSelectionPref = mode;
      if (dom.codecPrefSegEl) {
        var btns = Array.prototype.slice.call(
          dom.codecPrefSegEl.querySelectorAll('[data-codec-pref]')
        );
        btns.forEach(function (btn) {
          var active = btn.getAttribute('data-codec-pref') === mode;
          btn.classList.toggle('is-active', active);
          btn.setAttribute('aria-checked', active ? 'true' : 'false');
        });
      }
      if (dom.codecPrefHintEl) {
        dom.codecPrefHintEl.textContent =
          ns.CODEC_PREF_HINTS[mode] || ns.CODEC_PREF_HINTS.auto;
      }
      syncStillRefinementUi();
    }

    function switchCodecPref(rawPref) {
      var next = ns.normalizeCodecPref(rawPref);
      if (state.codecPrefBusy) return;
      if (next === state.codecSelectionPref) {
        syncCodecPrefUi(next);
        return;
      }
      var prev = state.codecSelectionPref;
      var label = ns.CODEC_PREF_LABELS[next] || next;
      syncCodecPrefUi(next);
      if (!IS_TAURI || typeof Bridge.setSessionCodecPref !== 'function') {
        toast('已切换画质模式：' + label);
        return;
      }
      state.codecPrefBusy = true;
      Bridge.setSessionCodecPref(next)
        .then(function (saved) {
          state.codecPrefBusy = false;
          var actual = ns.normalizeCodecPref(saved || next);
          syncCodecPrefUi(actual);
          toast('已切换画质模式：' + (ns.CODEC_PREF_LABELS[actual] || actual));
        })
        .catch(function (err) {
          state.codecPrefBusy = false;
          syncCodecPrefUi(prev);
          toast('切换画质模式失败：' + String(err || '未知错误'));
        });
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
      var prevOverride = Boolean(state.stillRefinementUserOverride);
      var next = Boolean(enabled);
      state.stillRefinementOpSeq += 1;
      var opSeq = state.stillRefinementOpSeq;
      state.stillRefinementEnabled = next;
      state.stillRefinementNeedsResync = false;
      if (persist !== false) {
        state.stillRefinementUserOverride = true;
      }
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
              if (state.stillRefinementOpSeq === opSeq) {
                state.stillRefinementEnabled = prev;
                if (persist !== false) {
                  state.stillRefinementUserOverride = prevOverride;
                }
                syncStillRefinementUi();
              }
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
      // 严禁在调帧率/分辨率时乐观篡改编码器或提前提示「已自动开启 HEVC」；真实编码切换仅以权威回执与出画为准。
      var adv = evaluateHighRefreshAdvisoryLocal(targetW, targetH, targetFps, prevCodec);
      var recText = formatRecommendedTarget(adv);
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

    function handleFpsOptionClick(opt) {
      var val = opt.getAttribute('data-value');
      var fpsNum = Number(val);
      if (!isFinite(fpsNum) || fpsNum <= 0) return;
      var prevFpsVal = streamState.fps;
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
      streamState.fps = fpsNum;
      syncFpsMenuUi(fpsNum);
      var fpsFeedback = buildHighRefreshSwitchToast(
        streamState.width,
        streamState.height,
        fpsNum,
        prevCodec,
        '已切换目标帧率至 ' + val + ' fps'
      );
      ctx.fn.renderAllResolutionLists();
      if (IS_TAURI) {
        if (typeof Bridge.saveStreamPrefs === 'function') {
          Bridge.saveStreamPrefs({ fps: fpsNum }).catch(function () {});
        }
        Bridge.sessionCommand({
          type: 'set_stream_params',
          width: 0,
          height: 0,
          fps: fpsNum
        }).catch(function (err) {
          if (state.streamConfigVersion !== reqVersion) {
            toast('切换帧率失败：' + String(err || '未知错误'));
            return;
          }
          streamState.fps = prevFpsVal;
          streamState.adaptiveReason = prevAdaptiveReason;
          streamState.requestedWidth = prevRequestedWidth;
          streamState.requestedHeight = prevRequestedHeight;
          streamState.requestedFps = prevRequestedFps;
          state.lastAdaptiveNoticeKey = prevLastAdaptiveNoticeKey;
          syncFpsMenuUi(prevFpsVal);
          syncCodecMenuUi();
          ctx.fn.renderAllResolutionLists();
          if (dom.hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
            applyHudResolutionRows(streamState.width + 'x' + streamState.height);
          }
          if (typeof ctx.fn.renderNetDetailPopover === 'function') {
            ctx.fn.renderNetDetailPopover();
          }
          toast('切换帧率失败：' + String(err || '未知错误'));
        });
      }
      toast(fpsFeedback.text || '已切换目标帧率至 ' + val + ' fps');
    }

    /* ── 画质子菜单（码率 / 动态帧率 / 画质模式 / 视频编码器 / 文字锐化）事件绑定 ── */
    if (dom.qualityEl) {
      Array.prototype.forEach.call(
        dom.qualityEl.querySelectorAll('.sn-submenu__item, .sn-submenu__block'),
        function (item) {
          item.addEventListener('pointerenter', function () {
            ctx.fn.scheduleNestedClose();
          });
        }
      );
      if (dom.fpsOptionsListEl) {
        dom.fpsOptionsListEl.addEventListener('pointerenter', function () {
          ctx.fn.scheduleNestedClose();
        });
        dom.fpsOptionsListEl.addEventListener('click', function (e) {
          var target = e && e.target;
          var opt = null;
          var cur = target;
          while (cur && cur !== dom.fpsOptionsListEl) {
            if (
              cur.classList &&
              cur.classList.contains('sn-submenu__item') &&
              cur.getAttribute('data-group') === 'fps'
            ) {
              opt = cur;
              break;
            }
            cur = cur.parentNode;
          }
          if (!opt || !dom.fpsOptionsListEl.contains(opt)) return;
          handleFpsOptionClick(opt);
        });
      }
      if (dom.codecPrefSegEl) {
        Array.prototype.forEach.call(
          dom.codecPrefSegEl.querySelectorAll('[data-codec-pref]'),
          function (btn) {
            btn.addEventListener('click', function (e) {
              e.preventDefault();
              switchCodecPref(btn.getAttribute('data-codec-pref'));
            });
          }
        );
      }
      if (dom.stillRefinementBtn) {
        dom.stillRefinementBtn.addEventListener('click', function (e) {
          e.preventDefault();
          if (state.codecSelectionPref === 'ultra_low_latency') {
            toast('游戏模式已暂停静止画面无损文字锐化，切回其他画质模式后恢复');
            return;
          }
          applyStillRefinementEnabled(!state.stillRefinementEnabled, true, true);
        });
      }
      var options = Array.prototype.slice
        .call(dom.qualityEl.querySelectorAll('.sn-submenu__item[data-group]'))
        .filter(function (opt) {
          var g = opt.getAttribute('data-group');
          return g !== 'fps' && g !== 'codec';
        });
      options.forEach(function (opt) {
        opt.addEventListener('click', function () {
          var group = opt.getAttribute('data-group');
          var val = opt.getAttribute('data-value');
          if (!group) return;
          if (opt.getAttribute('aria-disabled') === 'true') {
            return;
          }
          options.forEach(function (other) {
            if (other.getAttribute('data-group') !== group) return;
            var checked = other === opt;
            other.setAttribute('aria-checked', checked ? 'true' : 'false');
            var check = other.querySelector('.sn-check');
            if (check) check.hidden = !checked;
          });
          if (group === 'bitrate') {
            var prevPreset = state.currentBitratePreset || 'auto';
            var prevAutoBps = state.lastAutoBitrateSentBps || 0;
            var prevStill = Boolean(state.stillRefinementEnabled);
            var syncStill = !state.stillRefinementUserOverride;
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
                var nextAutoStill = syncStill
                  ? defaultStillRefinementForBitrate(autoBps)
                  : prevStill;
                var autoStillChanged = syncStill && (nextAutoStill !== prevStill || Boolean(state.stillRefinementNeedsResync));
                var prevAutoNeedsResync = Boolean(state.stillRefinementNeedsResync);
                var autoOpSeq = state.stillRefinementOpSeq;
                if (syncStill) {
                  state.stillRefinementOpSeq += 1;
                  autoOpSeq = state.stillRefinementOpSeq;
                  state.stillRefinementNeedsResync = false;
                }
                state.lastAutoBitrateSentBps = autoBps;
                var revertAuto = function (err) {
                  if (state.currentBitratePreset === 'auto') {
                    syncBitrateMenuUi(prevPreset);
                  }
                  state.lastAutoBitrateSentBps = prevAutoBps;
                  if (
                    autoStillChanged &&
                    !state.stillRefinementUserOverride &&
                    state.stillRefinementOpSeq === autoOpSeq
                  ) {
                    state.stillRefinementEnabled = prevStill;
                    state.stillRefinementNeedsResync = prevAutoNeedsResync;
                    syncStillRefinementUi();
                  }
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
                  if (autoStillChanged) {
                    opsAuto.push(
                      Bridge.sessionCommand({
                        type: 'set_still_refinement_enabled',
                        enabled: nextAutoStill
                      })
                    );
                  }
                }
                if (autoStillChanged) {
                  state.stillRefinementEnabled = nextAutoStill;
                  syncStillRefinementUi();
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
                var nextFixedStill = syncStill
                  ? defaultStillRefinementForBitrate(targetBps)
                  : prevStill;
                var fixedStillChanged = syncStill && (nextFixedStill !== prevStill || Boolean(state.stillRefinementNeedsResync));
                var prevFixedNeedsResync = Boolean(state.stillRefinementNeedsResync);
                var fixedOpSeq = state.stillRefinementOpSeq;
                if (syncStill) {
                  state.stillRefinementOpSeq += 1;
                  fixedOpSeq = state.stillRefinementOpSeq;
                  state.stillRefinementNeedsResync = false;
                }
                var revertFixed = function (err) {
                  if (state.currentBitratePreset === val) {
                    syncBitrateMenuUi(prevPreset);
                  }
                  state.lastAutoBitrateSentBps = prevAutoBps;
                  if (
                    fixedStillChanged &&
                    !state.stillRefinementUserOverride &&
                    state.stillRefinementOpSeq === fixedOpSeq
                  ) {
                    state.stillRefinementEnabled = prevStill;
                    state.stillRefinementNeedsResync = prevFixedNeedsResync;
                    syncStillRefinementUi();
                  }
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
                  if (fixedStillChanged) {
                    opsFixed.push(
                      Bridge.sessionCommand({
                        type: 'set_still_refinement_enabled',
                        enabled: nextFixedStill
                      })
                    );
                  }
                }
                if (fixedStillChanged) {
                  state.stillRefinementEnabled = nextFixedStill;
                  syncStillRefinementUi();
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

    renderFpsMenuOptions();
    syncCodecPrefUi(state.codecSelectionPref);

    ctx.fn.recommendedAutoBitrateBps = recommendedAutoBitrateBps;
    ctx.fn.maybeSyncAutoBitrate = maybeSyncAutoBitrate;
    ctx.fn.syncBitrateMenuUi = syncBitrateMenuUi;
    ctx.fn.buildFpsOptions = buildFpsOptions;
    ctx.fn.getAllFpsOptions = getAllFpsOptions;
    ctx.fn.renderFpsMenuOptions = renderFpsMenuOptions;
    ctx.fn.syncFpsMenuUi = syncFpsMenuUi;
    ctx.fn.syncCodecPrefUi = syncCodecPrefUi;
    ctx.fn.switchCodecPref = switchCodecPref;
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
    ctx.fn.formatHudResolutionLines = formatHudResolutionLines;
    ctx.fn.formatHudResolution = formatHudResolution;
    ctx.fn.applyHudResolutionRows = applyHudResolutionRows;
    ctx.fn.syncCodecMenuUi = ctx.fn.syncCodecMenuUi || syncCodecMenuUi;
    function resetStillRefinementForNewSession(isInPlaceReconnect) {
      if (
        !state.prefsLoaded ||
        state.stillRefinementUserOverride ||
        state.currentBitratePreset !== 'auto'
      ) {
        return;
      }
      state.stillRefinementOpSeq += 1;
      if (isInPlaceReconnect) {
        state.stillRefinementNeedsResync = true;
      } else {
        state.stillRefinementEnabled = true;
        state.stillRefinementNeedsResync = false;
        syncStillRefinementUi();
      }
    }

    function hydrateStillRefinementFromPrefs(prefs) {
      if (state.stillRefinementOpSeq !== 0) return;
      state.stillRefinementUserOverride =
        typeof prefs.stillRefinementUserOverride === 'boolean'
          ? prefs.stillRefinementUserOverride
          : prefs.stillRefinementEnabled === false;
      state.stillRefinementEnabled = prefs.stillRefinementEnabled !== false;
      syncStillRefinementUi();
    }

    function onStillRefinementPrefChanged(enabled) {
      if (typeof enabled !== 'boolean') return;
      state.stillRefinementOpSeq += 1;
      state.stillRefinementUserOverride = true;
      state.stillRefinementNeedsResync = false;
      state.stillRefinementEnabled = enabled;
      syncStillRefinementUi();
    }

    ctx.fn.syncStillRefinementUi = syncStillRefinementUi;
    ctx.fn.syncPeerStillRefinementFromHostVersion = syncPeerStillRefinementFromHostVersion;
    ctx.fn.applyStillRefinementEnabled = applyStillRefinementEnabled;
    ctx.fn.resetStillRefinementForNewSession = resetStillRefinementForNewSession;
    ctx.fn.hydrateStillRefinementFromPrefs = hydrateStillRefinementFromPrefs;
    ctx.fn.onStillRefinementPrefChanged = onStillRefinementPrefChanged;
    ctx.fn.syncAdvisoryHints = syncAdvisoryHints;
    ctx.fn.buildHighRefreshSwitchToast = buildHighRefreshSwitchToast;
  }

  ns.initQuality = initQuality;
})();
