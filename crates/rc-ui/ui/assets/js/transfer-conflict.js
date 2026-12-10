/* transfer-conflict.js —— W2 文件传输同名冲突检测、乱序对账与确认/重试弹窗
 *
 * 加载顺序（由 transfer.html 维护）：
 *   1. transfer-render.js   —— 共享状态、渲染与格式化
 *   2. transfer-conflict.js —— 本模块（冲突检测、批次策略、乱序缓存与确认弹窗）
 *   3. transfer-actions.js  —— 目录加载、实时传输触发与面板事件
 *   4. transfer.js          —— 会话同步、事件分发与 init 启动入口
 *
 * 安全与乱序不变量：
 *   - 仅锚定 `file.already_exists` 前缀识别冲突，排除 `自动重命名尝试次数已达上限` 避免死循环；
 *   - 支持上传/下载同步拒收与异步终态早于 Promise 返回的乱序到达（`earlyTerminalById` + `conflictSessionEpoch`）；
 *   - 绝不对 `mergeTransfers` 加载的历史失败快照误弹冲突框；
 *   - 重试前统一强检 `isRemoteReady()` 并串行先删除旧失败占位行再带 `conflictPolicy` 重发；
 *   - 对 `transfer-actions.js` 函数一律运行期经 `ns.xxx` 动态调用。
 */
