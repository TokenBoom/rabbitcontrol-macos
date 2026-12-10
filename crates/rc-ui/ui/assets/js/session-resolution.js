/* session-resolution.js —— 分辨率预设列表/二级「更多」收起、多屏与虚拟屏切换、窗口去黑边 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  function initResolution(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var streamState = state.streamState;
    var displaysState = state.displaysState;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var toast = ns.toast;
    var PRIMARY_RESOLUTION_LIMIT = ns.PRIMARY_RESOLUTION_LIMIT;
    var COMMON_RES_TIERS = ns.COMMON_RES_TIERS;

    function isResolutionControlReady() {
      if (!IS_TAURI) return true;
      return Boolean(
        state.realSessionActive &&
          state.sessionLifecycleState === 'active' &&
          (state.seenNegotiated ||
            state.hasDisplayConfig ||
            (streamState.width > 0 && streamState.height > 0))
      );
    }

    function buildFallbackPresets(baseW, baseH) {
      var bw = Math.round(Number(baseW) || 0);
      var bh = Math.round(Number(baseH) || 0);
      if (!(bw > 0 && bh > 0)) return IS_TAURI ? [] : ns.DEFAULT_MOCK_PRESETS.slice();
      var scales = [1, 0.85, 0.72, 0.55];
      var seen = Object.create(null);
      var list = [];
      scales.forEach(function (scale, idx) {
        var w = idx === 0 ? bw : Math.max(2, Math.round((bw * scale) / 2) * 2);
        var h = idx === 0 ? bh : Math.max(2, Math.round((bh * scale) / 2) * 2);
        if (idx > 0 && (w < 640 || h < 360)) return;
        var key = w + 'x' + h;
        if (seen[key]) return;
        seen[key] = true;
        list.push({
          width: w,
          height: h,
          label: w + ' × ' + h,
          is_native: idx === 0
        });
      });
      return list;
    }

    function formatPresetLabel(preset, w, h) {
      var raw = preset && preset.label ? String(preset.label).trim() : '';
      if (!raw) {
        raw = w + ' × ' + h;
      }
      raw = raw.replace(/^原生\s+/, '').replace(/\s*[（(]\s*原生\s*[)）]\s*$/, '');
      if (preset && preset.is_hidpi && raw.indexOf('(HiDPI)') === -1) {
        raw += ' (HiDPI)';
      }
      return raw || w + ' × ' + h;
    }

    function isPresetActive(preset) {
      if (!preset) return false;
      var w = Number(preset.width) || 0;
      var h = Number(preset.height) || 0;
      if (!(w > 0 && h > 0)) return false;
      if (
        streamState.displayWidth > 0 &&
        streamState.displayHeight > 0 &&
        streamState.hasServerPresets
      ) {
        if (
          Math.abs(streamState.displayWidth - w) > 2 ||
          Math.abs(streamState.displayHeight - h) > 2
        ) {
          return false;
        }
        var presets = Array.isArray(streamState.presets) ? streamState.presets : [];
        var hasOppositeHidpi = presets.some(function (other) {
          if (!other) return false;
          var ow = Number(other.width) || 0;
          var oh = Number(other.height) || 0;
          return (
            Math.abs(ow - w) <= 2 &&
            Math.abs(oh - h) <= 2 &&
            Boolean(other.is_hidpi) !== Boolean(preset.is_hidpi)
          );
        });
        if (hasOppositeHidpi) {
          return Boolean(preset.is_hidpi) === Boolean(streamState.displayHidpi);
        }
        return true;
      }
      if (
        streamState.adaptiveReason === 'encode_overload_res' &&
        streamState.requestedWidth > 0 &&
        streamState.requestedHeight > 0 &&
        streamState.hasServerPresets
      ) {
        var presetsForReq = Array.isArray(streamState.presets) ? streamState.presets : [];
        var hasRequestedPreset = presetsForReq.some(function (other) {
          if (!other) return false;
          var ow = Number(other.width) || 0;
          var oh = Number(other.height) || 0;
          return (
            Math.abs(ow - streamState.requestedWidth) <= 2 &&
            Math.abs(oh - streamState.requestedHeight) <= 2
          );
        });
        if (hasRequestedPreset) {
          return (
            Math.abs(streamState.requestedWidth - w) <= 2 &&
            Math.abs(streamState.requestedHeight - h) <= 2
          );
        }
      }
      if (!(streamState.width > 0 && streamState.height > 0)) return false;
      return Math.abs(streamState.width - w) <= 2 && Math.abs(streamState.height - h) <= 2;
    }

    function findMatchingPreset(presets, target) {
      if (!Array.isArray(presets) || !target) return null;
      var exact = null;
      var near = null;
      presets.forEach(function (p) {
        var pw = Number(p && p.width);
        var ph = Number(p && p.height);
        if (!(pw > 0 && ph > 0)) return;
        if (pw === target.width && ph === target.height && !exact) {
          exact = { width: pw, height: ph };
        } else if (
          !near &&
          Math.abs(pw - target.width) <= 2 &&
          Math.abs(ph - target.height) <= 2
        ) {
          near = { width: pw, height: ph };
        }
      });
      return exact || near;
    }

    function maybeAutoApplySavedResolution() {
      /* 首次连接保持被控端当前原始分辨率，不自动套用历史全局分辨率偏好 */
      state.autoAppliedSavedRes = true;
    }

    function getMenuPresets() {
      if (IS_TAURI && !isResolutionControlReady()) {
        return [];
      }
      var list = Array.isArray(streamState.presets) ? streamState.presets.slice() : [];
      if (streamState.width > 0 && streamState.height > 0) {
        var hasActive = list.some(isPresetActive);
        if (!hasActive) {
          var useDisplayMode =
            streamState.displayWidth > 0 &&
            streamState.displayHeight > 0 &&
            streamState.hasServerPresets;
          var curW = useDisplayMode ? streamState.displayWidth : streamState.width;
          var curH = useDisplayMode ? streamState.displayHeight : streamState.height;
          var curHidpi = useDisplayMode ? Boolean(streamState.displayHidpi) : false;
          var matchesNative =
            streamState.nativeWidth > 0 &&
            streamState.nativeHeight > 0 &&
            Math.abs(curW - streamState.nativeWidth) <= 2 &&
            Math.abs(curH - streamState.nativeHeight) <= 2;
          var hasNativeInList = list.some(function (p) {
            return Boolean(p && p.is_native);
          });
          list.unshift({
            width: curW,
            height: curH,
            label: curW + ' × ' + curH + (curHidpi ? ' (HiDPI)' : ''),
            is_native: matchesNative || !hasNativeInList,
            is_hidpi: curHidpi,
            is_current_unlisted: true
          });
        }
      }
      return list;
    }

    function partitionPresetsForMenu(presets, primaryLimit) {
      var list = Array.isArray(presets) ? presets : [];
      var limit = Math.max(1, Number(primaryLimit) || PRIMARY_RESOLUTION_LIMIT);
      if (list.length <= limit) {
        var smallPrimary = list.slice();
        smallPrimary.sort(function (a, b) {
          if (Boolean(a.is_native) !== Boolean(b.is_native)) {
            return a.is_native ? -1 : 1;
          }
          if (Boolean(a.is_current_unlisted) !== Boolean(b.is_current_unlisted)) {
            return a.is_current_unlisted ? -1 : 1;
          }
          var dh = (Number(b.height) || 0) - (Number(a.height) || 0);
          if (dh !== 0) return dh;
          return (Number(b.width) || 0) - (Number(a.width) || 0);
        });
        return { primary: smallPrimary, rest: [] };
      }
      var chosen = new Array(list.length);
      var primary = [];
      function pick(idx) {
        if (primary.length < limit && idx >= 0 && idx < list.length && !chosen[idx]) {
          chosen[idx] = true;
          primary.push(list[idx]);
        }
      }
      var nativeIdx = -1;
      for (var i = 0; i < list.length; i += 1) {
        if (list[i] && list[i].is_native) {
          nativeIdx = i;
          break;
        }
      }
      if (nativeIdx < 0 && streamState.nativeWidth > 0 && streamState.nativeHeight > 0) {
        for (var ni = 0; ni < list.length; ni += 1) {
          var nw = Number(list[ni] && list[ni].width) || 0;
          var nh = Number(list[ni] && list[ni].height) || 0;
          if (
            Math.abs(nw - streamState.nativeWidth) <= 2 &&
            Math.abs(nh - streamState.nativeHeight) <= 2
          ) {
            nativeIdx = ni;
            break;
          }
        }
      }
      if (nativeIdx >= 0) pick(nativeIdx);

      for (var ui = 0; ui < list.length; ui += 1) {
        if (list[ui] && list[ui].is_current_unlisted) {
          pick(ui);
          break;
        }
      }

      var refW =
        (nativeIdx >= 0 && Number(list[nativeIdx].width)) ||
        Number(streamState.nativeWidth) ||
        Number(streamState.width) ||
        16;
      var refH =
        (nativeIdx >= 0 && Number(list[nativeIdx].height)) ||
        Number(streamState.nativeHeight) ||
        Number(streamState.height) ||
        9;
      var refAspect = refW > 0 && refH > 0 ? refW / refH : 16 / 9;

      for (var ti = 0; ti < COMMON_RES_TIERS.length && primary.length < limit; ti += 1) {
        var tier = COMMON_RES_TIERS[ti];
        var bestTierIdx = -1;
        var bestAspectDiff = Infinity;
        for (var ci = 0; ci < tier.length; ci += 1) {
          var cand = tier[ci];
          for (var li = 0; li < list.length; li += 1) {
            if (chosen[li] || !list[li]) continue;
            var pw = Number(list[li].width) || 0;
            var ph = Number(list[li].height) || 0;
            if (Math.abs(pw - cand.w) <= 2 && Math.abs(ph - cand.h) <= 2) {
              var aspectDiff = ph > 0 ? Math.abs(pw / ph - refAspect) : Infinity;
              if (aspectDiff < bestAspectDiff - 0.02) {
                bestAspectDiff = aspectDiff;
                bestTierIdx = li;
              }
              break;
            }
          }
        }
        if (bestTierIdx >= 0) pick(bestTierIdx);
      }

      var rec = ctx.fn.selectRecommendedPreset(
        list,
        streamState.fps,
        ctx.fn.effectiveCodec()
      );
      if (rec) {
        for (var k = 0; k < list.length; k += 1) {
          if (Number(list[k].width) === rec.width && Number(list[k].height) === rec.height) {
            pick(k);
            break;
          }
        }
      }

      var maxIdx = -1;
      var maxW = -1;
      var maxH = -1;
      for (var m = 0; m < list.length; m += 1) {
        var mw = Number(list[m] && list[m].width) || 0;
        var mh = Number(list[m] && list[m].height) || 0;
        if (mw > maxW || (mw === maxW && mh > maxH)) {
          maxW = mw;
          maxH = mh;
          maxIdx = m;
        }
      }
      if (maxIdx >= 0) pick(maxIdx);

      for (var hIdx = 0; hIdx < list.length && primary.length < limit; hIdx += 1) {
        if (list[hIdx] && list[hIdx].is_hidpi) pick(hIdx);
      }
      for (var fIdx = 0; fIdx < list.length && primary.length < limit; fIdx += 1) {
        pick(fIdx);
      }

      primary.sort(function (a, b) {
        if (Boolean(a.is_native) !== Boolean(b.is_native)) {
          return a.is_native ? -1 : 1;
        }
        if (Boolean(a.is_current_unlisted) !== Boolean(b.is_current_unlisted)) {
          return a.is_current_unlisted ? -1 : 1;
        }
        var dh = (Number(b.height) || 0) - (Number(a.height) || 0);
        if (dh !== 0) return dh;
        return (Number(b.width) || 0) - (Number(a.width) || 0);
      });

      var rest = [];
      for (var rIdx = 0; rIdx < list.length; rIdx += 1) {
        if (!chosen[rIdx]) rest.push(list[rIdx]);
      }
      rest.sort(function (a, b) {
        var dh = (Number(b.height) || 0) - (Number(a.height) || 0);
        if (dh !== 0) return dh;
        return (Number(b.width) || 0) - (Number(a.width) || 0);
      });
      return { primary: primary, rest: rest };
    }

    function selectResolutionPreset(w, h) {
      var targetW = Number(w);
      var targetH = Number(h);
      if (IS_TAURI && !isResolutionControlReady()) {
        toast('正在等待远端分辨率协商完成…');
        return;
      }
      if (!(isFinite(targetW) && isFinite(targetH) && targetW > 0 && targetH > 0)) {
        return;
      }
      var targetFps = Number(streamState.fps || 60);
      var prevWidth = streamState.width;
      var prevHeight = streamState.height;
      var prevDisplayWidth = streamState.displayWidth;
      var prevDisplayHeight = streamState.displayHeight;
      var prevDisplayHidpi = streamState.displayHidpi;
      var prevRawCodec = streamState.codec;
      var prevPreferred = state.preferredResolution;
      var prevAdaptiveReason = streamState.adaptiveReason;
      var prevRequestedWidth = streamState.requestedWidth;
      var prevRequestedHeight = streamState.requestedHeight;
      var prevRequestedFps = streamState.requestedFps;
      var prevLastAdaptiveNoticeKey = state.lastAdaptiveNoticeKey;
      var prevCodec = ctx.fn.effectiveCodec();
      state.streamConfigVersion += 1;
      var reqVersion = state.streamConfigVersion;
      var feedback = ctx.fn.buildHighRefreshSwitchToast(
        targetW,
        targetH,
        targetFps,
        prevCodec,
        '已切换至 ' + targetW + '×' + targetH
      );
      streamState.width = targetW;
      streamState.height = targetH;
      streamState.displayWidth = 0;
      streamState.displayHeight = 0;
      streamState.displayHidpi = false;
      streamState.adaptiveReason = null;
      streamState.requestedWidth = null;
      streamState.requestedHeight = null;
      streamState.requestedFps = null;
      state.lastAdaptiveNoticeKey = '';
      if (feedback.autoHevc) {
        streamState.codec = 'hevc';
        ctx.fn.syncCodecMenuUi();
        if (typeof ctx.fn.renderNetDetailPopover === 'function') {
          ctx.fn.renderNetDetailPopover();
        }
      }
      renderAllResolutionLists();
      ctx.fn.syncAdvisoryHints();
      if (dom.hudRows.length >= 8) {
        ctx.fn.applyHudResolutionRows(targetW + 'x' + targetH);
      }
      state.preferredResolution = { width: targetW, height: targetH };
      ctx.fn.closePopover();
      if (IS_TAURI) {
        if (typeof Bridge.saveStreamPrefs === 'function') {
          Bridge.saveStreamPrefs({
            resolutionWidth: targetW,
            resolutionHeight: targetH
          }).catch(function () {});
        }
        state.pendingUserResTarget = {
          width: targetW,
          height: targetH,
          suppressConfirmToast: Boolean(feedback.text)
        };
        Bridge.sessionCommand({
          type: 'set_stream_params',
          width: targetW,
          height: targetH,
          fps: targetFps
        }).catch(function (err) {
          if (state.streamConfigVersion !== reqVersion) {
            toast('切换分辨率失败：' + String(err || '未知错误'));
            return;
          }
          state.pendingUserResTarget = null;
          streamState.width = prevWidth;
          streamState.height = prevHeight;
          streamState.displayWidth = prevDisplayWidth;
          streamState.displayHeight = prevDisplayHeight;
          streamState.displayHidpi = prevDisplayHidpi;
          streamState.codec = prevRawCodec;
          streamState.adaptiveReason = prevAdaptiveReason;
          streamState.requestedWidth = prevRequestedWidth;
          streamState.requestedHeight = prevRequestedHeight;
          streamState.requestedFps = prevRequestedFps;
          state.lastAdaptiveNoticeKey = prevLastAdaptiveNoticeKey;
          state.preferredResolution = prevPreferred;
          ctx.fn.syncCodecMenuUi();
          renderAllResolutionLists();
          if (dom.hudRows.length >= 8 && prevWidth > 0 && prevHeight > 0) {
            ctx.fn.applyHudResolutionRows(prevWidth + 'x' + prevHeight);
          }
          if (typeof ctx.fn.renderNetDetailPopover === 'function') {
            ctx.fn.renderNetDetailPopover();
          }
          toast('切换分辨率失败：' + String(err || '未知错误'));
        });
        toast(feedback.text || '正在切换分辨率至 ' + targetW + '×' + targetH + '…');
      } else {
        toast(feedback.text || '已切换分辨率至 ' + targetW + '×' + targetH);
      }
    }

    function appendResolutionButton(container, preset, isNestedItem, recSweetSpot) {
      var w = Number(preset.width) || 0;
      var h = Number(preset.height) || 0;
      if (!(w > 0 && h > 0)) return;
      var isActive = isPresetActive(preset);

      var btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'sn-submenu__item';
      btn.setAttribute('role', 'menuitemradio');
      btn.setAttribute('aria-checked', isActive ? 'true' : 'false');
      btn.setAttribute('data-res-width', String(w));
      btn.setAttribute('data-res-height', String(h));

      var check = document.createElement('span');
      check.className = 'sn-check';
      check.hidden = !isActive;
      check.appendChild(ns.createSvgIcon('i-check', 14));
      btn.appendChild(check);

      var label = document.createElement('span');
      label.className = 'sn-res-label';
      label.textContent = formatPresetLabel(preset, w, h);
      btn.appendChild(label);

      var badgeText = '';
      var badgeClass = 'sn-res-badge';
      var curFps = Number(streamState.fps) || 0;
      var curCodec = ctx.fn.effectiveCodec();
      if (preset.is_native) {
        badgeText = '原生';
      } else if (curFps >= ns.HIGH_REFRESH_FPS_THRESHOLD) {
        if (
          recSweetSpot &&
          recSweetSpot.width === w &&
          recSweetSpot.height === h &&
          ctx.fn.isWithinHighRefreshSweetSpot(w, h, curFps, curCodec)
        ) {
          badgeText = '高刷推荐';
        } else if (!ctx.fn.isWithinHighRefreshSweetSpot(w, h, curFps, curCodec)) {
          badgeText =
            curCodec === 'h264' &&
            ctx.fn.canUseHevc() &&
            ctx.fn.isWithinHighRefreshSweetSpot(w, h, curFps, 'hevc')
              ? '建议 HEVC'
              : '高负载';
          badgeClass = 'sn-res-badge sn-res-badge--warn';
        }
      }
      if (badgeText) {
        var badge = document.createElement('span');
        badge.className = badgeClass;
        badge.textContent = badgeText;
        btn.appendChild(badge);
      }

      if (
        isActive &&
        streamState.adaptiveReason === 'encode_overload_res' &&
        streamState.width > 0 &&
        streamState.height > 0
      ) {
        var streamBadge = document.createElement('span');
        streamBadge.className = 'sn-res-badge sn-res-badge--warn sn-res-badge--adaptive';
        streamBadge.setAttribute('data-adaptive-stream-badge', 'true');
        if (badgeText) {
          streamBadge.style.marginLeft = '4px';
        }
        streamBadge.textContent = '流 ' + streamState.width + '×' + streamState.height;
        btn.appendChild(streamBadge);
      }

      if (!isNestedItem) {
        btn.addEventListener('pointerenter', function () {
          if (typeof ctx.fn.scheduleNestedClose === 'function') ctx.fn.scheduleNestedClose();
        });
      }
      btn.addEventListener('click', function (e) {
        e.preventDefault();
        selectResolutionPreset(w, h);
      });

      container.appendChild(btn);
    }

    function renderMoreResolutionList(presets, recSweetSpot) {
      if (!dom.screenMoreResListEl) return;
      while (dom.screenMoreResListEl.firstChild) {
        dom.screenMoreResListEl.removeChild(dom.screenMoreResListEl.firstChild);
      }
      presets.forEach(function (preset) {
        appendResolutionButton(dom.screenMoreResListEl, preset, true, recSweetSpot);
      });
    }

    function renderResolutionList(container) {
      if (!container) return;
      while (container.firstChild) {
        container.removeChild(container.firstChild);
      }
      var presets = getMenuPresets();
      if (IS_TAURI && (!isResolutionControlReady() || !presets.length)) {
        var emptyBtn = document.createElement('button');
        emptyBtn.type = 'button';
        emptyBtn.className = 'sn-submenu__item';
        emptyBtn.setAttribute('role', 'menuitem');
        emptyBtn.disabled = true;
        emptyBtn.setAttribute('aria-disabled', 'true');
        emptyBtn.textContent = '等待会话协商…';
        container.appendChild(emptyBtn);
        renderMoreResolutionList([], null);
        return;
      }
      var recSweetSpot = ctx.fn.selectRecommendedPreset(
        presets,
        streamState.fps,
        ctx.fn.effectiveCodec()
      );
      var split = partitionPresetsForMenu(presets, PRIMARY_RESOLUTION_LIMIT);
      var primary = split.primary;
      var rest = split.rest;
      if (!rest.length) {
        primary.forEach(function (preset) {
          appendResolutionButton(container, preset, false, recSweetSpot);
        });
        return;
      }

      primary.forEach(function (preset) {
        appendResolutionButton(container, preset, false, recSweetSpot);
      });

      var activeRestPreset = null;
      for (var ai = 0; ai < rest.length; ai += 1) {
        if (isPresetActive(rest[ai])) {
          activeRestPreset = rest[ai];
          break;
        }
      }
      var moreActive = Boolean(activeRestPreset);
      var moreBtn = document.createElement('button');
      moreBtn.type = 'button';
      moreBtn.className = 'sn-submenu__item';
      moreBtn.setAttribute('role', 'menuitem');
      moreBtn.setAttribute('aria-haspopup', 'menu');
      moreBtn.setAttribute('aria-expanded', 'false');

      var check = document.createElement('span');
      check.className = 'sn-check';
      check.hidden = !moreActive;
      check.appendChild(ns.createSvgIcon('i-check', 14));
      moreBtn.appendChild(check);

      var label = document.createElement('span');
      label.className = 'sn-res-label';
      label.textContent = '更多';
      moreBtn.appendChild(label);

      if (activeRestPreset) {
        var activeHint = document.createElement('span');
        activeHint.className = 'sn-menu__shortcut';
        activeHint.textContent =
          streamState.adaptiveReason === 'encode_overload_res' &&
          streamState.width > 0 &&
          streamState.height > 0
            ? '流 ' + streamState.width + '×' + streamState.height
            : Number(activeRestPreset.width) + '×' + Number(activeRestPreset.height);
        moreBtn.appendChild(activeHint);
      }

      var chevronWrap = document.createElement('span');
      chevronWrap.className = 'sn-menu__chevron';
      chevronWrap.appendChild(ns.createSvgIcon('i-chevron-right', 14));
      moreBtn.appendChild(chevronWrap);

      var openMore = function () {
        if (typeof ctx.fn.cancelNestedClose === 'function') ctx.fn.cancelNestedClose();
        renderMoreResolutionList(rest, recSweetSpot);
        if (typeof ctx.fn.openNestedMenu === 'function' && dom.screenMoreEl) {
          ctx.fn.openNestedMenu(moreBtn, dom.screenMoreEl);
        }
      };
      moreBtn.addEventListener('pointerenter', openMore);
      moreBtn.addEventListener('focus', openMore);
      moreBtn.addEventListener('click', function (e) {
        e.preventDefault();
        openMore();
      });

      container.appendChild(moreBtn);
    }

    function renderAllResolutionLists() {
      renderResolutionList(dom.screenMainResListEl);
      renderResolutionList(dom.screenResListEl);
      if (dom.screenMoreEl && !dom.screenMoreEl.hidden) {
        var presets = getMenuPresets();
        var recSweetSpot = ctx.fn.selectRecommendedPreset(
          presets,
          streamState.fps,
          ctx.fn.effectiveCodec()
        );
        var split = partitionPresetsForMenu(presets, PRIMARY_RESOLUTION_LIMIT);
        if (split.rest.length) {
          renderMoreResolutionList(split.rest, recSweetSpot);
        } else if (typeof ctx.fn.closeNestedMenu === 'function') {
          ctx.fn.closeNestedMenu();
        }
      }
      ctx.fn.syncAdvisoryHints();
    }

    function handleFitSessionWindow(e) {
      if (e) e.preventDefault();
      ctx.fn.closePopover();
      if (IS_TAURI && typeof Bridge.fitSessionWindow === 'function') {
        Bridge.fitSessionWindow()
          .then(function () {
            toast('已适配窗口比例，消除黑边');
          })
          .catch(function (err) {
            toast('适配窗口比例失败：' + String(err || '未知错误'));
          });
        return;
      }
      toast('已适配窗口比例，消除黑边');
    }

    /* ── 多屏选项卡 & 虚拟屏管理 ───────────────────────────────── */
    function requestSessionDisplaysOnce() {
      if (state.displaysRequested) return;
      if (IS_TAURI && typeof Bridge.listSessionDisplays === 'function') {
        state.displaysRequested = true;
        Bridge.listSessionDisplays().catch(function () {
          state.displaysRequested = false;
        });
      }
    }

    function renderDisplayTabs() {
      var list = Array.isArray(displaysState.displays) ? displaysState.displays : [];
      var canCycle = list.length > 1;
      if (dom.nextScreenMenuBtn) {
        dom.nextScreenMenuBtn.setAttribute('aria-disabled', canCycle ? 'false' : 'true');
        dom.nextScreenMenuBtn.title = canCycle
          ? '切换下一个屏幕 (⌥⌘N)'
          : '当前仅检测到 1 个显示器（可点击顶部 + 创建虚拟屏）';
      }
      if (!dom.screenTabsEl || !list.length) return;
      dom.screenTabsEl.textContent = '';
      var activeId = displaysState.activeDisplayId || list[0].id;
      list.forEach(function (disp) {
        var isActive = disp.id === activeId;
        var tab = document.createElement('div');
        tab.className = 'sn-screen-tab' + (isActive ? ' is-active' : '');
        tab.setAttribute('data-display-id', String(disp.id));
        tab.title = disp.name + (isActive ? ' — 右键切换分辨率' : ' — 点击切换至该屏');
        tab.appendChild(ns.createSvgIcon('i-monitor', 16));
        var txt = document.createElement('span');
        txt.className = 'sn-screen-tab__text';
        txt.textContent = disp.name;
        tab.appendChild(txt);

        if (disp.is_virtual) {
          var rmBtn = document.createElement('button');
          rmBtn.type = 'button';
          rmBtn.className = 'sn-screen-tab__close';
          rmBtn.title = '移除此虚拟屏';
          rmBtn.setAttribute('aria-label', '移除虚拟屏');
          rmBtn.textContent = '×';
          rmBtn.addEventListener('click', function (ev) {
            ev.stopPropagation();
            if (IS_TAURI && typeof Bridge.removeSessionVirtualDisplay === 'function') {
              Bridge.removeSessionVirtualDisplay(disp.id)
                .then(function () {
                  toast('正在移除虚拟屏…');
                })
                .catch(function (err) {
                  toast('移除虚拟屏失败：' + String(err || '未知错误'));
                });
            }
          });
          tab.appendChild(rmBtn);
        }

        tab.addEventListener('click', function () {
          if (isActive) {
            if (state.openPopover && state.openPopover.el === dom.screenResMenuEl) {
              ctx.fn.closePopover();
            }
            return;
          }
          if (IS_TAURI && typeof Bridge.switchSessionDisplay === 'function') {
            Bridge.switchSessionDisplay(disp.id)
              .then(function () {
                toast('正在切换至 ' + disp.name + '…');
              })
              .catch(function (err) {
                toast('切换屏幕失败：' + String(err || '未知错误'));
              });
          } else {
            displaysState.activeDisplayId = disp.id;
            renderDisplayTabs();
            toast('已切换至 ' + disp.name);
          }
        });

        tab.addEventListener('contextmenu', function (ev) {
          ev.preventDefault();
          ev.stopPropagation();
          if (isActive && dom.screenResMenuEl) {
            ctx.fn.openPopover(dom.screenResMenuEl, tab, 'left');
          }
        });

        dom.screenTabsEl.appendChild(tab);
        if (isActive && dom.screenItem) {
          var lbl = dom.screenItem.querySelector('.sn-menu__label');
          if (lbl) lbl.textContent = disp.name;
        }
      });
    }

    function switchToNextDisplay() {
      var list = Array.isArray(displaysState.displays) ? displaysState.displays : [];
      if (list.length < 2) {
        toast('当前仅检测到 1 个显示器，可点击顶部「+」创建虚拟屏');
        return;
      }
      var curIdx = 0;
      for (var i = 0; i < list.length; i += 1) {
        if (list[i].id === displaysState.activeDisplayId) {
          curIdx = i;
          break;
        }
      }
      var next = list[(curIdx + 1) % list.length];
      if (!next) return;
      if (IS_TAURI && typeof Bridge.switchSessionDisplay === 'function') {
        Bridge.switchSessionDisplay(next.id)
          .then(function () {
            toast('已切换至 ' + next.name);
          })
          .catch(function (err) {
            toast('切换屏幕失败：' + String(err || '未知错误'));
          });
      } else {
        displaysState.activeDisplayId = next.id;
        renderDisplayTabs();
        toast('已切换至 ' + next.name);
      }
    }

    if (dom.addScreenBtn) {
      dom.addScreenBtn.addEventListener('click', function (e) {
        e.preventDefault();
        if (state.watchMode) {
          toast('观看模式下无法创建虚拟屏');
          return;
        }
        if (IS_TAURI && typeof Bridge.createSessionVirtualDisplay === 'function') {
          dom.addScreenBtn.disabled = true;
          toast('正在创建虚拟屏…');
          Bridge.createSessionVirtualDisplay(1920, 1080, true)
            .catch(function (err) {
              toast('创建虚拟屏失败：' + String(err || '未知错误'));
            })
            .then(function () {
              window.setTimeout(function () {
                dom.addScreenBtn.disabled = false;
              }, 600);
            });
        } else {
          var nextId = 100 + displaysState.displays.length + 1;
          if (!displaysState.displays.length) {
            displaysState.displays.push({
              id: 1,
              name: ns.MOCK.screenName,
              width: 1512,
              height: 982,
              is_main: true,
              is_virtual: false
            });
          }
          displaysState.displays.push({
            id: nextId,
            name: '虚拟显示屏 ' + displaysState.displays.length,
            width: 1920,
            height: 1080,
            is_main: false,
            is_virtual: true
          });
          displaysState.activeDisplayId = nextId;
          renderDisplayTabs();
          toast('已创建虚拟屏（预览）');
        }
      });
    }

    /* ── 显示屏选项卡右键分辨率菜单（Item #5）──────────────────── */
    if (dom.screenTabEl && dom.screenResMenuEl) {
      dom.screenTabEl.addEventListener('contextmenu', function (e) {
        e.preventDefault();
        e.stopPropagation();
        ctx.fn.openPopover(dom.screenResMenuEl, dom.screenTabEl, 'left');
      });
      dom.screenTabEl.addEventListener('click', function () {
        if (state.openPopover && state.openPopover.el === dom.screenResMenuEl) {
          ctx.fn.closePopover();
        }
      });
    }

    if (dom.fitWindowBtn) {
      dom.fitWindowBtn.addEventListener('click', handleFitSessionWindow);
    }
    if (dom.tabFitWindowBtn) {
      dom.tabFitWindowBtn.addEventListener('pointerenter', function () {
        if (typeof ctx.fn.scheduleNestedClose === 'function') ctx.fn.scheduleNestedClose();
      });
      dom.tabFitWindowBtn.addEventListener('click', handleFitSessionWindow);
    }

    ctx.fn.buildFallbackPresets = buildFallbackPresets;
    ctx.fn.formatPresetLabel = formatPresetLabel;
    ctx.fn.isPresetActive = isPresetActive;
    ctx.fn.findMatchingPreset = findMatchingPreset;
    ctx.fn.maybeAutoApplySavedResolution = maybeAutoApplySavedResolution;
    ctx.fn.getMenuPresets = getMenuPresets;
    ctx.fn.partitionPresetsForMenu = partitionPresetsForMenu;
    ctx.fn.selectResolutionPreset = selectResolutionPreset;
    ctx.fn.appendResolutionButton = appendResolutionButton;
    ctx.fn.renderMoreResolutionList = renderMoreResolutionList;
    ctx.fn.renderResolutionList = renderResolutionList;
    ctx.fn.renderAllResolutionLists = renderAllResolutionLists;
    ctx.fn.handleFitSessionWindow = handleFitSessionWindow;
    ctx.fn.requestSessionDisplaysOnce = requestSessionDisplaysOnce;
    ctx.fn.renderDisplayTabs = renderDisplayTabs;
    ctx.fn.switchToNextDisplay = switchToNextDisplay;

    ctx.fn.syncCodecMenuUi();
    ctx.fn.syncFpsMenuUi(streamState.fps);
    renderAllResolutionLists();
  }

  ns.initResolution = initResolution;
})();
