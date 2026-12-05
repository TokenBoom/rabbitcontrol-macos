/* session-cursor.js —— WindowServer CSS/DOM 硬件光标位图缓存、2x Retina 适配与可见性同步 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  function initCursor(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var peripheralsState = state.peripheralsState;

    /* ── 外设：鼠标模式 & 光标可见性（WindowServer CSS/DOM 硬件光标层） ── */
    var MAX_CURSOR_CACHE_ENTRIES = 64;
    var cursorShapeCache = new Map();
    var preloadingCursorKeys = new Set();
    var cursorCacheEpoch = 0;
    var cursorRefreshRaf = 0;
    var cursorRefreshSeq = 0;
    var lastAppliedStageCursorRaw = '';
    var lastAppliedStageCursorReadback = '';
    var needsFirstPointerMoveCursorRefresh = false;
    var seenFirstCursorBitmap = false;
    var wasActiveCtrl = false;

    function applyStageCursor(val) {
      if (!dom.stage || !dom.stage.style) return;
      dom.stage.style.cursor = val;
      lastAppliedStageCursorRaw = val;
      lastAppliedStageCursorReadback = dom.stage.style.cursor || '';
    }

    function isStageCursorApplied(target) {
      if (!dom.stage || !dom.stage.style) return false;
      var cur = dom.stage.style.cursor || '';
      if (cur === target) return true;
      return (
        target !== '' &&
        lastAppliedStageCursorRaw === target &&
        cur === lastAppliedStageCursorReadback
      );
    }

    function cancelCursorRefreshRaf() {
      cursorRefreshSeq += 1;
      if (cursorRefreshRaf && typeof window.cancelAnimationFrame === 'function') {
        window.cancelAnimationFrame(cursorRefreshRaf);
      }
      cursorRefreshRaf = 0;
    }

    function storeCachedCursorShape(key, cssVal) {
      if (cursorShapeCache.has(key)) {
        cursorShapeCache.delete(key);
      }
      while (cursorShapeCache.size >= MAX_CURSOR_CACHE_ENTRIES) {
        var oldest = cursorShapeCache.keys().next().value;
        if (oldest === undefined) break;
        cursorShapeCache.delete(oldest);
      }
      cursorShapeCache.set(key, cssVal);
    }

    function decodeBase64Bytes(b64) {
      if (typeof atob !== 'function') return null;
      try {
        var bin = atob(b64);
        var out = new Uint8ClampedArray(bin.length);
        for (var i = 0; i < bin.length; i++) {
          out[i] = bin.charCodeAt(i);
        }
        return out;
      } catch (_err) {
        return null;
      }
    }

    function cursorCacheKey(cs) {
      var scalePct = Math.round(Number(cs && cs.scalePct) || 0);
      return String(cs.shapeId) + ':' + String(scalePct);
    }

    function cacheCursorShapeIfReady(cs) {
      if (!cs || !cs.hasCustomShape || !cs.shapeId) return;
      var key = cursorCacheKey(cs);
      if (cursorShapeCache.has(key)) {
        storeCachedCursorShape(key, cursorShapeCache.get(key));
        return;
      }
      if (preloadingCursorKeys.has(key)) return;
      if (typeof cs.rgbaB64 !== 'string' || !cs.rgbaB64 || !(cs.width > 0) || !(cs.height > 0)) {
        return;
      }
      var w = Math.round(Number(cs.width));
      var h = Math.round(Number(cs.height));
      if (!(w > 0 && h > 0 && w <= 512 && h <= 512)) return;
      var bytes = decodeBase64Bytes(cs.rgbaB64);
      if (!bytes || bytes.length !== w * h * 4) return;
      var maxAlpha = 0;
      for (var p = 3; p < bytes.length; p += 4) {
        if (bytes[p] > maxAlpha) {
          maxAlpha = bytes[p];
          break;
        }
      }
      if (maxAlpha === 0) return;

      var srcCanvas = document.createElement('canvas');
      srcCanvas.width = w;
      srcCanvas.height = h;
      var srcCtx = typeof srcCanvas.getContext === 'function' ? srcCanvas.getContext('2d') : null;
      if (!srcCtx || typeof srcCtx.createImageData !== 'function') return;
      var imgData = srcCtx.createImageData(w, h);
      if (!imgData || !imgData.data) return;
      if (typeof imgData.data.set === 'function') {
        imgData.data.set(bytes);
      } else {
        for (var i = 0; i < bytes.length; i++) imgData.data[i] = bytes[i];
      }
      srcCtx.putImageData(imgData, 0, 0);

      var scalePct = Math.round(Number(cs.scalePct) || 0);
      var outW = w;
      var outH = h;
      var useRetina2x = false;
      if (scalePct >= 50 && scalePct <= 800) {
        var scale = scalePct / 100;
        outW = Math.max(1, Math.round(w / scale));
        outH = Math.max(1, Math.round(h / scale));
        // WebKit `-webkit-image-set` 要求 2x 位图严格为 1x 的精确 2 倍且 <= 128px 上限
        useRetina2x = scalePct === 200 && w % 2 === 0 && h % 2 === 0 && w <= 128 && h <= 128;
      } else if (w > 36 || h > 36) {
        // 兼容未升级的旧被控端（未携带 scale_pct / scale_pct == 0）：沿用原 >36px 启发式
        outW = Math.max(1, Math.round(w / 2));
        outH = Math.max(1, Math.round(h / 2));
      }

      var outCanvas = srcCanvas;
      if (outW !== w || outH !== h) {
        outCanvas = document.createElement('canvas');
        outCanvas.width = outW;
        outCanvas.height = outH;
        var outCtx = typeof outCanvas.getContext === 'function' ? outCanvas.getContext('2d') : null;
        if (!outCtx || typeof outCtx.drawImage !== 'function') return;
        outCtx.drawImage(srcCanvas, 0, 0, outW, outH);
      }

      var chx = Math.max(0, Math.min(outW - 1, Math.round((Number(cs.hotspotX) || 0) * (outW / w))));
      var chy = Math.max(0, Math.min(outH - 1, Math.round((Number(cs.hotspotY) || 0) * (outH / h))));
      var dataUrl1x = typeof outCanvas.toDataURL === 'function' ? outCanvas.toDataURL('image/png') : '';
      if (typeof dataUrl1x !== 'string' || dataUrl1x.indexOf('data:image/') !== 0) return;

      var dataUrl2x = '';
      if (useRetina2x) {
        dataUrl2x = typeof srcCanvas.toDataURL === 'function' ? srcCanvas.toDataURL('image/png') : '';
        if (typeof dataUrl2x !== 'string' || dataUrl2x.indexOf('data:image/') !== 0) {
          useRetina2x = false;
        }
      }

      var cssVal = useRetina2x
        ? '-webkit-image-set(url("' +
          dataUrl1x +
          '") 1x, url("' +
          dataUrl2x +
          '") 2x) ' +
          chx +
          ' ' +
          chy +
          ', url("' +
          dataUrl1x +
          '") ' +
          chx +
          ' ' +
          chy +
          ', auto'
        : 'url("' + dataUrl1x + '") ' + chx + ' ' + chy + ', auto';

      if (typeof Image === 'function') {
        var epoch = cursorCacheEpoch;
        preloadingCursorKeys.add(key);
        var urlsToLoad = useRetina2x ? [dataUrl1x, dataUrl2x] : [dataUrl1x];
        var remaining = urlsToLoad.length;
        var failed = false;
        urlsToLoad.forEach(function (srcUrl) {
          var img = new Image();
          img.onload = function () {
            if (failed || epoch !== cursorCacheEpoch) return;
            if (!(img.naturalWidth > 0)) {
              failed = true;
              preloadingCursorKeys.delete(key);
              return;
            }
            remaining -= 1;
            if (remaining === 0) {
              preloadingCursorKeys.delete(key);
              storeCachedCursorShape(key, cssVal);
              if (!seenFirstCursorBitmap) {
                seenFirstCursorBitmap = true;
                needsFirstPointerMoveCursorRefresh = true;
              }
              syncCursorVisibility(true);
            }
          };
          img.onerror = function () {
            if (failed || epoch !== cursorCacheEpoch) return;
            failed = true;
            preloadingCursorKeys.delete(key);
          };
          img.src = srcUrl;
        });
      } else {
        storeCachedCursorShape(key, cssVal);
        if (!seenFirstCursorBitmap) {
          seenFirstCursorBitmap = true;
          needsFirstPointerMoveCursorRefresh = true;
        }
      }
    }

    function clearCursorShapeCache() {
      cursorCacheEpoch += 1;
      cursorShapeCache.clear();
      preloadingCursorKeys.clear();
      lastAppliedStageCursorRaw = '';
      lastAppliedStageCursorReadback = '';
      seenFirstCursorBitmap = false;
      needsFirstPointerMoveCursorRefresh = false;
      wasActiveCtrl = false;
      cancelCursorRefreshRaf();
    }

    function syncCursorVisibility(forceRefresh) {
      var mm = peripheralsState.mouseMode || 'smart';
      var activeCtrl = Boolean(
        state.realSessionActive && state.sessionLifecycleState === 'active' && !state.watchMode
      );
      if (activeCtrl && !wasActiveCtrl) {
        wasActiveCtrl = true;
        needsFirstPointerMoveCursorRefresh = true;
      } else if (!activeCtrl) {
        wasActiveCtrl = false;
      }
      var cs = state.cursorShapeState || { visible: true, hasCustomShape: false, shapeId: 0 };
      var remoteCursor = mm === 'remote';
      var hideDom = false;
      var stageCursor = '';
      if (remoteCursor) {
        hideDom = true;
      } else if (mm === 'smart' && activeCtrl) {
        if (cs.visible !== false && cs.hasCustomShape && cs.shapeId) {
          var cachedCss = cursorShapeCache.get(cursorCacheKey(cs));
          if (cachedCss) {
            stageCursor = cachedCss;
          }
        }
      }
      if (dom.stage && dom.stage.style) {
        var alreadyApplied = isStageCursorApplied(stageCursor);
        if (forceRefresh === true && stageCursor && alreadyApplied) {
          cancelCursorRefreshRaf();
          var expectedSeq = cursorRefreshSeq;
          var targetCursor = stageCursor;
          if (typeof window.requestAnimationFrame === 'function') {
            applyStageCursor('default');
            cursorRefreshRaf = window.requestAnimationFrame(function () {
              cursorRefreshRaf = 0;
              if (cursorRefreshSeq !== expectedSeq) return;
              cursorRefreshRaf = window.requestAnimationFrame(function () {
                cursorRefreshRaf = 0;
                if (cursorRefreshSeq !== expectedSeq) return;
                applyStageCursor(targetCursor);
              });
            });
          } else {
            applyStageCursor('');
            applyStageCursor(targetCursor);
          }
        } else if (forceRefresh === true || !alreadyApplied) {
          cancelCursorRefreshRaf();
          applyStageCursor(stageCursor);
        }
      }
      dom.stage.classList.toggle('is-remote-cursor', remoteCursor);
      dom.stage.classList.toggle('is-cursor-hidden', hideDom);
      dom.stage.classList.toggle('is-smart-cursor', mm === 'smart');
      dom.stage.classList.toggle('is-local-cursor', mm === 'local');
    }

    function handleStageFirstHoverCursorRefresh() {
      if (!needsFirstPointerMoveCursorRefresh) return;
      needsFirstPointerMoveCursorRefresh = false;
      syncCursorVisibility(true);
    }

    if (dom.stage && typeof dom.stage.addEventListener === 'function') {
      dom.stage.addEventListener('pointerenter', function () {
        needsFirstPointerMoveCursorRefresh = false;
        syncCursorVisibility(true);
      });
      dom.stage.addEventListener('pointermove', handleStageFirstHoverCursorRefresh);
      dom.stage.addEventListener('mouseover', handleStageFirstHoverCursorRefresh);
    }
    if (typeof window.addEventListener === 'function') {
      window.addEventListener('focus', function () {
        syncCursorVisibility(true);
      });
    }

    function onCursorShapeState(cs) {
      cacheCursorShapeIfReady(cs);
      syncCursorVisibility();
    }

    ctx.fn.onCursorShapeState = onCursorShapeState;
    ctx.fn.clearCursorShapeCache = clearCursorShapeCache;
    ctx.fn.syncCursorVisibility = syncCursorVisibility;
  }

  ns.initCursor = initCursor;
})();