(function () {
  'use strict';

  var ns = (globalThis.__rcTransfer = globalThis.__rcTransfer || {});
  var Bridge = ns.Bridge;
  var state = ns.state;
  var toast = ns.toast;
  var isRemoteReady = ns.isRemoteReady;
  var scheduleQueueUpdate = ns.scheduleQueueUpdate;

  var CONFLICT_PREFIX = 'file.already_exists';
  var AUTO_RENAME_EXHAUSTED_PREFIX = 'file.already_exists: 自动重命名尝试次数已达上限';
  var MAX_EARLY_TERMINAL = 256;
  var MAX_PENDING_META = 512;
  var MAX_BATCH_POLICIES = 64;

  var conflictSessionEpoch = 0;
  var nextBatchSeq = 0;
  var pendingConflictMeta = Object.create(null);
  var pendingMetaOrder = [];
  var earlyTerminalById = Object.create(null);
  var earlyTerminalOrder = [];
  var batchPendingStarts = Object.create(null);
  var batchPolicy = Object.create(null);
  var batchPolicyOrder = [];
  var conflictQueue = [];
  var activeConflict = null;

  var backdropEl = null;
  var descEl = null;
  var applyAllWrapEl = null;
  var applyAllInputEl = null;
  var skipBtn = null;
  var renameBtn = null;
  var overwriteBtn = null;

  function hasAnchoredConflictPrefix(text) {
    if (typeof text !== 'string') return false;
    var trimmed = text.trim();
    if (trimmed.indexOf(CONFLICT_PREFIX) !== 0) return false;
    if (trimmed.length === CONFLICT_PREFIX.length) return true;
    var ch = trimmed.charAt(CONFLICT_PREFIX.length);
    return ch === ':' || ch === '：';
  }

  function extractErrorTexts(errOrText) {
    var out = [];
    if (typeof errOrText === 'string') {
      out.push(errOrText);
      return out;
    }
    if (!errOrText || typeof errOrText !== 'object') return out;
    if (typeof errOrText.message === 'string') out.push(errOrText.message);
    if (typeof errOrText.detail === 'string') out.push(errOrText.detail);
    var ui = errOrText.uiError || errOrText.ui_error;
    if (ui && typeof ui === 'object') {
      if (typeof ui.detail === 'string') out.push(ui.detail);
      if (typeof ui.message === 'string') out.push(ui.message);
    }
    return out;
  }

  function isFileConflictError(errOrText) {
    var ui =
      (errOrText && typeof errOrText === 'object' ? errOrText.uiError || errOrText.ui_error : null) ||
      (ns.ErrorDisplay && typeof ns.ErrorDisplay.extractUiError === 'function'
        ? ns.ErrorDisplay.extractUiError(errOrText)
        : null);
    if (ui && ui.code === 'tool.forbidden') {
      return false;
    }
    var texts = extractErrorTexts(errOrText);
    if (!texts.length) return false;
    var matchedConflict = false;
    for (var i = 0; i < texts.length; i += 1) {
      var trimmed = texts[i].trim();
      if (trimmed.indexOf(AUTO_RENAME_EXHAUSTED_PREFIX) === 0) {
        return false;
      }
      if (hasAnchoredConflictPrefix(trimmed)) {
        matchedConflict = true;
      }
    }
    return matchedConflict;
  }

  function getConflictSessionEpoch() {
    return conflictSessionEpoch;
  }

  function beginConflictBatch(fileCount) {
    nextBatchSeq += 1;
    var batchId = String(nextBatchSeq);
    batchPendingStarts[batchId] = Math.max(0, Number(fileCount || 0));
    return batchId;
  }

  function countSameBatchRemaining(batchId) {
    var count = Number(batchPendingStarts[batchId] || 0);
    for (var i = 0; i < conflictQueue.length; i += 1) {
      if (conflictQueue[i].batchId === batchId) count += 1;
    }
    var keys = Object.keys(pendingConflictMeta);
    for (var j = 0; j < keys.length; j += 1) {
      var meta = pendingConflictMeta[keys[j]];
      if (meta && meta.batchId === batchId) count += 1;
    }
    return count;
  }

  function maybePruneBatchPolicy(batchId) {
    if (!batchId) return;
    if (activeConflict && activeConflict.batchId === batchId) return;
    if (countSameBatchRemaining(batchId) > 0) return;
    delete batchPendingStarts[batchId];
    if (batchPolicy[batchId] !== undefined) {
      delete batchPolicy[batchId];
      var idx = batchPolicyOrder.indexOf(batchId);
      if (idx >= 0) batchPolicyOrder.splice(idx, 1);
    }
  }

  function setBatchPolicy(batchId, policy) {
    if (!batchId || !policy) return;
    if (batchPolicy[batchId] === undefined) {
      batchPolicyOrder.push(batchId);
      while (batchPolicyOrder.length > MAX_BATCH_POLICIES) {
        var oldest = batchPolicyOrder.shift();
        if (oldest !== undefined) delete batchPolicy[oldest];
      }
    }
    batchPolicy[batchId] = policy;
  }

  function recordEarlyTerminal(transferId, status, hint) {
    var key = String(transferId);
    if (!earlyTerminalById[key]) {
      earlyTerminalOrder.push(key);
      while (earlyTerminalOrder.length > MAX_EARLY_TERMINAL) {
        var oldest = earlyTerminalOrder.shift();
        if (oldest !== undefined) delete earlyTerminalById[oldest];
      }
    }
    earlyTerminalById[key] = { status: status, hint: hint || '' };
  }

  function storePendingMeta(transferId, meta) {
    var key = String(transferId);
    if (!pendingConflictMeta[key]) {
      pendingMetaOrder.push(key);
      while (pendingMetaOrder.length > MAX_PENDING_META) {
        var oldest = pendingMetaOrder.shift();
        if (oldest !== undefined) {
          var evicted = pendingConflictMeta[oldest];
          delete pendingConflictMeta[oldest];
          if (evicted && evicted.batchId) {
            maybePruneBatchPolicy(evicted.batchId);
          }
        }
      }
    }
    pendingConflictMeta[key] = meta;
  }

  function executeConflictRetry(item, policy, epoch) {
    if (!item || (policy !== 'overwrite' && policy !== 'auto_rename')) return;
    if (epoch !== conflictSessionEpoch || !isRemoteReady()) {
      toast('远控会话未就绪，已中止重试');
      resetConflictState();
      return;
    }

    var removeFirst = Promise.resolve();
    if (item.failedTransferId != null) {
      var failedId = Number(item.failedTransferId);
      var beforeLen = state.queue.length;
      state.queue = state.queue.filter(function (row) {
        return row.id !== failedId;
      });
      if (state.queue.length !== beforeLen && typeof scheduleQueueUpdate === 'function') {
        scheduleQueueUpdate(null);
      }
      if (Bridge && typeof Bridge.fileRemoveTransfer === 'function') {
        removeFirst = Promise.resolve(Bridge.fileRemoveTransfer(failedId)).catch(function () {});
      }
    }

    var verb = item.side === 'local' ? '上传' : '下载';
    removeFirst
      .then(function () {
        if (epoch !== conflictSessionEpoch || !isRemoteReady()) {
          return null;
        }
        return item.side === 'local'
          ? Bridge.fileUpload(item.srcPath, item.dstDir, null, policy)
          : Bridge.fileDownload(item.srcPath, item.dstDir, null, policy);
      })
      .catch(function (err) {
        if (epoch !== conflictSessionEpoch) return;
        if (typeof ns.handleRemoteToolError === 'function') {
          ns.handleRemoteToolError(err, verb + '失败：');
        } else {
          toast(verb + '失败：' + String(err || '未知错误'));
        }
      });
  }

  function renderActiveConflictModal(isNewConflict) {
    if (!activeConflict || !backdropEl || !descEl) return;
    var item = activeConflict;
    var dirLabel = item.side === 'local' ? '上传至远端' : '下载至本机';
    var queuedExtra = conflictQueue.length;
    var desc =
      '目标位置已存在同名文件「' +
      item.name +
      '」（' +
      dirLabel +
      (queuedExtra > 0 ? '，另有 ' + queuedExtra + ' 个冲突待处理' : '') +
      '），请选择处理方式：';
    descEl.textContent = desc;

    var hasSiblingRemaining = countSameBatchRemaining(item.batchId) > 0;
    if (applyAllWrapEl) {
      applyAllWrapEl.hidden = !hasSiblingRemaining;
    }
    if (applyAllInputEl && (isNewConflict || !hasSiblingRemaining)) {
      applyAllInputEl.checked = false;
    }
    backdropEl.hidden = false;
    if (isNewConflict && skipBtn && typeof skipBtn.focus === 'function') {
      skipBtn.focus();
    }
  }

  function showNextConflictIfIdle() {
    if (activeConflict) {
      renderActiveConflictModal(false);
      return;
    }
    while (conflictQueue.length > 0) {
      var next = conflictQueue.shift();
      var savedPolicy = batchPolicy[next.batchId];
      if (savedPolicy === 'skip') {
        maybePruneBatchPolicy(next.batchId);
        continue;
      }
      if (savedPolicy === 'overwrite' || savedPolicy === 'auto_rename') {
        executeConflictRetry(next, savedPolicy, conflictSessionEpoch);
        maybePruneBatchPolicy(next.batchId);
        continue;
      }
      activeConflict = next;
      renderActiveConflictModal(true);
      return;
    }
    if (backdropEl) {
      backdropEl.hidden = true;
    }
  }

  function enqueueOrAutoResolveConflict(item) {
    if (!item) return;
    var savedPolicy = batchPolicy[item.batchId];
    if (savedPolicy === 'skip') {
      maybePruneBatchPolicy(item.batchId);
      return;
    }
    if (savedPolicy === 'overwrite' || savedPolicy === 'auto_rename') {
      executeConflictRetry(item, savedPolicy, conflictSessionEpoch);
      maybePruneBatchPolicy(item.batchId);
      return;
    }
    conflictQueue.push(item);
    showNextConflictIfIdle();
  }

  function applyConflictDecision(decision) {
    if (!activeConflict) return;
    var item = activeConflict;
    var applyAll = Boolean(
      applyAllInputEl && applyAllWrapEl && !applyAllWrapEl.hidden && applyAllInputEl.checked
    );
    var epoch = conflictSessionEpoch;
    activeConflict = null;
    if (backdropEl) {
      backdropEl.hidden = true;
    }

    if (applyAll) {
      setBatchPolicy(item.batchId, decision);
    }
    if (decision === 'overwrite' || decision === 'auto_rename') {
      executeConflictRetry(item, decision, epoch);
    }

    if (applyAll && conflictQueue.length > 0) {
      var remaining = [];
      for (var i = 0; i < conflictQueue.length; i += 1) {
        var queued = conflictQueue[i];
        if (queued.batchId === item.batchId) {
          if (decision === 'overwrite' || decision === 'auto_rename') {
            executeConflictRetry(queued, decision, epoch);
          }
        } else {
          remaining.push(queued);
        }
      }
      conflictQueue = remaining;
    }

    maybePruneBatchPolicy(item.batchId);
    showNextConflictIfIdle();
  }

  function registerPendingTransfer(transferId, meta, epoch) {
    if (epoch !== conflictSessionEpoch || transferId == null || !meta) return;
    var key = String(transferId);
    var early = earlyTerminalById[key];
    if (early) {
      delete earlyTerminalById[key];
      var eIdx = earlyTerminalOrder.indexOf(key);
      if (eIdx >= 0) earlyTerminalOrder.splice(eIdx, 1);
      if (early.status === 'failed' && meta.policy === 'fail' && isFileConflictError(early.hint)) {
        enqueueOrAutoResolveConflict({
          side: meta.side,
          srcPath: meta.srcPath,
          dstDir: meta.dstDir,
          name: meta.name,
          batchId: meta.batchId,
          failedTransferId: Number(transferId)
        });
      } else {
        maybePruneBatchPolicy(meta.batchId);
      }
      return;
    }
    storePendingMeta(transferId, meta);
  }

  function onSyncTransferConflict(item, epoch) {
    if (epoch !== conflictSessionEpoch || !item) return;
    enqueueOrAutoResolveConflict(item);
  }

  function onBatchStartSettled(batchId) {
    if (!batchId) return;
    if (batchPendingStarts[batchId] !== undefined) {
      batchPendingStarts[batchId] = Math.max(0, Number(batchPendingStarts[batchId]) - 1);
    }
    maybePruneBatchPolicy(batchId);
    if (activeConflict && activeConflict.batchId === batchId) {
      renderActiveConflictModal(false);
    }
  }

  function onTransferTerminal(mapped, allowEarlyCache) {
    if (!mapped || mapped.status === 'active' || mapped.id == null) return;
    var key = String(mapped.id);
    var meta = pendingConflictMeta[key];
    if (meta) {
      delete pendingConflictMeta[key];
      var mIdx = pendingMetaOrder.indexOf(key);
      if (mIdx >= 0) pendingMetaOrder.splice(mIdx, 1);
      if (mapped.status === 'failed' && meta.policy === 'fail' && isFileConflictError(mapped.hint)) {
        enqueueOrAutoResolveConflict({
          side: meta.side,
          srcPath: meta.srcPath,
          dstDir: meta.dstDir,
          name: meta.name,
          batchId: meta.batchId,
          failedTransferId: Number(mapped.id)
        });
      } else {
        maybePruneBatchPolicy(meta.batchId);
        if (activeConflict && activeConflict.batchId === meta.batchId) {
          renderActiveConflictModal(false);
        }
      }
      return;
    }
    if (allowEarlyCache) {
      recordEarlyTerminal(mapped.id, mapped.status, mapped.hint);
    }
  }

  function resetConflictState() {
    conflictSessionEpoch += 1;
    pendingConflictMeta = Object.create(null);
    pendingMetaOrder = [];
    earlyTerminalById = Object.create(null);
    earlyTerminalOrder = [];
    batchPendingStarts = Object.create(null);
    batchPolicy = Object.create(null);
    batchPolicyOrder = [];
    conflictQueue = [];
    activeConflict = null;
    if (backdropEl) {
      backdropEl.hidden = true;
    }
  }

  function setupConflictModal() {
    backdropEl = document.getElementById('tr-conflict-backdrop');
    descEl = document.getElementById('tr-conflict-desc');
    applyAllWrapEl = document.getElementById('tr-conflict-apply-all-wrap');
    applyAllInputEl = document.getElementById('tr-conflict-apply-all');
    skipBtn = document.getElementById('tr-conflict-skip');
    renameBtn = document.getElementById('tr-conflict-rename');
    overwriteBtn = document.getElementById('tr-conflict-overwrite');

    if (skipBtn) {
      skipBtn.addEventListener('click', function () {
        applyConflictDecision('skip');
      });
    }
    if (renameBtn) {
      renameBtn.addEventListener('click', function () {
        applyConflictDecision('auto_rename');
      });
    }
    if (overwriteBtn) {
      overwriteBtn.addEventListener('click', function () {
        applyConflictDecision('overwrite');
      });
    }
    if (backdropEl) {
      backdropEl.addEventListener('click', function (event) {
        if (event.target === backdropEl && activeConflict) {
          applyConflictDecision('skip');
        }
      });
    }
    document.addEventListener(
      'keydown',
      function (event) {
        if (event.key === 'Escape' && activeConflict && backdropEl && !backdropEl.hidden) {
          event.preventDefault();
          if (typeof event.stopPropagation === 'function') {
            event.stopPropagation();
          }
          if (typeof event.stopImmediatePropagation === 'function') {
            event.stopImmediatePropagation();
          }
          applyConflictDecision('skip');
        }
      },
      true
    );
  }

  ns.isFileConflictError = isFileConflictError;
  ns.getConflictSessionEpoch = getConflictSessionEpoch;
  ns.beginConflictBatch = beginConflictBatch;
  ns.onBatchStartSettled = onBatchStartSettled;
  ns.registerPendingTransfer = registerPendingTransfer;
  ns.onSyncTransferConflict = onSyncTransferConflict;
  ns.onTransferTerminal = onTransferTerminal;
  ns.resetConflictState = resetConflictState;
  ns.setupConflictModal = setupConflictModal;
})();
