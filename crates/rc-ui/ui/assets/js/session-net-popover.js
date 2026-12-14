/* session-net-popover.js —— 顶部网络信号图标与 4 段式网络/媒体详情浮层 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  var SIGNAL_CLASSES = ['is-good', 'is-warn', 'is-poor', 'is-offline'];

  var NAT_TYPE_LABELS = Object.assign(Object.create(null), {
    public: '公网直连',
    cone_verified: '已验证锥形',
    cone_unverified: '未验证锥形',
    cone: '未验证锥形',
    adm_seq: '地址相关顺序对称',
    adm_random: '地址相关随机对称',
    apdm_seq: '顺序对称',
    symmetric_seq: '顺序对称',
    apdm_random: '随机对称',
    symmetric_random: '随机对称',
    udp_blocked: 'UDP 受阻',
    unknown: '未知'
  });

  var NAT_FILTERING_LABELS = Object.assign(Object.create(null), {
    endpoint_independent: '过滤: 端点独立',
    port_independent: '过滤: 非端口受限',
    address_port_dependent: '过滤: 端口受限'
  });

  var DIAG_STAGE_LABELS = Object.assign(Object.create(null), {
    lan: 'LAN',
    udp_p2p: 'UDP P2P',
    tcp_p2p: 'TCP P2P',
    relay: '中继',
    reprobe: '复探',
    signal: '信令'
  });

  function lookupOwn(map, key) {
    return Object.prototype.hasOwnProperty.call(map, key) ? map[key] : '';
  }

  function isFiniteNumericInput(v) {
    return (
      (typeof v === 'number' || (typeof v === 'string' && v.trim() !== '')) &&
      isFinite(Number(v))
    );
  }

  function isSeqSymmetricNat(key) {
    return key === 'adm_seq' || key === 'apdm_seq' || key === 'symmetric_seq';
  }

  function formatNatSummary(natType, portDelta, filtering) {
    var typeKey = typeof natType === 'string' ? natType.trim().toLowerCase() : '';
    var filterKey = typeof filtering === 'string' ? filtering.trim().toLowerCase() : '';
    var filterLabel =
      filterKey && filterKey !== 'unknown' ? lookupOwn(NAT_FILTERING_LABELS, filterKey) : '';

    if (!typeKey) {
      return filterLabel ? '未知 · ' + filterLabel : '--';
    }

    var base = lookupOwn(NAT_TYPE_LABELS, typeKey) || '未知';
    if (isSeqSymmetricNat(typeKey) && isFiniteNumericInput(portDelta)) {
      var delta = Math.trunc(Number(portDelta));
      base += ' Δ' + (delta >= 0 ? '+' + delta : String(delta));
    }
    return filterLabel ? base + ' · ' + filterLabel : base;
  }

  function truncateDiagText(text, maxChars) {
    var s = String(text || '').trim();
    if (!s || s.length <= maxChars) return s;
    return s.slice(0, Math.max(1, maxChars - 1)) + '…';
  }

  function formatDiagStageEntry(st) {
    if (!st || typeof st !== 'object') return '';
    var rawStage = typeof st.stage === 'string' ? st.stage.trim() : '';
    if (!rawStage) return '';
    var label = lookupOwn(DIAG_STAGE_LABELS, rawStage.toLowerCase()) || rawStage;
    if (isFiniteNumericInput(st.elapsed_ms)) {
      return label + ' ' + Math.max(0, Math.round(Number(st.elapsed_ms))) + 'ms';
    }
    return label;
  }

  function formatDirectDiagSummary(data) {
    if (!data || typeof data !== 'object') {
      return { text: '--', title: '' };
    }

    var reasons = [];
    if (Array.isArray(data.direct_fail_reasons)) {
      for (var i = 0; i < data.direct_fail_reasons.length; i += 1) {
        var r = typeof data.direct_fail_reasons[i] === 'string' ? data.direct_fail_reasons[i].trim() : '';
        if (r) reasons.push(r);
      }
    }

    var stages = Array.isArray(data.stages) ? data.stages : [];
    var transportLower =
      typeof data.active_transport === 'string' ? data.active_transport.trim().toLowerCase() : '';
    var isDirectTransport =
      transportLower.indexOf('lan') !== -1 || transportLower.indexOf('p2p') !== -1;

    var lastCompleted = null;
    for (var sIdx = stages.length - 1; sIdx >= 0; sIdx -= 1) {
      var item = stages[sIdx];
      if (!item || typeof item !== 'object') continue;
      var out = typeof item.outcome === 'string' ? item.outcome.trim().toLowerCase() : '';
      if (out && out !== 'in_progress') {
        lastCompleted = item;
        break;
      }
    }
    var lastFailed =
      Boolean(lastCompleted) &&
      typeof lastCompleted.outcome === 'string' &&
      lastCompleted.outcome.trim().toLowerCase() === 'failed';

    if (reasons.length > 0 && (!isDirectTransport || lastFailed)) {
      var fullTitle = reasons.join('；');
      var concise =
        reasons.length === 1
          ? truncateDiagText(reasons[0], 32)
          : truncateDiagText(reasons[0], 22) + ' 等' + reasons.length + '项';
      return { text: concise, title: fullTitle };
    }

    var chosenOk = null;
    for (var j = stages.length - 1; j >= 0; j -= 1) {
      var st = stages[j];
      if (!st || typeof st !== 'object') continue;
      var stOut = typeof st.outcome === 'string' ? st.outcome.trim().toLowerCase() : '';
      var stKey = typeof st.stage === 'string' ? st.stage.trim().toLowerCase() : '';
      if (stOut === 'ok' && stKey && stKey !== 'signal') {
        chosenOk = st;
        break;
      }
    }
    if (!chosenOk) {
      for (var k = stages.length - 1; k >= 0; k -= 1) {
        var stAny = stages[k];
        if (!stAny || typeof stAny !== 'object') continue;
        var outAny = typeof stAny.outcome === 'string' ? stAny.outcome.trim().toLowerCase() : '';
        if (outAny === 'ok') {
          chosenOk = stAny;
          break;
        }
      }
    }

    if (chosenOk) {
      var stageText = formatDiagStageEntry(chosenOk) || '--';
      var chainParts = [];
      for (var m = 0; m < stages.length; m += 1) {
        var entry = formatDiagStageEntry(stages[m]);
        if (!entry) continue;
        var entryOut =
          typeof stages[m].outcome === 'string' ? stages[m].outcome.trim().toLowerCase() : '';
        if (entryOut === 'failed') {
          chainParts.push(entry + '(失败)');
        } else if (entryOut === 'skipped') {
          chainParts.push(entry + '(跳过)');
        } else {
          chainParts.push(entry);
        }
      }
      return { text: stageText, title: chainParts.join(' → ') };
    }

    if (reasons.length > 0) {
      return {
        text:
          reasons.length === 1
            ? truncateDiagText(reasons[0], 32)
            : truncateDiagText(reasons[0], 22) + ' 等' + reasons.length + '项',
        title: reasons.join('；')
      };
    }

    return { text: '--', title: '' };
  }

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

  function isRelayTransport(transport) {
    var raw = String(transport || '').trim();
    if (!raw) return false;
    var lower = ns.formatTransportBadge(raw).toLowerCase();
    return (
      lower === 'mtls relay' ||
      lower === 'tcp relay' ||
      lower === 'relay' ||
      lower === 'tcp_relay' ||
      lower === 'tcp-relay' ||
      lower === 'mtls_relay' ||
      lower === 'mtls-relay' ||
      lower === 'mtls 中继' ||
      lower === 'tcp 中继' ||
      lower === '中继'
    );
  }

  function formatEncryptedChannel(transport, mtlsActive) {
    var raw = String(transport || '').trim();
    if (!raw) return '--';
    var badge = ns.formatTransportBadge(raw);
    var lower = badge.toLowerCase();
    var suffix = mtlsActive === false ? ' (未加密)' : '';
    if (isRelayTransport(raw)) {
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
      s.indexOf('-sw') !== -1 ||
      s.indexOf('_sw') !== -1 ||
      s === 'sw' ||
      s.indexOf('cpu') !== -1
    ) {
      return false;
    }
    // 仅明确硬件厂商后端才可由旧字符串推断硬解；绝不把通用 videotoolbox / metal / d3d11 渲染名直接判为硬解。
    if (
      s.indexOf('nvdec') !== -1 ||
      s.indexOf('onevpl') !== -1 ||
      s.indexOf('amf') !== -1 ||
      s.indexOf('vaapi') !== -1 ||
      s.indexOf('-hw') !== -1
    ) {
      return true;
    }
    return null;
  }

  function formatAccelerationPart(accel, isEncode) {
    var k = typeof accel === 'string' ? accel.trim().toLowerCase() : '';
    if (k === 'verified_hardware') {
      return isEncode ? '硬编' : '硬解';
    }
    if (k === 'software') {
      return isEncode ? '软编' : '软解';
    }
    if (k === 'declared_hardware' || k === 'unverified') {
      return isEncode ? '编码未确认' : '解码未确认';
    }
    return null;
  }

  function formatHwCodecLabel(encoderHardware, backend, codecChoice) {
    if (codecChoice && typeof codecChoice === 'object') {
      var encPart = formatAccelerationPart(codecChoice.host_acceleration, true);
      var decPart = formatAccelerationPart(codecChoice.client_acceleration, false);
      if (encPart && decPart) return encPart + '/' + decPart;
      if (encPart) return encPart + '/--';
      if (decPart) return '--/' + decPart;
    }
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
      var hidePeerIps = isRelayTransport(nd.transport);
      if (dom.netDetailRemoteIpRowEl) {
        dom.netDetailRemoteIpRowEl.hidden = hidePeerIps;
      }
      if (dom.netDetailLocalIpRowEl) {
        dom.netDetailLocalIpRowEl.hidden = hidePeerIps;
      }
      if (dom.netDetailRemoteIpEl) {
        dom.netDetailRemoteIpEl.textContent = hidePeerIps ? '--' : nd.remoteIp || '--';
      }
      if (dom.netDetailLocalIpEl) {
        dom.netDetailLocalIpEl.textContent = hidePeerIps ? '--' : nd.localIp || '--';
      }
      if (dom.netDetailSelfNatEl) {
        dom.netDetailSelfNatEl.textContent = nd.selfNat || '--';
      }
      if (dom.netDetailPeerNatEl) {
        dom.netDetailPeerNatEl.textContent = nd.peerNat || '--';
      }
      if (dom.netDetailDirectDiagEl) {
        dom.netDetailDirectDiagEl.textContent = nd.directDiag || '--';
        if (nd.directDiagTitle) {
          dom.netDetailDirectDiagEl.title = nd.directDiagTitle;
          dom.netDetailDirectDiagEl.setAttribute('title', nd.directDiagTitle);
        } else {
          dom.netDetailDirectDiagEl.title = '';
          dom.netDetailDirectDiagEl.removeAttribute('title');
        }
      }
      if (dom.netDetailClientVerEl) {
        dom.netDetailClientVerEl.textContent = formatClientVersion(state.clientAppInfo);
      }
      if (dom.netDetailClientOsEl) {
        dom.netDetailClientOsEl.textContent = formatClientOs(state.clientAppInfo);
      }
      if (dom.netDetailHwCodecEl) {
        var cc = state.codecChoiceState;
        dom.netDetailHwCodecEl.textContent = formatHwCodecLabel(
          nd.encoderHardware,
          nd.backend,
          cc
        );
        if (cc && (cc.host_backend || cc.client_backend)) {
          dom.netDetailHwCodecEl.title =
            '编码后端: ' +
            (cc.host_backend || '--') +
            ' / 解码后端: ' +
            (cc.client_backend || '--');
        } else {
          dom.netDetailHwCodecEl.title = '';
        }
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
      if (isRelayTransport(nd.transport)) {
        // 中继路径严禁缓存中继服务器 IP 或本机私网/TUN IP，防止后续乱序直连 Hud 先于新 Negotiated 到达时泄漏旧值
        nd.localIp = '';
        nd.remoteIp = '';
      } else {
        nd.localIp =
          typeof data.local_ip === 'string' && data.local_ip.trim() ? data.local_ip.trim() : '';
        nd.remoteIp =
          typeof data.remote_ip === 'string' && data.remote_ip.trim() ? data.remote_ip.trim() : '';
      }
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
        if (isRelayTransport(nd.transport)) {
          nd.localIp = '';
          nd.remoteIp = '';
        }
      }
      syncSignalIcon();
      renderNetDetailPopover();
    }

    function updateNetDetailFromDiagnostics(data) {
      if (!data || typeof data !== 'object') return;
      nd.selfNat = formatNatSummary(
        data.self_nat_type,
        data.self_nat_port_delta,
        data.self_nat_filtering
      );
      nd.peerNat = formatNatSummary(
        data.peer_nat_type,
        data.peer_nat_port_delta,
        data.peer_nat_filtering
      );
      var diag = formatDirectDiagSummary(data);
      nd.directDiag = diag.text;
      nd.directDiagTitle = diag.title;
      if (isPopoverVisible()) {
        renderNetDetailPopover();
      }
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
      nd.selfNat = '';
      nd.peerNat = '';
      nd.directDiag = '';
      nd.directDiagTitle = '';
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
    ctx.fn.updateNetDetailFromDiagnostics = updateNetDetailFromDiagnostics;
    ctx.fn.resetNetDetailSession = resetNetDetailSession;
  }

  ns.computeSignalLevel = computeSignalLevel;
  ns.isRelayTransport = isRelayTransport;
  ns.formatEncryptedChannel = formatEncryptedChannel;
  ns.inferDecoderHardware = inferDecoderHardware;
  ns.formatHwCodecLabel = formatHwCodecLabel;
  ns.formatNetDetailCodec = formatNetDetailCodec;
  ns.formatNatSummary = formatNatSummary;
  ns.formatDirectDiagSummary = formatDirectDiagSummary;
  ns.initNetPopover = initNetPopover;
})();
