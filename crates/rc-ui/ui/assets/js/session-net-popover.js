/* session-net-popover.js —— 顶部网络信号图标与 4 段式网络/媒体详情浮层 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  var SIGNAL_CLASSES = ['is-good', 'is-warn', 'is-poor', 'is-offline'];

  function computeSignalLevel(connected, disconnectedAfterConnect, rttMs, lossPct) {
    if (!connected) {
      return disconnectedAfterConnect ? 'poor' : 'offline';
    }
    var hasRtt = rttMs !== null && rttMs !== undefined && isFinite(Number(rttMs));
    var hasLoss = lossPct !== null && lossPct !== undefined && isFinite(Number(lossPct));
    var rtt = hasRtt ? Number(rttMs) : null;
    var loss = hasLoss ? Number(lossPct) : null;
    if ((rtt !== null && rtt > 100) || (loss !== null && loss > 3)) {
      return 'poor';
    }
    if ((rtt !== null && rtt >= 40) || (loss !== null && loss >= 1)) {
      return 'warn';
    }
    return 'good';
  }

  function formatEncryptedChannel(transport, mtlsActive) {
    var raw = String(transport || '').trim();
    if (!raw) return '--';
    var badge = ns.formatTransportBadge(raw);
    var lower = badge.toLowerCase();
    var suffix = mtlsActive === false ? ' (未加密)' : '';
    if (lower === 'mtls relay' || lower === 'tcp relay' || lower === 'relay') {
      return 'mTLS 中继';
    }
    if (lower === 'udp lan') {
      return 'UDP 局域网直连' + suffix;
    }
    if (lower === 'udp p2p') {
      return 'UDP P2P 直连' + suffix;
    }
    if (lower === 'tcp p2p') {
      return 'TCP P2P' + suffix;
    }
    return badge + suffix;
  }

  function inferDecoderHardware(backend) {
    var s = String(backend || '').trim().toLowerCase();
    if (!s || s === 'tools-only') return null;
    if (
      s.indexOf('fake') !== -1 ||
      s.indexOf('降级') !== -1 ||
      s.indexOf('openh264') !== -1 ||
      s.indexOf('software') !== -1 ||
      s.indexOf('sw') !== -1
    ) {
      return false;
    }
    if (
      s.indexOf('videotoolbox') !== -1 ||
      s.indexOf('metal') !== -1 ||
      s.indexOf('mediacodec') !== -1 ||
      s.indexOf('nvdec') !== -1 ||
      s.indexOf('vaapi') !== -1 ||
      s.indexOf('d3d11') !== -1 ||
      s.indexOf('hw') !== -1
    ) {
      return true;
    }
    return null;
  }

  function formatHwCodecLabel(encoderHardware, backend) {
    var enc =
      encoderHardware === true ? '硬编' : encoderHardware === false ? '软编' : null;
    var decHw = inferDecoderHardware(backend);
    var dec = decHw === true ? '硬解' : decHw === false ? '软解' : null;
    if (enc && dec) return enc + '/' + dec;
    if (enc) return enc + '/--';
    if (dec) return '--/' + dec;
    return '--';
  }

  function formatNetDetailCodec(codec) {
    var c = ns.normalizeCodec(codec);
    if (c === 'hevc') return 'H265';
    if (c === 'h264') return 'H264';
    if (c === 'av1') return 'AV1';
    return '--';
  }

  function formatClientVersion(appInfo) {
    if (!appInfo || !appInfo.version) return '--';
    var ver = String(appInfo.version).trim();
    if (!ver) return '--';
    var vStr = ver.charAt(0) === 'v' || ver.charAt(0) === 'V' ? ver : 'v' + ver;
    var os = String(appInfo.os || '').trim();
    return os ? os + ' ' + vStr : vStr;
  }

  function formatClientOs(appInfo) {
    if (!appInfo) return '--';
    var os = String(appInfo.os || '').trim();
    var arch = String(appInfo.arch || '').trim();
    if (os && arch) return os + ' (' + arch + ')';
    return os || arch || '--';
  }

  function applySignalClass(el, level) {
    if (!el || !el.classList) return;
    var target = 'is-' + level;
    for (var i = 0; i < SIGNAL_CLASSES.length; i += 1) {
      el.classList.toggle(SIGNAL_CLASSES[i], SIGNAL_CLASSES[i] === target);
    }
  }

  function initNetPopover(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var nd = state.netDetailState;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;

    var lastBarLevel = '';

    function isPopoverVisible() {
      return Boolean(dom.netDetailPopoverEl && !dom.netDetailPopoverEl.hidden);
    }

    function currentSignalLevel() {
      var disconnectedAfter =
        !nd.connected &&
        Boolean(state.seenAnyConnected) &&
        (state.sessionLifecycleState === 'ended' ||
          state.sessionLifecycleState === 'reconnecting');
      return computeSignalLevel(nd.connected, disconnectedAfter, nd.rttMs, nd.lossPct);
    }

    function syncSignalIcon() {
      var level = currentSignalLevel();
      if (level !== lastBarLevel) {
        lastBarLevel = level;
        applySignalClass(dom.netSignalBtn, level);
      }
      if (isPopoverVisible()) {
        applySignalClass(dom.netDetailSignalEl, level);
      }
    }

    function renderNetDetailPopover() {
      if (!isPopoverVisible()) return;
      var level = currentSignalLevel();
      applySignalClass(dom.netDetailSignalEl, level);

      if (dom.netDetailRttEl) {
        dom.netDetailRttEl.textContent =
          nd.rttMs !== null && isFinite(nd.rttMs) ? nd.rttMs.toFixed(1) + ' ms' : '--';
      }
      if (dom.netDetailFrameMsEl) {
        dom.netDetailFrameMsEl.textContent =
          nd.frameMs !== null && isFinite(nd.frameMs) ? nd.frameMs.toFixed(1) + ' ms' : '--';
      }
      if (dom.netDetailFpsEl) {
        dom.netDetailFpsEl.textContent =
          nd.fps !== null && isFinite(nd.fps) ? Math.round(nd.fps) + ' fps' : '--';
      }
      if (dom.netDetailBitrateEl) {
        dom.netDetailBitrateEl.textContent =
          nd.bitrateKbps !== null && isFinite(nd.bitrateKbps)
            ? ns.formatHudBitrate(nd.bitrateKbps)
            : '--';
      }
      if (dom.netDetailLossEl) {
        dom.netDetailLossEl.textContent =
          nd.lossPct !== null && isFinite(nd.lossPct) ? nd.lossPct.toFixed(1) + '%' : '--';
      }
      if (dom.netDetailChannelEl) {
        dom.netDetailChannelEl.textContent = formatEncryptedChannel(
          nd.transport,
          nd.mtlsActive
        );
      }
      if (dom.netDetailRemoteIpEl) {
        dom.netDetailRemoteIpEl.textContent = nd.remoteIp || '--';
      }
      if (dom.netDetailLocalIpEl) {
        dom.netDetailLocalIpEl.textContent = nd.localIp || '--';
      }
      if (dom.netDetailClientVerEl) {
        dom.netDetailClientVerEl.textContent = formatClientVersion(state.clientAppInfo);
      }
      if (dom.netDetailClientOsEl) {
        dom.netDetailClientOsEl.textContent = formatClientOs(state.clientAppInfo);
      }
      if (dom.netDetailHwCodecEl) {
        dom.netDetailHwCodecEl.textContent = formatHwCodecLabel(
          nd.encoderHardware,
          nd.backend
        );
      }
      if (dom.netDetailCodecEl) {
        dom.netDetailCodecEl.textContent = formatNetDetailCodec(state.streamState.codec);
      }
      if (dom.netDetailCaptureEl) {
        dom.netDetailCaptureEl.textContent = nd.captureBackend || '--';
      }
    }

    function updateNetDetailFromNegotiated(data) {
      if (!data || typeof data !== 'object') return;
      nd.connected = true;
      if (typeof data.transport === 'string' && data.transport.trim()) {
        nd.transport = data.transport.trim();
      }
      if (typeof data.mtls_active === 'boolean') {
        nd.mtlsActive = data.mtls_active;
      }
      if (typeof data.backend === 'string' && data.backend.trim()) {
        nd.backend = data.backend.trim();
      }
      nd.localIp =
        typeof data.local_ip === 'string' && data.local_ip.trim() ? data.local_ip.trim() : '';
      nd.remoteIp =
        typeof data.remote_ip === 'string' && data.remote_ip.trim() ? data.remote_ip.trim() : '';
      syncSignalIcon();
      renderNetDetailPopover();
    }

    function updateNetDetailFromDisplayConfig(data) {
      if (!data || typeof data !== 'object') return;
      if (typeof data.capture_backend === 'string') {
        nd.captureBackend = data.capture_backend.trim();
      } else if (data.capture_backend === null) {
        nd.captureBackend = '';
      }
      if (typeof data.encoder_hardware === 'boolean') {
        nd.encoderHardware = data.encoder_hardware;
      } else if (data.encoder_hardware === null) {
        nd.encoderHardware = null;
      }
      renderNetDetailPopover();
    }

    function updateNetDetailFromHud(snap) {
      if (!snap || typeof snap !== 'object') return;
      nd.connected = true;
      nd.rttMs = snap.rtt_ms != null && isFinite(snap.rtt_ms) ? Number(snap.rtt_ms) : null;
      nd.frameMs =
        snap.frame_ms != null && isFinite(snap.frame_ms) ? Number(snap.frame_ms) : null;
      nd.fps = snap.fps != null && isFinite(snap.fps) ? Number(snap.fps) : null;
      nd.bitrateKbps =
        snap.bitrate_kbps != null && isFinite(snap.bitrate_kbps)
          ? Number(snap.bitrate_kbps)
          : null;
      nd.lossPct =
        snap.loss_pct != null && isFinite(snap.loss_pct) ? Number(snap.loss_pct) : null;
      if (typeof snap.transport === 'string' && snap.transport.trim()) {
        nd.transport = snap.transport.trim();
      }
      syncSignalIcon();
      renderNetDetailPopover();
    }

    function resetNetDetailSession() {
      nd.connected = false;
      nd.rttMs = null;
      nd.frameMs = null;
      nd.fps = null;
      nd.bitrateKbps = null;
      nd.lossPct = null;
      nd.transport = '';
      nd.mtlsActive = null;
      nd.localIp = '';
      nd.remoteIp = '';
      nd.backend = '';
      nd.captureBackend = '';
      nd.encoderHardware = null;
      syncSignalIcon();
      renderNetDetailPopover();
    }

    function loadClientAppInfoOnce() {
      if (state.clientAppInfo.loaded) return;
      if (IS_TAURI && Bridge && typeof Bridge.getAppInfo === 'function') {
        state.clientAppInfo.loaded = true;
        Bridge.getAppInfo()
          .then(function (info) {
            if (!info || typeof info !== 'object') return;
            state.clientAppInfo.version =
              typeof info.version === 'string' ? info.version.trim() : '';
            state.clientAppInfo.os = typeof info.os === 'string' ? info.os.trim() : '';
            state.clientAppInfo.arch = typeof info.arch === 'string' ? info.arch.trim() : '';
            renderNetDetailPopover();
          })
          .catch(function () {
            state.clientAppInfo.loaded = false;
          });
      }
    }

    if (dom.netSignalBtn && dom.netDetailPopoverEl) {
      dom.netSignalBtn.addEventListener('click', function (e) {
        e.preventDefault();
        ctx.fn.openPopover(dom.netDetailPopoverEl, dom.netSignalBtn, 'center');
        if (isPopoverVisible()) {
          renderNetDetailPopover();
        }
      });
    }

    syncSignalIcon();
    loadClientAppInfoOnce();

    ctx.fn.syncSignalIcon = syncSignalIcon;
    ctx.fn.renderNetDetailPopover = renderNetDetailPopover;
    ctx.fn.updateNetDetailFromNegotiated = updateNetDetailFromNegotiated;
    ctx.fn.updateNetDetailFromDisplayConfig = updateNetDetailFromDisplayConfig;
    ctx.fn.updateNetDetailFromHud = updateNetDetailFromHud;
    ctx.fn.resetNetDetailSession = resetNetDetailSession;
  }

  ns.computeSignalLevel = computeSignalLevel;
  ns.formatEncryptedChannel = formatEncryptedChannel;
  ns.inferDecoderHardware = inferDecoderHardware;
  ns.formatHwCodecLabel = formatHwCodecLabel;
  ns.formatNetDetailCodec = formatNetDetailCodec;
  ns.initNetPopover = initNetPopover;
})();
