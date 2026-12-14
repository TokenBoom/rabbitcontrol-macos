/* session-lifecycle.js —— 会话生命周期状态机、Prefs 恢复、session://update 事件分发与切屏重连 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  function initLifecycle(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var streamState = state.streamState;
    var privacyState = state.privacyState;
    var hostAudioState = state.hostAudioState;
    var peripheralsState = state.peripheralsState;
    var linkSecurityState = state.linkSecurityState;
    var remoteUpdateState = state.remoteUpdateState;
    var pendingDisconnectFlags = state.pendingDisconnectFlags;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var ErrorDisplay = ctx.ErrorDisplay;
    var toast = ns.toast;

    function applySavedSessionPrefsIfReady() {
      if (
        state.initialSessionPrefsApplied ||
        !state.prefsLoaded ||
        !state.realSessionActive ||
        state.sessionLifecycleState !== 'active' ||
        state.watchMode
      ) {
        return;
      }
      state.initialSessionPrefsApplied = true;
      var rb = state.startupAutoApplyRollbacks;
      state.startupAutoApplyRollbacks = null;
      if (privacyState.mode && privacyState.mode !== 'off') {
        ctx.fn.applyPrivacyMode(
          privacyState.mode,
          privacyState.preset,
          null,
          false,
          false,
          rb ? rb.privacy : null
        );
      }
      if (hostAudioState.muted) {
        ctx.fn.applyHostSystemMute(
          true,
          hostAudioState.restoreOnExit,
          false,
          false,
          null,
          rb ? rb.hostAudio : null
        );
      }
      if (peripheralsState.mouseMode && peripheralsState.mouseMode !== 'smart') {
        ctx.fn.applyMouseMode(peripheralsState.mouseMode, false, false, rb ? rb.mouse : null);
      }
      if (peripheralsState.sendSystemShortcuts) {
        ctx.fn.applySystemShortcuts(
          true,
          peripheralsState.shortcutExceptions,
          false,
          false,
          null,
          rb ? rb.shortcuts : null
        );
      }
    }

    function scheduleSessionSwitchRetry() {
      var isRemoteUpdateRestart = Boolean(
        state.remoteUpdateState &&
          state.remoteUpdateState.inProgress &&
          state.remoteUpdateState.stage === 'restarting'
      );
      var delays =
        isRemoteUpdateRestart && Array.isArray(ns.REMOTE_UPDATE_SWITCH_DELAYS)
          ? ns.REMOTE_UPDATE_SWITCH_DELAYS
          : ns.SESSION_SWITCH_DELAYS;
      if (state.sessionSwitchAttempts >= delays.length) {
        state.sessionSwitchingPending = false;
        state.sessionLifecycleState = 'ended';
        state.hasHardwareVideo = false;
        ctx.fn.setHasVideo(false);
        state.realSessionActive = false;
        ctx.fn.showStageOverlay(
          'ended',
          '自动重连超时',
          isRemoteUpdateRestart
            ? '等待被控端升级重启超时，可点击重新连接确认恢复状态'
            : '远端桌面切换未完成，可点击重新连接或切换连接模式'
        );
        return;
      }
      var delay = delays[state.sessionSwitchAttempts];
      state.sessionSwitchAttempts += 1;
      var attemptLabel = state.sessionSwitchAttempts + '/' + delays.length;
      state.sessionLifecycleState = 'reconnecting';
      ctx.fn.showStageOverlay(
        'reconnecting',
        (isRemoteUpdateRestart
          ? '被控端正在完成升级并重启，自动重连中 ('
          : '远端正在切换系统桌面，自动重连中 (') +
          attemptLabel +
          ')…',
        ''
      );
      ctx.fn.cancelSessionSwitchTimer();
      state.sessionSwitchTimer = window.setTimeout(function () {
        state.sessionSwitchTimer = 0;
        if (!state.sessionSwitchingPending) return;
        if (typeof Bridge.reconnectLastSession !== 'function') {
          scheduleSessionSwitchRetry();
          return;
        }
        Bridge.reconnectLastSession().catch(function () {
          if (state.sessionSwitchingPending) {
            scheduleSessionSwitchRetry();
          }
        });
      }, delay);
    }

    function isUserDisconnectReason(reason) {
      return reason === '用户主动断开' || reason === '已主动断开远控会话';
    }

    function resetSessionControlsForNewSession(preserveHostScreenState) {
      pendingDisconnectFlags.preempted = false;
      pendingDisconnectFlags.busyControlled = false;
      ctx.fn.syncStageEndedPanelVariant('normal');
      state.remoteAudioMuted = false;
      state.displaysRequested = false;
      state.initialSessionPrefsApplied = false;
      state.toolPermissions = {
        allowFileTransfer: true,
        allowTerminal: true,
        allowPortMap: true
      };
      ctx.fn.syncToolPermissionsUi();
      if (!preserveHostScreenState) {
        state.hostScreenLocked = false;
        state.hostCaptureSuspended = false;
        state.hostScreenStateReceivedWhilePending = false;
      }
      state.degradedVideoNotice = false;
      state.displaysState.displays = [];
      state.displaysState.activeDisplayId = 0;
      ctx.fn.renderDisplayTabs();
      ctx.fn.syncSecurityState();
      state.clipboardEnabled = true;
      ctx.fn.syncClipboardMenuUi();
      state.seenNegotiated = false;
      state.hasActiveSessionSecurity = false;
      linkSecurityState.peerFingerprint = '';
      ctx.fn.syncLinkSecurityUi();
      state.autoAppliedSavedRes = false;
      state.hasDisplayConfig = false;
      state.hasHudSnapshot = false;
      state.streamConfigVersion += 1;
      state.lastAdaptiveNoticeKey = '';
      state.peerSupportsStillRefinement = null;
      if (typeof ctx.fn.syncStillRefinementUi === 'function') {
        ctx.fn.syncStillRefinementUi();
      }
      state.pendingUserResTarget = null;
      state.pendingUserCodecTarget = null;
      state.userPinnedCodec = null;
      state.codecChoiceState = null;
      state.codecReprobePending = false;
      state.lastCodecChoiceFeedbackKey = '';
      state.cursorShapeState = {
        visible: true,
        hasCustomShape: false,
        shapeId: 0,
        width: 0,
        height: 0,
        hotspotX: 0,
        hotspotY: 0,
        scalePct: 0,
        rgbaB64: null
      };
      if (typeof ctx.fn.clearCursorShapeCache === 'function') {
        ctx.fn.clearCursorShapeCache();
      }
      if (typeof ctx.fn.syncCursorVisibility === 'function') {
        ctx.fn.syncCursorVisibility();
      }
      state.prevDisplayWidth = 0;
      state.prevDisplayHeight = 0;
      state.lastAutoBitrateSentBps = 0;
      ctx.fn.syncConnectionModeUi(state.currentConnectionMode);
      streamState.width = 0;
      streamState.height = 0;
      streamState.displayWidth = 0;
      streamState.displayHeight = 0;
      streamState.displayHidpi = false;
      streamState.nativeWidth = 0;
      streamState.nativeHeight = 0;
      streamState.maxFps = 0;
      streamState.codec = '';
      streamState.supportedCodecs = [];
      streamState.clientSupportsHevc = false;
      streamState.clientSupportsAv1 = false;
      streamState.advisory = null;
      streamState.adaptiveReason = null;
      streamState.requestedWidth = null;
      streamState.requestedHeight = null;
      streamState.requestedFps = null;
      streamState.hasServerPresets = false;
      streamState.presets = IS_TAURI ? [] : ns.DEFAULT_MOCK_PRESETS.slice();
      if (typeof ctx.fn.renderFpsMenuOptions === 'function') {
        ctx.fn.renderFpsMenuOptions();
      }
      ctx.fn.syncCodecMenuUi();
      ctx.fn.renderAllResolutionLists();
      ctx.fn.resetRemoteUpdateState(state.sessionSwitchingPending);
      if (typeof ctx.fn.resetNetDetailSession === 'function') {
        ctx.fn.resetNetDetailSession();
      }
    }

    function applyMediaStreamActive(data, isMediaResumed) {
      var backendStr = typeof data.backend === 'string' ? data.backend : '';
      state.hasHardwareVideo = backendStr.indexOf('metal') !== -1;
      ctx.fn.setHasVideo(state.hasHardwareVideo);
      state.degradedVideoNotice = !state.hasHardwareVideo && backendStr.indexOf('降级') !== -1;
      ctx.fn.syncStageHintForHostScreenState();
      var negW = Number(data.width);
      var negH = Number(data.height);
      var negFps = Number(data.fps);
      var allowDimsUpdate = !state.hasDisplayConfig || Boolean(isMediaResumed) || !(streamState.width > 0);
      if (allowDimsUpdate) {
        if (isFinite(negW) && negW > 0) streamState.width = negW;
        if (isFinite(negH) && negH > 0) streamState.height = negH;
      }
      if (isFinite(negFps) && negFps > 0 && (!state.hasDisplayConfig || Boolean(isMediaResumed))) {
        streamState.fps = negFps;
        ctx.fn.syncFpsMenuUi(negFps);
      }
      if (!streamState.hasServerPresets && streamState.width > 0 && streamState.height > 0) {
        streamState.nativeWidth = streamState.nativeWidth || streamState.width;
        streamState.nativeHeight = streamState.nativeHeight || streamState.height;
        streamState.presets = ctx.fn.buildFallbackPresets(streamState.width, streamState.height);
      }
      ctx.fn.renderAllResolutionLists();
      if (dom.hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
        ctx.fn.applyHudResolutionRows(streamState.width + 'x' + streamState.height);
      } else if (dom.hudRows.length >= 8 && data.width && data.height) {
        ctx.fn.applyHudResolutionRows(data.width + 'x' + data.height);
      }
      if (backendStr && state.netDetailState) {
        state.netDetailState.backend = backendStr;
        if (typeof ctx.fn.renderNetDetailPopover === 'function') {
          ctx.fn.renderNetDetailPopover();
        }
      }
      if (typeof ctx.fn.syncCursorVisibility === 'function') {
        ctx.fn.syncCursorVisibility();
      }
      applySavedSessionPrefsIfReady();
      ctx.fn.requestSessionDisplaysOnce();
      ctx.fn.reportStageRect();
    }

    function handleDisplayConfigUpdate(data) {
      state.streamConfigVersion += 1;
      state.hostScreenStateReceivedWhilePending = false;
      state.sessionLifecycleState = 'active';
      ctx.fn.stopLocalTicker();
      state.realSessionActive = true;
      if (!state.seenNegotiated) {
        ctx.fn.setHasVideo(true);
        ctx.fn.reportStageRect();
      }
      ctx.fn.syncStageHintForHostScreenState();
      var cfgW = Number(data.width);
      var cfgH = Number(data.height);
      var cfgFps = Number(data.fps);
      var natW = Number(data.native_width);
      var natH = Number(data.native_height);
      var dispW = Number(data.display_width);
      var dispH = Number(data.display_height);
      var maxFps = Number(data.max_fps);
      var hasValidCfgDims = isFinite(cfgW) && cfgW > 0 && isFinite(cfgH) && cfgH > 0;
      var dimsChanged =
        hasValidCfgDims &&
        (cfgW !== state.prevDisplayWidth || cfgH !== state.prevDisplayHeight);
      if (isFinite(cfgW) && cfgW > 0) {
        streamState.width = cfgW;
        state.prevDisplayWidth = cfgW;
      }
      if (isFinite(cfgH) && cfgH > 0) {
        streamState.height = cfgH;
        state.prevDisplayHeight = cfgH;
      }
      if (isFinite(dispW) && dispW > 0 && isFinite(dispH) && dispH > 0) {
        streamState.displayWidth = dispW;
        streamState.displayHeight = dispH;
        streamState.displayHidpi = Boolean(data.display_hidpi);
      } else {
        streamState.displayWidth = 0;
        streamState.displayHeight = 0;
        streamState.displayHidpi = false;
      }
      if (isFinite(natW) && natW > 0) streamState.nativeWidth = natW;
      if (isFinite(natH) && natH > 0) streamState.nativeHeight = natH;
      streamState.maxFps = isFinite(maxFps) && maxFps > 0 ? maxFps : 0;
      if (isFinite(cfgFps) && cfgFps > 0) {
        streamState.fps = cfgFps;
      }
      if (typeof ctx.fn.renderFpsMenuOptions === 'function') {
        ctx.fn.renderFpsMenuOptions();
      } else if (isFinite(cfgFps) && cfgFps > 0) {
        ctx.fn.syncFpsMenuUi(cfgFps);
      }
      var rawAdaptiveReason =
        typeof data.adaptive_reason === 'string'
          ? data.adaptive_reason.trim()
          : typeof data.adaptiveReason === 'string'
            ? data.adaptiveReason.trim()
            : '';
      streamState.adaptiveReason = rawAdaptiveReason || null;
      var reqW = Number(
        data.requested_width != null ? data.requested_width : data.requestedWidth
      );
      var reqH = Number(
        data.requested_height != null ? data.requested_height : data.requestedHeight
      );
      var reqFps = Number(
        data.requested_fps != null ? data.requested_fps : data.requestedFps
      );
      streamState.requestedWidth = isFinite(reqW) && reqW > 0 ? reqW : null;
      streamState.requestedHeight = isFinite(reqH) && reqH > 0 ? reqH : null;
      streamState.requestedFps = isFinite(reqFps) && reqFps > 0 ? reqFps : null;
      if (!streamState.adaptiveReason) {
        state.lastAdaptiveNoticeKey = '';
      }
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
      if (typeof data.peer_supports_still_refinement === 'boolean') {
        state.peerSupportsStillRefinement = data.peer_supports_still_refinement;
      } else if (typeof data.still_refinement_supported === 'boolean') {
        state.peerSupportsStillRefinement = data.still_refinement_supported;
      } else if (data.refinement_caps && typeof data.refinement_caps.supported === 'boolean') {
        state.peerSupportsStillRefinement = data.refinement_caps.supported;
      }
      if (typeof ctx.fn.syncStillRefinementUi === 'function') {
        ctx.fn.syncStillRefinementUi();
      }
      if (data.advisory && typeof data.advisory === 'object') {
        streamState.advisory = data.advisory;
      }
      if (Array.isArray(data.presets) && data.presets.length > 0) {
        streamState.presets = data.presets;
        streamState.hasServerPresets = true;
      } else if (!streamState.hasServerPresets) {
        var fbW = streamState.nativeWidth || streamState.width;
        var fbH = streamState.nativeHeight || streamState.height;
        if (fbW > 0 && fbH > 0) {
          streamState.presets = ctx.fn.buildFallbackPresets(fbW, fbH);
        }
      }
      if (dom.hudRows.length >= 3 && isFinite(cfgFps) && cfgFps > 0 && !state.hasHudSnapshot) {
        dom.hudRows[2].textContent = Math.round(cfgFps) + ' fps';
      }
      if (dom.hudRows.length >= 8 && streamState.width > 0 && streamState.height > 0) {
        ctx.fn.applyHudResolutionRows(streamState.width + 'x' + streamState.height);
      }
      if (typeof ctx.fn.updateNetDetailFromDisplayConfig === 'function') {
        ctx.fn.updateNetDetailFromDisplayConfig(data);
      }
      state.hasDisplayConfig = true;
      ctx.fn.syncCodecMenuUi();
      ctx.fn.renderAllResolutionLists();
      ctx.fn.maybeAutoApplySavedResolution();
      if (streamState.adaptiveReason) {
        var adaptiveKey =
          streamState.adaptiveReason +
          '|' +
          streamState.fps +
          '|' +
          streamState.width +
          '|' +
          streamState.height;
        if (adaptiveKey !== state.lastAdaptiveNoticeKey) {
          state.lastAdaptiveNoticeKey = adaptiveKey;
          var adaptiveNotice =
            typeof ctx.fn.formatAdaptiveNoticeText === 'function'
              ? ctx.fn.formatAdaptiveNoticeText()
              : '';
          if (adaptiveNotice) {
            toast(adaptiveNotice);
          }
        }
      }
      if (state.pendingUserCodecTarget && !(state.codecChoiceState && state.codecChoiceState.v1_active)) {
        var wantedCodec = state.pendingUserCodecTarget;
        var authoritativeCodec = cfgCodec || 'h264';
        state.pendingUserCodecTarget = null;
        if (authoritativeCodec !== wantedCodec) {
          toast('被控端保持 ' + ns.formatCodecLabel(authoritativeCodec) + ' 编码');
        }
      }
      if (state.pendingUserResTarget && hasValidCfgDims) {
        var matchedStreamTarget =
          Math.abs(cfgW - state.pendingUserResTarget.width) <= 2 &&
          Math.abs(cfgH - state.pendingUserResTarget.height) <= 2;
        var matchedDisplayTarget =
          streamState.displayWidth > 0 &&
          streamState.displayHeight > 0 &&
          Math.abs(streamState.displayWidth - state.pendingUserResTarget.width) <= 2 &&
          Math.abs(streamState.displayHeight - state.pendingUserResTarget.height) <= 2;
        var matchedTarget = matchedStreamTarget || matchedDisplayTarget;
        var suppressConfirm = Boolean(state.pendingUserResTarget.suppressConfirmToast);
        if (matchedTarget || dimsChanged) {
          state.pendingUserResTarget = null;
          var confirmedAdv = ctx.fn.evaluateHighRefreshAdvisoryLocal(
            cfgW,
            cfgH,
            streamState.fps,
            ctx.fn.effectiveCodec()
          );
          if (
            !streamState.adaptiveReason &&
            confirmedAdv.level === 'optimal' &&
            !(matchedTarget && suppressConfirm)
          ) {
            var isHidpiOversampled =
              streamState.displayWidth > 0 &&
              streamState.displayHeight > 0 &&
              (cfgW !== streamState.displayWidth || cfgH !== streamState.displayHeight);
            toast(
              isHidpiOversampled
                ? '当前分辨率：' +
                    streamState.displayWidth +
                    '×' +
                    streamState.displayHeight +
                    '（物理输出 ' +
                    cfgW +
                    '×' +
                    cfgH +
                    '）'
                : '当前分辨率：' + cfgW + '×' + cfgH
            );
          }
        }
      }
      state.sessionLifecycleState = 'active';
      state.realSessionActive = true;
      if (typeof ctx.fn.syncCursorVisibility === 'function') {
        ctx.fn.syncCursorVisibility();
      }
      applySavedSessionPrefsIfReady();
      ctx.fn.maybeSyncAutoBitrate();
      ctx.fn.requestSessionDisplaysOnce();
    }

    function clearAdaptiveAndLimitsOnDisconnect() {
      state.streamConfigVersion += 1;
      state.lastAdaptiveNoticeKey = '';
      state.pendingUserCodecTarget = null;
      state.userPinnedCodec = null;
      state.codecChoiceState = null;
      state.codecReprobePending = false;
      state.lastCodecChoiceFeedbackKey = '';
      streamState.maxFps = 0;
      streamState.adaptiveReason = null;
      streamState.requestedWidth = null;
      streamState.requestedHeight = null;
      streamState.requestedFps = null;
      if (typeof ctx.fn.renderFpsMenuOptions === 'function') {
        ctx.fn.renderFpsMenuOptions();
      }
      ctx.fn.syncCodecMenuUi();
      ctx.fn.renderAllResolutionLists();
    }

    function handleDisconnectedUpdate(data) {
      clearAdaptiveAndLimitsOnDisconnect();
      var discUi = ErrorDisplay ? ErrorDisplay.extractUiError(data) : null;
      var discReason = data && data.reason ? String(data.reason) : '';
      var discPreempted = Boolean(
        (data && data.preempted) ||
          (discUi && discUi.code === 'session.preempted') ||
          discReason.indexOf('已被其他设备接管') !== -1 ||
          discReason.toLowerCase().indexOf('preempted') !== -1
      );
      var discBusy = Boolean(
        !discPreempted &&
          ((data && (data.busy_controlled || data.busyControlled)) ||
            (discUi && discUi.code === 'signal.target_in_session') ||
            discReason.indexOf('target_in_session') !== -1 ||
            discReason.indexOf('HostBusyControlled') !== -1)
      );
      if (discPreempted) {
        state.sessionSwitchingPending = false;
        state.sessionSwitchAttempts = 0;
        ctx.fn.cancelSessionSwitchTimer();
        ctx.fn.stopLocalTicker();
        pendingDisconnectFlags.preempted = true;
        pendingDisconnectFlags.busyControlled = false;
        state.sessionLifecycleState = 'ended';
        state.seenNegotiated = false;
        state.hasHardwareVideo = false;
        state.hostScreenLocked = false;
        state.hostCaptureSuspended = false;
        state.hostScreenStateReceivedWhilePending = false;
        state.degradedVideoNotice = false;
        ctx.fn.setHasVideo(false);
        state.realSessionActive = false;
        ctx.fn.renderAllResolutionLists();
        if (typeof ctx.fn.resetNetDetailSession === 'function') {
          ctx.fn.resetNetDetailSession();
        }
        if (typeof ctx.fn.syncCursorVisibility === 'function') {
          ctx.fn.syncCursorVisibility();
        }
        if (state.endedVariant !== 'preempted') {
          toast('当前远控连接已被其他设备接管');
        }
        ctx.fn.showStageOverlay(
          'ended',
          '当前远控连接已被其他设备接管',
          '当前连接已被其他设备接管，如需继续控制可点击「重新接管」。',
          null,
          'preempted'
        );
      } else if (discBusy) {
        state.sessionSwitchingPending = false;
        state.sessionSwitchAttempts = 0;
        ctx.fn.cancelSessionSwitchTimer();
        ctx.fn.stopLocalTicker();
        pendingDisconnectFlags.preempted = false;
        pendingDisconnectFlags.busyControlled = true;
        state.sessionLifecycleState = 'ended';
        state.seenNegotiated = false;
        state.hasHardwareVideo = false;
        ctx.fn.setHasVideo(false);
        state.realSessionActive = false;
        ctx.fn.renderAllResolutionLists();
        if (typeof ctx.fn.resetNetDetailSession === 'function') {
          ctx.fn.resetNetDetailSession();
        }
        if (typeof ctx.fn.syncCursorVisibility === 'function') {
          ctx.fn.syncCursorVisibility();
        }
        ctx.fn.showStageOverlay(
          'ended',
          '接管当前设备',
          '当前设备正在被控中，接管设备后可进行远控。',
          null,
          'busy_controlled'
        );
      }
    }

    function handleEndedUpdate(data) {
      var endedUi = ErrorDisplay ? ErrorDisplay.extractUiError(data) : null;
      var reason =
        (endedUi && endedUi.message) ||
        (data.reason ? String(data.reason) : '连接已断开');
      var rawReason = data.reason ? String(data.reason) : reason;
      var isPreempted = Boolean(
        pendingDisconnectFlags.preempted ||
          (data && data.preempted) ||
          (endedUi && endedUi.code === 'session.preempted') ||
          (typeof rawReason === 'string' &&
            (rawReason.indexOf('已被其他设备接管') !== -1 ||
              rawReason.toLowerCase().indexOf('preempted') !== -1))
      );
      var isBusyControlled = Boolean(
        !isPreempted &&
          (pendingDisconnectFlags.busyControlled ||
            (data && (data.busy_controlled || data.busyControlled)) ||
            (endedUi && endedUi.code === 'signal.target_in_session') ||
            (typeof rawReason === 'string' &&
              (rawReason.indexOf('target_in_session') !== -1 ||
                rawReason.indexOf('HostBusyControlled') !== -1)))
      );
      pendingDisconnectFlags.preempted = false;
      pendingDisconnectFlags.busyControlled = false;
      var prevEndedSameReason =
        state.sessionLifecycleState === 'ended' &&
        dom.stageDescEl &&
        dom.stageDescEl.textContent === reason;
      ctx.fn.stopLocalTicker();
      state.sessionLifecycleState = 'ended';
      state.seenNegotiated = false;
      state.hasHardwareVideo = false;
      state.hostScreenLocked = false;
      state.hostCaptureSuspended = false;
      state.hostScreenStateReceivedWhilePending = false;
      state.degradedVideoNotice = false;
      ctx.fn.setHasVideo(false);
      state.realSessionActive = false;
      clearAdaptiveAndLimitsOnDisconnect();
      if (typeof ctx.fn.resetNetDetailSession === 'function') {
        ctx.fn.resetNetDetailSession();
      }
      if (typeof ctx.fn.syncCursorVisibility === 'function') {
        ctx.fn.syncCursorVisibility();
      }
      if (isUserDisconnectReason(rawReason)) {
        state.sessionSwitchingPending = false;
        state.sessionSwitchAttempts = 0;
        ctx.fn.cancelSessionSwitchTimer();
        ctx.fn.closeSessionWindow();
        return;
      }
      if (isPreempted) {
        state.sessionSwitchingPending = false;
        state.sessionSwitchAttempts = 0;
        ctx.fn.cancelSessionSwitchTimer();
        if (state.endedVariant !== 'preempted') {
          toast('当前远控连接已被其他设备接管');
        }
        ctx.fn.showStageOverlay(
          'ended',
          '当前远控连接已被其他设备接管',
          '当前连接已被其他设备接管，如需继续控制可点击「重新接管」。',
          null,
          'preempted'
        );
        return;
      }
      if (isBusyControlled) {
        state.sessionSwitchingPending = false;
        state.sessionSwitchAttempts = 0;
        ctx.fn.cancelSessionSwitchTimer();
        ctx.fn.showStageOverlay(
          'ended',
          '接管当前设备',
          '当前设备正在被控中，接管设备后可进行远控。',
          null,
          'busy_controlled'
        );
        return;
      }
      if (
        (state.sessionSwitchingPending ||
          (remoteUpdateState.inProgress && remoteUpdateState.stage === 'restarting') ||
          (typeof rawReason === 'string' && rawReason.indexOf('正在切换系统桌面') !== -1)) &&
        typeof Bridge.reconnectLastSession === 'function'
      ) {
        state.sessionSwitchingPending = true;
        toast(
          remoteUpdateState.inProgress && remoteUpdateState.stage === 'restarting'
            ? '被控端正在重启升级，自动重连中…'
            : rawReason
        );
        scheduleSessionSwitchRetry();
        return;
      }
      /* 红线：任何连接失败 / 超时 / 重连耗尽 / 对端断开绝不自动关闭窗口，常驻展示失败交互面板 */
      if (!prevEndedSameReason) {
        toast(
          endedUi && ErrorDisplay
            ? ErrorDisplay.formatToastText(endedUi, reason)
            : reason
        );
      }
      ctx.fn.showStageOverlay(
        'ended',
        (endedUi && endedUi.title) || (state.seenAnyConnected ? '远控连接已断开' : '连接失败'),
        reason,
        endedUi
      );
    }

    function handleSessionUpdate(upd) {
      if (!upd || !upd.kind) return;
      var data = upd.data || {};
      if (upd.kind === 'connecting') {
        var dirtyStream =
          state.hasDisplayConfig || streamState.width > 0 || streamState.height > 0 ||
          (Array.isArray(streamState.presets) && streamState.presets.length > 0);
        if ((state.sessionLifecycleState !== 'connecting' && state.sessionLifecycleState !== 'idle') || dirtyStream) {
          resetSessionControlsForNewSession(false);
        }
        state.hostScreenLocked = false;
        state.hostCaptureSuspended = false;
        state.hostScreenStateReceivedWhilePending = false;
        state.degradedVideoNotice = false;
        state.sessionLifecycleState = 'connecting';
        ctx.fn.cancelSessionSwitchTimer();
        state.seenNegotiated = false;
        state.hasHardwareVideo = false;
        ctx.fn.setHasVideo(false);
        ctx.fn.stopLocalTicker();
        state.realSessionActive = true;
        if (typeof data.watch_only === 'boolean') {
          ctx.fn.setWatchMode(data.watch_only);
        }
        var phaseText =
          (data.phase && ns.CONNECT_PHASE_TEXT[data.phase]) || '正在协商连接路由…';
        ctx.fn.showStageOverlay('connecting', phaseText, '');
        ctx.fn.reportStageRect();
        return;
      }
      if (upd.kind === 'reconnecting') {
        ctx.fn.stopLocalTicker();
        state.sessionLifecycleState = 'reconnecting';
        state.seenNegotiated = false;
        state.hasHardwareVideo = false;
        state.codecChoiceState = null;
        state.codecReprobePending = false;
        state.lastCodecChoiceFeedbackKey = '';
        ctx.fn.setHasVideo(false);
        state.realSessionActive = false;
        ctx.fn.syncCodecMenuUi();
        ctx.fn.renderAllResolutionLists();
        if (typeof ctx.fn.resetNetDetailSession === 'function') {
          ctx.fn.resetNetDetailSession();
        }
        if (typeof ctx.fn.syncCursorVisibility === 'function') {
          ctx.fn.syncCursorVisibility();
        }
        var attempt = Number(data.attempt) || 1;
        var maxAttempts = Number(data.max_attempts || data.maxAttempts) || 8;
        var recReason = data.reason ? String(data.reason) : '';
        ctx.fn.showStageOverlay(
          'reconnecting',
          '网络中断，正在自动重连 (' + attempt + '/' + maxAttempts + ')…',
          recReason || '正在等待网络恢复并重新协商路由…'
        );
        return;
      }
      if (upd.kind === 'media_state') {
        if (data.paused === true) {
          state.hasHardwareVideo = false;
          ctx.fn.setHasVideo(false);
        }
        return;
      }
      if (upd.kind === 'media_resumed') {
        state.hostScreenStateReceivedWhilePending = false;
        state.sessionLifecycleState = 'active';
        state.sessionSwitchingPending = false;
        state.sessionSwitchAttempts = 0;
        ctx.fn.cancelSessionSwitchTimer();
        state.seenNegotiated = true;
        state.seenAnyConnected = true;
        ctx.fn.stopLocalTicker();
        state.realSessionActive = true;
        applyMediaStreamActive(data, true);
        return;
      }
      if (upd.kind === 'negotiated') {
        if (state.sessionLifecycleState === 'ended' || state.sessionLifecycleState === 'reconnecting') {
          resetSessionControlsForNewSession(state.hostScreenStateReceivedWhilePending);
        } else {
          // 传输升级或原位重新协商时清除上一连接的编解码证据快照，避免旧加速标签污染新链路
          state.codecChoiceState = null;
          state.codecReprobePending = false;
          state.lastCodecChoiceFeedbackKey = '';
          ctx.fn.syncCodecMenuUi();
        }
        state.hostScreenStateReceivedWhilePending = false;
        state.sessionLifecycleState = 'active';
        state.sessionSwitchingPending = false;
        state.sessionSwitchAttempts = 0;
        ctx.fn.cancelSessionSwitchTimer();
        ctx.fn.schedulePostRestartVerifyFallback();
        state.seenNegotiated = true;
        state.seenAnyConnected = true;
        ctx.fn.stopLocalTicker();
        state.realSessionActive = true;
        if (typeof data.watch_only === 'boolean') {
          ctx.fn.setWatchMode(data.watch_only);
        }
        state.hasActiveSessionSecurity = true;
        if (typeof data.mtls_active === 'boolean') {
          linkSecurityState.encryptConnection = data.mtls_active;
        }
        linkSecurityState.peerFingerprint = data.peer_cert_fingerprint
          ? String(data.peer_cert_fingerprint)
          : '';
        ctx.fn.syncTransportUi(data.transport);
        if (typeof ctx.fn.updateNetDetailFromNegotiated === 'function') {
          ctx.fn.updateNetDetailFromNegotiated(data);
        }
        applyMediaStreamActive(data, false);
        return;
      }
      if (upd.kind === 'privacy_state') {
        if (typeof data.mode === 'string') privacyState.mode = data.mode;
        if (typeof data.preset === 'string' && data.preset) {
          privacyState.preset = ns.normalizePrivacyPreset(data.preset);
        }
        ctx.fn.syncPrivacyAndHostAudioUi();
        if (data.supported === false && privacyState.mode === 'off') {
          toast('当前被控端暂不支持物理防窥幕布');
        }
        return;
      }
      if (upd.kind === 'host_mute_state') {
        hostAudioState.muted = Boolean(data.muted);
        ctx.fn.syncPrivacyAndHostAudioUi();
        if (data.supported === false) {
          toast('当前被控端音频设备不支持系统静音控制');
        }
        return;
      }
      if (upd.kind === 'mouse_mode_state') {
        if (typeof data.mode === 'string' && data.mode) {
          peripheralsState.mouseMode = data.mode;
          ctx.fn.syncPeripheralsUi();
        }
        return;
      }
      if (upd.kind === 'cursor_shape_state') {
        state.cursorShapeState = {
          visible: data.visible !== false,
          hasCustomShape: Boolean(data.has_custom_shape || data.hasCustomShape),
          shapeId: Number(data.shape_id || data.shapeId || 0),
          width: Number(data.width || 0),
          height: Number(data.height || 0),
          hotspotX: Number(data.hotspot_x != null ? data.hotspot_x : data.hotspotX || 0),
          hotspotY: Number(data.hotspot_y != null ? data.hotspot_y : data.hotspotY || 0),
          scalePct: Number(data.scale_pct != null ? data.scale_pct : data.scalePct || 0),
          rgbaB64:
            typeof data.rgba_b64 === 'string'
              ? data.rgba_b64
              : typeof data.rgbaB64 === 'string'
                ? data.rgbaB64
                : null
        };
        if (typeof ctx.fn.onCursorShapeState === 'function') {
          ctx.fn.onCursorShapeState(state.cursorShapeState);
        } else if (typeof ctx.fn.syncCursorVisibility === 'function') {
          ctx.fn.syncCursorVisibility();
        }
        return;
      }
      if (upd.kind === 'displays_state') {
        if (Array.isArray(data.displays)) {
          state.displaysState.displays = data.displays.slice();
          state.displaysState.activeDisplayId = Number(data.active_display_id || 0);
          ctx.fn.renderDisplayTabs();
        }
        return;
      }
      if (upd.kind === 'virtual_display_error') {
        toast('虚拟屏操作失败：' + String(data.message || '系统不支持或权限不足'));
        return;
      }
      if (upd.kind === 'host_version') {
        ctx.fn.handleHostVersionUpdate(data);
        if (typeof ctx.fn.syncPeerStillRefinementFromHostVersion === 'function') {
          ctx.fn.syncPeerStillRefinementFromHostVersion(data);
        }
        return;
      }
      if (upd.kind === 'remote_update_status') {
        if (remoteUpdateState.hostVersion && remoteUpdateState.hostVersion.isOwnerSession === true) {
          ctx.fn.applyRemoteUpdateStatus(data);
        }
        return;
      }
      if (upd.kind === 'host_screen_state') {
        state.hostScreenLocked = Boolean(data.locked);
        state.hostCaptureSuspended = Boolean(data.capture_suspended);
        if (state.sessionLifecycleState !== 'active') {
          state.hostScreenStateReceivedWhilePending = true;
        }
        ctx.fn.syncStageHintForHostScreenState();
        return;
      }
      if (upd.kind === 'display_config') { handleDisplayConfigUpdate(data); return; }
      if (upd.kind === 'codec_choice_state') {
        if (typeof ctx.fn.applyCodecChoiceState === 'function') {
          ctx.fn.applyCodecChoiceState(data);
        }
        return;
      }
      if (upd.kind === 'network_diagnostics') {
        if (typeof ctx.fn.updateNetDetailFromDiagnostics === 'function') ctx.fn.updateNetDetailFromDiagnostics(data);
        return;
      }
      if (upd.kind === 'hud') {
        var enteredActiveFromHud =
          !state.realSessionActive || state.sessionLifecycleState !== 'active';
        state.hostScreenStateReceivedWhilePending = false;
        state.sessionLifecycleState = 'active';
        ctx.fn.stopLocalTicker();
        state.realSessionActive = true;
        if (!state.seenNegotiated) {
          /* 窗口迟到打开、仅经 sessionSnapshot 拉到 Hud 时，仍需透出底层 Metal 画面并补报矩形 */
          ctx.fn.setHasVideo(true);
          ctx.fn.reportStageRect();
        } else if (state.hasHardwareVideo) {
          ctx.fn.setHasVideo(true);
        }
        ctx.fn.syncStageHintForHostScreenState();
        if (enteredActiveFromHud && typeof ctx.fn.syncCursorVisibility === 'function') {
          ctx.fn.syncCursorVisibility();
        }
        var hudRenderedRes = false;
        if (
          streamState.width === 0 &&
          data.resolution &&
          typeof data.resolution === 'string'
        ) {
          var resMatch = data.resolution.match(/^(\d+)\s*[x×]\s*(\d+)$/i);
          if (resMatch) {
            streamState.width = Number(resMatch[1]);
            streamState.height = Number(resMatch[2]);
            if (!streamState.hasServerPresets && streamState.width > 0 && streamState.height > 0) {
              streamState.nativeWidth = streamState.nativeWidth || streamState.width;
              streamState.nativeHeight = streamState.nativeHeight || streamState.height;
              streamState.presets = ctx.fn.buildFallbackPresets(
                streamState.width,
                streamState.height
              );
            }
            ctx.fn.renderAllResolutionLists();
            hudRenderedRes = true;
          }
        }
        if (enteredActiveFromHud && !hudRenderedRes) ctx.fn.renderAllResolutionLists();
        ctx.fn.syncTransportUi(data.transport);
        applySavedSessionPrefsIfReady();
        ctx.fn.requestSessionDisplaysOnce();
        ctx.fn.applyHudSnapshot(data);
        return;
      }
      if (upd.kind === 'session_switching') {
        state.sessionSwitchingPending = true;
        state.sessionLifecycleState = 'reconnecting';
        state.realSessionActive = false;
        state.seenNegotiated = false;
        state.pendingUserCodecTarget = null;
        state.userPinnedCodec = null;
        state.codecChoiceState = null;
        state.codecReprobePending = false;
        state.lastCodecChoiceFeedbackKey = '';
        ctx.fn.syncCodecMenuUi();
        ctx.fn.renderAllResolutionLists();
        ctx.fn.showStageOverlay(
          'reconnecting',
          data.reason || '远端正在切换系统桌面，自动重连中…',
          ''
        );
        return;
      }
      if (upd.kind === 'tool_permissions_updated') {
        ctx.fn.applyToolPermissionsData(data);
        return;
      }
      if (upd.kind === 'tool_permission_denied') {
        var deniedUi = (data && (data.ui_error || data.uiError)) || null;
        if (data && data.channel === 1) {
          state.toolPermissions.allowFileTransfer = false;
          ctx.fn.syncToolPermissionsUi();
        } else if (data && data.channel === 2) {
          state.toolPermissions.allowTerminal = false;
          ctx.fn.syncToolPermissionsUi();
        } else if (data && data.channel === 3) {
          state.toolPermissions.allowPortMap = false;
          ctx.fn.syncToolPermissionsUi();
        }
        if (ErrorDisplay && deniedUi) {
          ErrorDisplay.showToast(deniedUi, { toastFn: toast });
        } else {
          var chName = ErrorDisplay ? ErrorDisplay.channelLabel(data && data.channel) : '远程工具';
          toast('被控端已禁止本次远程协助使用' + chName);
        }
        return;
      }
      if (upd.kind === 'disconnected') {
        handleDisconnectedUpdate(data);
        return;
      }
      if (upd.kind === 'ended') {
        handleEndedUpdate(data);
      }
    }

    function fetchInitialSessionSnapshot() {
      if (typeof Bridge.sessionSnapshot !== 'function') return;
      Bridge.sessionSnapshot()
        .then(function (snap) {
          if (!snap || !snap.kind) return;
          /* 若监听已先收到更晚的活跃/终态事件，勿用过期的 connecting 或重复 negotiated 快照回退覆盖 aux 状态 */
          if (snap.kind === 'connecting' && state.sessionLifecycleState !== 'idle') return;
          if (snap.kind === 'negotiated' && state.seenNegotiated) return;
          handleSessionUpdate(snap);
        })
        .catch(function () {});
    }

    /* ── Tauri 启动期偏好拉取 & 事件监听接线 ──────────────────── */
    if (IS_TAURI && typeof Bridge.getAppPrefs === 'function') {
      Bridge.getAppPrefs()
        .then(function (prefs) {
          if (!prefs || typeof prefs !== 'object') return;
          ctx.fn.applyHudVisibility(prefs.showHud !== false, false);
          ctx.fn.applyLockOnExit(Boolean(prefs.lockOnExit), false, false);
          if (typeof ctx.fn.applyStillRefinementEnabled === 'function') {
            ctx.fn.applyStillRefinementEnabled(prefs.stillRefinementEnabled !== false, false, false);
          }
          if (typeof ctx.fn.syncCodecPrefUi === 'function') {
            ctx.fn.syncCodecPrefUi(prefs.codecSelectionPref || 'auto');
          }
          if (prefs.bitratePreset || prefs.bitrateBps) {
            ctx.fn.syncBitrateMenuUi(prefs.bitratePreset || prefs.bitrateBps);
          } else {
            ctx.fn.syncBitrateMenuUi('auto');
          }
          var savedFps = Number(prefs.fps);
          if (
            isFinite(savedFps) &&
            savedFps > 0 &&
            !state.seenNegotiated &&
            !state.hasDisplayConfig
          ) {
            streamState.fps = savedFps;
            ctx.fn.syncFpsMenuUi(savedFps);
          }
          var rw = Number(prefs.resolutionWidth);
          var rh = Number(prefs.resolutionHeight);
          if (isFinite(rw) && rw > 0 && isFinite(rh) && rh > 0) {
            state.preferredResolution = { width: rw, height: rh };
            ctx.fn.maybeAutoApplySavedResolution();
          }
          state.startupAutoApplyRollbacks = {
            privacy: {
              mode: privacyState.mode,
              preset: privacyState.preset,
              customDataUrl: privacyState.customDataUrl
            },
            hostAudio: {
              muted: hostAudioState.muted,
              restoreOnExit: hostAudioState.restoreOnExit
            },
            mouse: {
              mouseMode: peripheralsState.mouseMode
            },
            shortcuts: {
              sendSystemShortcuts: peripheralsState.sendSystemShortcuts,
              shortcutExceptions: peripheralsState.shortcutExceptions.slice()
            }
          };
          if (typeof prefs.privacyMode === 'string') {
            privacyState.mode = prefs.privacyMode;
          }
          if (typeof prefs.privacyPreset === 'string' && prefs.privacyPreset) {
            privacyState.preset = ns.normalizePrivacyPreset(prefs.privacyPreset);
          }
          if (typeof prefs.hostMuteOnConnect === 'boolean') {
            hostAudioState.muted = prefs.hostMuteOnConnect;
          }
          if (typeof prefs.hostRestoreAudioOnExit === 'boolean') {
            hostAudioState.restoreOnExit = prefs.hostRestoreAudioOnExit;
          }
          if (typeof prefs.sendSystemShortcuts === 'boolean') {
            peripheralsState.sendSystemShortcuts = prefs.sendSystemShortcuts;
          }
          if (Array.isArray(prefs.shortcutExceptions)) {
            peripheralsState.shortcutExceptions = prefs.shortcutExceptions.slice();
          }
          if (typeof prefs.mouseMode === 'string' && prefs.mouseMode) {
            peripheralsState.mouseMode = prefs.mouseMode;
          }
          if (
            !state.hasActiveSessionConnectionMode &&
            typeof prefs.connectionMode === 'string' &&
            prefs.connectionMode
          ) {
            ctx.fn.syncConnectionModeUi(prefs.connectionMode);
          }
          state.prefsLoaded = true;
          ctx.fn.syncPrivacyAndHostAudioUi();
          ctx.fn.syncPeripheralsUi();
          applySavedSessionPrefsIfReady();
          ctx.fn.maybeSyncAutoBitrate();
        })
        .catch(function () {});
    }

    if (IS_TAURI && typeof Bridge.getPrivacyCustomImage === 'function') {
      Bridge.getPrivacyCustomImage()
        .then(function (dataUrl) {
          if (typeof dataUrl === 'string' && dataUrl.indexOf('data:image/') === 0) {
            privacyState.customDataUrl = dataUrl;
            ctx.fn.syncPrivacyModalUi();
          }
        })
        .catch(function () {});
    }

    if (IS_TAURI) {
      var applyActiveSessionMeta = function (info, resetToolPermissionsWhenInactive) {
        if (!info || typeof info !== 'object') return;
        if (!info.active) {
          if (resetToolPermissionsWhenInactive) {
            state.toolPermissions = {
              allowFileTransfer: true,
              allowTerminal: true,
              allowPortMap: true
            };
            ctx.fn.syncToolPermissionsUi();
          }
          return;
        }
        if (typeof info.connectionMode === 'string' && info.connectionMode) {
          state.hasActiveSessionConnectionMode = true;
          ctx.fn.syncConnectionModeUi(info.connectionMode);
        }
        state.hasActiveSessionSecurity = true;
        if (typeof info.mtlsActive === 'boolean' && info.connected) {
          linkSecurityState.encryptConnection = info.mtlsActive;
        } else if (typeof info.encryptConnection === 'boolean') {
          linkSecurityState.encryptConnection = info.encryptConnection;
        }
        if (info.peerCertFingerprint) {
          linkSecurityState.peerFingerprint = String(info.peerCertFingerprint);
        }
        if (info.transport) {
          linkSecurityState.transport = info.transport;
        }
        ctx.fn.syncLinkSecurityUi();
        if (typeof info.watchOnly === 'boolean') {
          ctx.fn.setWatchMode(info.watchOnly);
        }
        if (typeof info.audioEnabled === 'boolean') {
          state.remoteAudioMuted = !info.audioEnabled;
          ctx.fn.syncSecurityState();
        }
        if (typeof info.clipboardEnabled === 'boolean') {
          state.clipboardEnabled = info.clipboardEnabled;
          ctx.fn.syncClipboardMenuUi();
        }
        if (info.toolPermissions) {
          ctx.fn.applyToolPermissionsData(info.toolPermissions);
        }
      };

      if (typeof Bridge.getActiveSessionInfo === 'function') {
        Bridge.getActiveSessionInfo().then(function (info) { applyActiveSessionMeta(info, false); }).catch(function () {});
      }
      if (typeof Bridge.onActiveSessionState === 'function') {
        Bridge.onActiveSessionState(function (info) { applyActiveSessionMeta(info, true); });
      }

      /* Review M8 / #1：先完成事件监听注册，再拉取会话快照（含后端 last_terminal_error 补发），
       * 消除 listen 异步注册与 sessionSnapshot 之间的竞态窗口 */
      var sessionUpdateListenPromise = Bridge.onSessionUpdate(handleSessionUpdate);
      if (sessionUpdateListenPromise && typeof sessionUpdateListenPromise.then === 'function') {
        sessionUpdateListenPromise.then(fetchInitialSessionSnapshot, fetchInitialSessionSnapshot);
      } else {
        fetchInitialSessionSnapshot();
      }

      if (typeof Bridge.onUpdateRestartRequired === 'function') {
        Bridge.onUpdateRestartRequired(function (payload) {
          var ver = payload && payload.latestVersion ? String(payload.latestVersion).trim() : '';
          toast(
            ver
              ? '应用已在后台更新至 v' + ver + '，当前远控结束后重启即可生效'
              : '应用已在后台更新至新版，当前远控结束后重启即可生效'
          );
        });
      }

      if (typeof Bridge.onLockOnExitPref === 'function') {
        Bridge.onLockOnExitPref(function (enabled) {
          if (typeof enabled === 'boolean' && typeof ctx.fn.applyLockOnExit === 'function') {
            ctx.fn.applyLockOnExit(enabled, false, false);
          }
        });
      }

      if (typeof Bridge.onStillRefinementPref === 'function') {
        Bridge.onStillRefinementPref(function (enabled) {
          if (
            typeof enabled === 'boolean' &&
            typeof ctx.fn.applyStillRefinementEnabled === 'function'
          ) {
            state.stillRefinementEnabled = enabled;
            if (typeof ctx.fn.syncStillRefinementUi === 'function') {
              ctx.fn.syncStillRefinementUi();
            }
          }
        });
      }

      if (typeof Bridge.getSessionHostVersion === 'function') {
        Bridge.getSessionHostVersion()
          .then(function (hv) {
            if (hv) {
              remoteUpdateState.hostVersion = hv;
              if (typeof ctx.fn.ensureLatestReleaseForHost === 'function') {
                ctx.fn.ensureLatestReleaseForHost(hv, true);
              }
              ctx.fn.syncRemoteUpdateUi();
              if (typeof ctx.fn.syncPeerStillRefinementFromHostVersion === 'function') {
                ctx.fn.syncPeerStillRefinementFromHostVersion(hv);
              }
            }
          })
          .catch(function () {});
      }

      ctx.fn.reportStageRect();
    }

    ctx.fn.applySavedSessionPrefsIfReady = applySavedSessionPrefsIfReady;
    ctx.fn.scheduleSessionSwitchRetry = scheduleSessionSwitchRetry;
    ctx.fn.resetSessionControlsForNewSession = resetSessionControlsForNewSession;
    ctx.fn.applyMediaStreamActive = applyMediaStreamActive;
    ctx.fn.handleSessionUpdate = handleSessionUpdate;
    ctx.fn.fetchInitialSessionSnapshot = fetchInitialSessionSnapshot;
  }

  ns.initLifecycle = initLifecycle;
})();
