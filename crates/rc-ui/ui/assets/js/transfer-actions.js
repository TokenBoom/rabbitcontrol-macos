/* transfer-actions.js —— W2 文件传输目录浏览、传输发起、面板交互与右键菜单
 *
 * 加载顺序（由 transfer.html 维护）：
 *   1. transfer-render.js  —— Mock 数据、共享状态、图标、格式化、双栏与队列渲染
 *   2. transfer-actions.js —— 本模块（目录加载、传输队列操作、面板事件、右键菜单）
 *   3. transfer.js         —— 会话状态同步、传输事件分发与 init 启动入口
 */
(function () {
  'use strict';

  var ns = (globalThis.__rcTransfer = globalThis.__rcTransfer || {});
  var Bridge = ns.Bridge;
  var IS_TAURI = ns.IS_TAURI;
  var ErrorDisplay = ns.ErrorDisplay;
  var REMOTE_REQ_TIMEOUT_MS = ns.REMOTE_REQ_TIMEOUT_MS;
  var state = ns.state;
  var MOCK = ns.MOCK;

  var toast = ns.toast;
  var errMessage = ns.errMessage;
  var handleRemoteToolError = ns.handleRemoteToolError;
  var mapEntries = ns.mapEntries;
  var mapTransferItem = ns.mapTransferItem;
  var isRemoteReady = ns.isRemoteReady;
  var defaultFileForbiddenUiError = ns.defaultFileForbiddenUiError;
  var syncTransferBanner = ns.syncTransferBanner;
  var parentDir = ns.parentDir;
  var renderPane = ns.renderPane;
  var entrySelectionKey = ns.entrySelectionKey;
  var clearPaneSelection = ns.clearPaneSelection;
  var setPaneKeySelected = ns.setPaneKeySelected;
  var nextMockRowId = ns.nextMockRowId;
  var queueRowKey = ns.queueRowKey;
  var scheduleQueueUpdate = ns.scheduleQueueUpdate;
  var reconcileQueueRender = ns.reconcileQueueRender;
  var renderQueue = ns.renderQueue;
  var checkedFiles = ns.checkedFiles;
  var clearPaneChecks = ns.clearPaneChecks;
  var syncSendState = ns.syncSendState;
  var settleAll = ns.settleAll;
  var sortQueueDesc = ns.sortQueueDesc;

  var isFileConflictError = ns.isFileConflictError;
  var getConflictSessionEpoch = ns.getConflictSessionEpoch;
  var beginConflictBatch = ns.beginConflictBatch;
  var onBatchStartSettled = ns.onBatchStartSettled;
  var registerPendingTransfer = ns.registerPendingTransfer;
  var onSyncTransferConflict = ns.onSyncTransferConflict;
  var onTransferTerminal = ns.onTransferTerminal;
  var resetConflictState = ns.resetConflictState;

  var AUTO_REFRESH_DEBOUNCE_MS = 150;

  function clearPaneRefreshTimer(pane) {
    if (!pane) return;
    if (pane.refreshDebounceId) {
      window.clearTimeout(pane.refreshDebounceId);
      pane.refreshDebounceId = 0;
    }
    pane.refreshExpectedDir = '';
  }

  function schedulePaneRefresh(side, expectedDir) {
    var pane = side === 'local' ? state.panes.local : state.panes.remote;
    if (!pane) return;
    var target = expectedDir != null ? String(expectedDir) : pane.dir;
    if (!target || pane.dir !== target) return;
    if (side === 'remote' && IS_TAURI && !isRemoteReady()) return;
    if (pane.loading && pane.targetDir && pane.targetDir !== target) return;

    clearPaneRefreshTimer(pane);
    pane.refreshExpectedDir = target;
    pane.refreshDebounceId = window.setTimeout(function () {
      var expected = pane.refreshExpectedDir;
      pane.refreshDebounceId = 0;
      pane.refreshExpectedDir = '';
      if (!expected || pane.dir !== expected) return;
      if (side === 'remote' && IS_TAURI && !isRemoteReady()) return;
      if (pane.loading && pane.targetDir && pane.targetDir !== expected) return;
      if (side === 'local') {
        loadLocalDir(expected, false);
      } else {
        loadRemoteDir(expected, false);
      }
    }, AUTO_REFRESH_DEBOUNCE_MS);
  }

  function pathBasename(path) {
    if (!path) return '';
    var cleaned = String(path).replace(/[\\/]+$/, '');
    var idx = Math.max(cleaned.lastIndexOf('/'), cleaned.lastIndexOf('\\'));
    return idx >= 0 ? cleaned.slice(idx + 1) : cleaned;
  }

  function consumeMkdirTimer(path) {
    var timers = state.panes.remote.mkdirTimers;
    if (!Array.isArray(timers) || !timers.length) return;
    var base = pathBasename(path);
    var matchIdx = -1;
    if (base) {
      for (var i = 0; i < timers.length; i += 1) {
        if (timers[i].name === base) {
          matchIdx = i;
          break;
        }
      }
    }
    var removed = matchIdx >= 0 ? timers.splice(matchIdx, 1)[0] : timers.shift();
    if (removed && removed.id) {
      window.clearTimeout(removed.id);
      removed.id = 0;
    }
  }

  function applyFileTransferPermission(allowed, uiErr) {
    var remoteSession = state.remoteSession;
    var nextAllowed = allowed !== false;
    var prevAllowed = remoteSession.allowFileTransfer;
    remoteSession.allowFileTransfer = nextAllowed;
    if (!nextAllowed) {
      if (typeof resetConflictState === 'function') resetConflictState();
      var effectiveUi =
        (ErrorDisplay && ErrorDisplay.extractUiError(uiErr)) ||
        remoteSession.permissionUiError ||
        defaultFileForbiddenUiError();
      remoteSession.permissionUiError = effectiveUi;
      syncTransferBanner();
      resetRemotePaneDisconnected(
        (effectiveUi && effectiveUi.message) || '被控端已禁止本次远程协助使用文件传输',
        false
      );
      return;
    }
    remoteSession.permissionUiError = null;
    syncTransferBanner();
    if (!prevAllowed && isRemoteReady()) {
      syncSendState();
      loadRemoteDir(null, false);
    } else {
      syncSendState();
    }
  }

  function loadLocalDir(path, pushHistory) {
    var pane = state.panes.local;
    var nextTarget = path == null ? pane.dir : String(path);
    clearPaneRefreshTimer(pane);
    pane.targetDir = nextTarget;
    var prevDir = pushHistory && pane.dir && pane.dir !== path ? pane.dir : null;
    var seq = ++pane.reqSeq;
    pane.loading = true;
    pane.error = '';
    pane.mkdirOpen = false;
    renderPane(pane);

    Bridge.fileListLocal(path == null ? null : path).then(
      function (res) {
        if (seq !== pane.reqSeq) return;
        var nextDir = (res && res.path) || '';
        if (prevDir && prevDir !== nextDir) {
          pane.history.push(prevDir);
        }
        pane.loading = false;
        pane.error = '';
        pane.dir = nextDir;
        pane.targetDir = nextDir;
        pane.files = mapEntries((res && res.entries) || []);
        renderPane(pane);
      },
      function (err) {
        if (seq !== pane.reqSeq) return;
        pane.loading = false;
        pane.targetDir = pane.dir;
        pane.error = errMessage(err);
        pane.files = [];
        renderPane(pane);
        toast(pane.error);
      }
    );
  }

  function clearRemoteTimers() {
    var remote = state.panes.remote;
    window.clearTimeout(remote.timeoutId);
    remote.timeoutId = 0;
    clearPaneRefreshTimer(remote);
    if (Array.isArray(remote.mkdirTimers)) {
      remote.mkdirTimers.forEach(function (entry) {
        if (entry && entry.id) {
          window.clearTimeout(entry.id);
        }
      });
      remote.mkdirTimers = [];
    }
  }

  function loadRemoteDir(path, pushHistory) {
    var pane = state.panes.remote;
    var remoteSession = state.remoteSession;
    if (IS_TAURI && !isRemoteReady()) {
      pane.loading = false;
      pane.targetDir = pane.dir;
      pane.error = remoteSession.watchOnly
        ? '当前为只读观看模式，无法使用文件传输'
        : !remoteSession.allowFileTransfer
          ? (remoteSession.permissionUiError && remoteSession.permissionUiError.message) ||
            '被控端已禁止本次远程协助使用文件传输'
          : remoteSession.phase === 'reconnecting'
            ? '连接中断，正在自动重连 (' +
              (remoteSession.reconnectingAttempt || 1) +
              '/' +
              (remoteSession.reconnectingMax || 8) +
              ')…'
            : remoteSession.active
              ? '正在建立安全连接…'
              : remoteSession.endedReason || '请先建立远控会话';
      renderPane(pane);
      return;
    }
    var nextTarget = path == null ? pane.dir : String(path);
    clearPaneRefreshTimer(pane);
    pane.targetDir = nextTarget;
    var seq = ++pane.reqSeq;
    pane.pendingHistoryDir = pushHistory && pane.dir && pane.dir !== path ? pane.dir : null;
    pane.pendingRemoteResponses += 1;
    pane.loading = true;
    pane.error = '';
    pane.mkdirOpen = false;
    pane.editingPath = false;
    renderPane(pane);

    window.clearTimeout(pane.timeoutId);
    pane.timeoutId = window.setTimeout(function () {
      if (seq !== pane.reqSeq || !pane.loading) return;
      pane.timeoutId = 0;
      pane.pendingHistoryDir = null;
      pane.loading = false;
      pane.targetDir = pane.dir;
      pane.error = '远端响应超时，请点击刷新重试';
      renderPane(pane);
      toast('远端目录读取超时');
    }, REMOTE_REQ_TIMEOUT_MS);

    Bridge.fileListRemote(path == null ? null : path).catch(function (err) {
      pane.pendingRemoteResponses = Math.max(0, pane.pendingRemoteResponses - 1);
      if (seq !== pane.reqSeq) return;
      window.clearTimeout(pane.timeoutId);
      pane.timeoutId = 0;
      pane.pendingHistoryDir = null;
      pane.loading = false;
      pane.targetDir = pane.dir;
      var msg = handleRemoteToolError(err, '');
      if (remoteSession.allowFileTransfer) {
        pane.error = msg;
        pane.files = [];
        renderPane(pane);
      }
    });
  }

  function upsertTransfer(rawItem) {
    var queue = state.queue;
    var panes = state.panes;
    var mapped = mapTransferItem(rawItem);
    var prevStatus = null;
    var foundIdx = -1;
    for (var i = 0; i < queue.length; i += 1) {
      if (queue[i].id === mapped.id) {
        prevStatus = queue[i].status;
        foundIdx = i;
        break;
      }
    }
    if (foundIdx >= 0) {
      queue[foundIdx] = mapped;
      scheduleQueueUpdate(queueRowKey(mapped));
    } else {
      queue.push(mapped);
      sortQueueDesc();
      scheduleQueueUpdate(null);
    }

    if (prevStatus !== 'done' && mapped.status === 'done') {
      if (mapped.direction === 'upload' && panes.remote.dir) {
        schedulePaneRefresh('remote', panes.remote.dir);
      } else if (mapped.direction === 'download' && panes.local.dir) {
        schedulePaneRefresh('local', panes.local.dir);
      }
    }
    if (mapped.status !== 'active' && typeof onTransferTerminal === 'function') {
      onTransferTerminal(mapped, true);
    }
  }

  function mergeTransfers(items, suppressRefresh) {
    if (!Array.isArray(items)) return;
    var queue = state.queue;
    var panes = state.panes;
    var seenIds = Object.create(null);
    var refreshRemote = false;
    var refreshLocal = false;
    var terminalItems = [];

    items.forEach(function (rawItem) {
      var mapped = mapTransferItem(rawItem);
      seenIds[mapped.id] = true;
      var prevStatus = null;
      var foundIdx = -1;
      for (var i = 0; i < queue.length; i += 1) {
        if (queue[i].id === mapped.id) {
          prevStatus = queue[i].status;
          foundIdx = i;
          break;
        }
      }
      if (foundIdx >= 0) {
        queue[foundIdx] = mapped;
      } else {
        queue.push(mapped);
      }
      if (!suppressRefresh && prevStatus !== 'done' && mapped.status === 'done') {
        if (mapped.direction === 'upload' && panes.remote.dir) {
          refreshRemote = true;
        } else if (mapped.direction === 'download' && panes.local.dir) {
          refreshLocal = true;
        }
      }
      if (mapped.status !== 'active') {
        terminalItems.push(mapped);
      }
    });

    state.queue = queue.filter(function (row) {
      return Boolean(seenIds[row.id]);
    });
    sortQueueDesc();
    reconcileQueueRender();

    if (typeof onTransferTerminal === 'function') {
      terminalItems.forEach(function (mapped) {
        onTransferTerminal(mapped, false);
      });
    }

    if (refreshRemote && panes.remote.dir) {
      schedulePaneRefresh('remote', panes.remote.dir);
    }
    if (refreshLocal && panes.local.dir) {
      schedulePaneRefresh('local', panes.local.dir);
    }
  }

  function resetRemotePaneDisconnected(message, failQueue) {
    clearRemoteTimers();
    if (typeof resetConflictState === 'function') resetConflictState();
    var pane = state.panes.remote;
    pane.reqSeq += 1;
    pane.pendingRemoteResponses = 0;
    pane.pendingHistoryDir = null;
    pane.loading = false;
    pane.mkdirOpen = false;
    pane.editingPath = false;
    pane.dir = '';
    pane.targetDir = '';
    pane.files = [];
    clearPaneSelection(pane);
    pane.history = [];
    pane.error = message;

    var queueChanged = false;
    if (failQueue) {
      state.queue.forEach(function (row) {
        if (row.status === 'active') {
          row.status = 'failed';
          row.hint = '会话已断开';
          queueChanged = true;
        }
      });
    }
    renderPane(pane);
    if (queueChanged) {
      renderQueue();
    }
    syncSendState();
  }

  function triggerSessionReconnect() {
    if (!IS_TAURI) return;
    var remoteSession = state.remoteSession;
    var fn =
      typeof Bridge.triggerReconnectNow === 'function'
        ? Bridge.triggerReconnectNow
        : typeof Bridge.reconnectLastSession === 'function'
          ? Bridge.reconnectLastSession
          : null;
    if (!fn) {
      toast('当前版本暂不支持自动重连，请从主窗口重新连接');
      return;
    }
    remoteSession.active = true;
    remoteSession.connected = false;
    remoteSession.phase = 'connecting';
    remoteSession.endedReason = '';
    remoteSession.endedUiError = null;
    syncTransferBanner();
    resetRemotePaneDisconnected('正在建立安全连接…', false);
    toast('正在重新连接…');
    fn().catch(function (err) {
      var msg = errMessage(err);
      remoteSession.active = false;
      remoteSession.connected = false;
      remoteSession.phase = 'ended';
      remoteSession.endedReason = msg;
      resetRemotePaneDisconnected(msg, false);
      toast(msg);
    });
  }

  /* ── 发送入队（Mock 与 Tauri 双路径） ───────────────────── */

  function enqueueMock(files, indices, isDownload) {
    if (!indices.length) return;
    indices.forEach(function (index) {
      var file = files[index];
      if (!file) return;
      state.queue.push({
        _mockId: nextMockRowId(),
        name: file.name,
        direction: isDownload ? 'download' : 'upload',
        status: 'done',
        size: file.size,
        from: (isDownload ? MOCK.REMOTE_DIR : MOCK.LOCAL_DIR) + '/' + file.name,
        to: (isDownload ? MOCK.LOCAL_DIR : MOCK.REMOTE_DIR) + '/' + file.name
      });
    });
    renderQueue();
    toast('已加入传输队列');
  }

  function startRealTransfer(side) {
    var remoteSession = state.remoteSession;
    var panes = state.panes;
    if (!remoteSession.allowFileTransfer) {
      applyFileTransferPermission(false, remoteSession.permissionUiError);
      toast(
        (remoteSession.permissionUiError && remoteSession.permissionUiError.message) ||
          '被控端已禁止本次远程协助使用文件传输'
      );
      return;
    }
    var srcPane = side === 'local' ? panes.local : panes.remote;
    var dstPane = side === 'local' ? panes.remote : panes.local;
    var indices = checkedFiles(srcPane.el);
    if (!indices.length) return;

    if (!dstPane.dir) {
      toast(side === 'local' ? '请先建立远控会话' : '本机目标目录未就绪');
      return;
    }

    var selectedFiles = [];
    var skippedDirs = 0;
    indices.forEach(function (idx) {
      var entry = srcPane.files[idx];
      if (!entry) return;
      if (entry.folder) {
        skippedDirs += 1;
      } else {
        selectedFiles.push(entry);
      }
    });

    if (!selectedFiles.length) {
      toast('暂不支持直接传输文件夹，请进入文件夹后选择文件');
      return;
    }

    clearPaneChecks(srcPane.el);

    var dstDir = dstPane.dir;
    var epoch = typeof getConflictSessionEpoch === 'function' ? getConflictSessionEpoch() : 0;
    var batchId = typeof beginConflictBatch === 'function' ? beginConflictBatch(selectedFiles.length) : '';

    var promises = selectedFiles.map(function (file) {
      var req =
        side === 'local'
          ? Bridge.fileUpload(file.path, dstDir, null, 'fail')
          : Bridge.fileDownload(file.path, dstDir, null, 'fail');
      return Promise.resolve(req).then(
        function (transferId) {
          if (typeof registerPendingTransfer === 'function') {
            registerPendingTransfer(
              transferId,
              {
                side: side,
                srcPath: file.path,
                dstDir: dstDir,
                name: file.name,
                batchId: batchId,
                policy: 'fail'
              },
              epoch
            );
          }
          if (typeof onBatchStartSettled === 'function') onBatchStartSettled(batchId);
          return { kind: 'started', id: transferId };
        },
        function (err) {
          if (typeof isFileConflictError === 'function' && isFileConflictError(err)) {
            if (typeof onSyncTransferConflict === 'function') {
              onSyncTransferConflict(
                {
                  side: side,
                  srcPath: file.path,
                  dstDir: dstDir,
                  name: file.name,
                  batchId: batchId,
                  failedTransferId: null
                },
                epoch
              );
            }
            if (typeof onBatchStartSettled === 'function') onBatchStartSettled(batchId);
            return { kind: 'conflict' };
          }
          if (typeof onBatchStartSettled === 'function') onBatchStartSettled(batchId);
          return { kind: 'error', reason: err, name: file.name };
        }
      );
    });

    settleAll(promises).then(function (results) {
      var okCount = 0;
      var conflictCount = 0;
      var errors = [];
      var forbiddenUi = null;
      results.forEach(function (res) {
        if (res.status !== 'fulfilled' || !res.value) return;
        var out = res.value;
        if (out.kind === 'started') {
          okCount += 1;
        } else if (out.kind === 'conflict') {
          conflictCount += 1;
        } else if (out.kind === 'error') {
          var ui = ErrorDisplay ? ErrorDisplay.extractUiError(out.reason) : null;
          if (ui && ui.code === 'tool.forbidden' && !forbiddenUi) {
            forbiddenUi = ui;
          }
          errors.push((out.name ? out.name + '：' : '') + errMessage(out.reason));
        }
      });
      if (forbiddenUi) {
        applyFileTransferPermission(false, forbiddenUi);
        if (ErrorDisplay) {
          ErrorDisplay.showToast(forbiddenUi, { toastFn: toast });
          return;
        }
      }

      var verb = side === 'local' ? '上传' : '下载';
      if (errors.length === 0) {
        if (okCount > 0) {
          toast(
            skippedDirs > 0
              ? '已开始' + verb + ' ' + okCount + ' 个文件（已跳过文件夹）'
              : '已开始' + verb + ' ' + okCount + ' 个文件'
          );
        }
      } else if (okCount === 0 && conflictCount === 0) {
        toast(verb + '失败：' + errors[0]);
      } else {
        toast(okCount + ' 个成功，' + errors.length + ' 个失败：' + errors[0]);
      }

      if (okCount === 0 && conflictCount > 0) {
        return;
      }

      return Bridge.fileListTransfers()
        .then(function (items) {
          mergeTransfers(items, false);
        })
        .catch(function () {});
    });
  }

  /* ── 面板事件接线 ───────────────────────────────────────── */

  function bindPane(pane) {
    var paneEl = pane.el;
    var panes = state.panes;

    paneEl.addEventListener('click', function (event) {
      var sortHeader = event.target.closest('[data-sort]');
      if (sortHeader) {
        var sortKey = sortHeader.getAttribute('data-sort');
        if (sortKey) {
          if (pane.sortBy === sortKey) {
            pane.sortAsc = !pane.sortAsc;
          } else {
            pane.sortBy = sortKey;
            pane.sortAsc = sortKey === 'date' || sortKey === 'size' ? false : true;
          }
          renderPane(pane);
        }
        return;
      }

      var toastBtn = event.target.closest('[data-toast]');
      if (toastBtn) {
        toast('功能开发中');
        return;
      }

      var actionBtn = event.target.closest('[data-action]');
      if (actionBtn && IS_TAURI) {
        var action = actionBtn.getAttribute('data-action');
        if (action === 'back') {
          if (pane.history.length) {
            var prev = pane.history.pop();
            if (pane.side === 'local') loadLocalDir(prev, false);
            else loadRemoteDir(prev, false);
          }
          return;
        }
        if (action === 'up') {
          var up = parentDir(pane.dir);
          if (up && up !== pane.dir) {
            if (pane.side === 'local') loadLocalDir(up, true);
            else loadRemoteDir(up, true);
          }
          return;
        }
        if (action === 'refresh') {
          if (pane.side === 'local') loadLocalDir(pane.dir || null, false);
          else loadRemoteDir(pane.dir || null, false);
          return;
        }
        if (action === 'mkdir') {
          if (!pane.dir) return;
          pane.editingPath = false;
          pane.mkdirOpen = !pane.mkdirOpen;
          renderPane(pane);
          return;
        }
        if (action === 'mkdir-cancel') {
          pane.mkdirOpen = false;
          renderPane(pane);
          return;
        }
        if (action === 'edit-path') {
          pane.mkdirOpen = false;
          pane.editingPath = true;
          renderPane(pane);
          return;
        }
        if (action === 'path-cancel') {
          pane.editingPath = false;
          renderPane(pane);
          return;
        }
        if (action === 'copy-path') {
          if (pane.dir && typeof Bridge.copyText === 'function') {
            Bridge.copyText(pane.dir).then(
              function () { toast('已复制路径'); },
              function () {}
            );
          }
          return;
        }
        if (action === 'reconnect-now') {
          triggerSessionReconnect();
          return;
        }
      }

      if (event.target.closest('[data-mkdir-form]') || event.target.closest('[data-path-form]')) {
        return;
      }

      var row = event.target.closest('.tr-file-row');
      if (!row) return;
      if (event.target.closest('.checkbox')) {
        return; /* 原生勾选自行处理 */
      }
      var box = row.querySelector('.checkbox');
      if (box) {
        box.checked = !box.checked;
        var rowEntry = pane.files[Number(row.getAttribute('data-index'))];
        setPaneKeySelected(pane, entrySelectionKey(rowEntry), box.checked);
        syncSendState();
      }
    });

    paneEl.addEventListener('dblclick', function (event) {
      if (!IS_TAURI) return;
      if (event.target.closest('.checkbox')) return;
      var row = event.target.closest('.tr-file-row');
      if (!row) return;
      var idx = Number(row.getAttribute('data-index'));
      var entry = pane.files[idx];
      if (!entry || !entry.folder || !entry.path) return;
      if (pane.side === 'local') {
        loadLocalDir(entry.path, true);
      } else {
        loadRemoteDir(entry.path, true);
      }
    });

    paneEl.addEventListener('submit', function (event) {
      if (!IS_TAURI) return;
      var pathForm = event.target.closest('[data-path-form]');
      if (pathForm) {
        event.preventDefault();
        var pathInput = pathForm.querySelector('[data-path-input]');
        var nextPath = pathInput ? pathInput.value.trim() : '';
        pane.editingPath = false;
        renderPane(pane);
        if (nextPath) {
          if (pane.side === 'local') {
            loadLocalDir(nextPath, true);
          } else {
            loadRemoteDir(nextPath, true);
          }
        }
        return;
      }
      var form = event.target.closest('[data-mkdir-form]');
      if (!form) return;
      event.preventDefault();
      var input = form.querySelector('[data-mkdir-input]');
      var name = input ? input.value.trim() : '';
      if (!name) {
        toast('请输入文件夹名称');
        if (input) input.focus();
        return;
      }
      pane.mkdirOpen = false;
      renderPane(pane);
      if (pane.side === 'local') {
        Bridge.fileMkdirLocal(pane.dir, name).then(
          function () {
            toast('已新建文件夹');
            loadLocalDir(pane.dir, false);
          },
          function (err) {
            toast('新建失败：' + errMessage(err));
          }
        );
      } else {
        var timerEntry = { id: 0, name: pathBasename(name) };
        timerEntry.id = window.setTimeout(function () {
          var timers = panes.remote.mkdirTimers;
          var pos = timers.indexOf(timerEntry);
          if (pos >= 0) timers.splice(pos, 1);
          timerEntry.id = 0;
          toast('远端新建文件夹超时，请刷新确认');
        }, REMOTE_REQ_TIMEOUT_MS);
        panes.remote.mkdirTimers.push(timerEntry);
        Bridge.fileMkdirRemote(pane.dir, name).catch(function (err) {
          var timers = panes.remote.mkdirTimers;
          var pos = timers.indexOf(timerEntry);
          if (pos >= 0) timers.splice(pos, 1);
          if (timerEntry.id) {
            window.clearTimeout(timerEntry.id);
            timerEntry.id = 0;
          }
          handleRemoteToolError(err, '新建失败：');
        });
      }
    });

    paneEl.addEventListener('keydown', function (event) {
      if ((event.key === 'Enter' || event.key === ' ') && event.target.closest('[data-sort]')) {
        event.preventDefault();
        event.target.closest('[data-sort]').click();
        return;
      }
      if (event.key === 'Escape' && (pane.mkdirOpen || pane.editingPath)) {
        event.preventDefault();
        pane.mkdirOpen = false;
        pane.editingPath = false;
        renderPane(pane);
      }
    });

    paneEl.addEventListener('change', function (event) {
      if (event.target.classList.contains('checkbox')) {
        var row = event.target.closest('.tr-file-row');
        if (row) {
          var rowEntry = pane.files[Number(row.getAttribute('data-index'))];
          setPaneKeySelected(pane, entrySelectionKey(rowEntry), Boolean(event.target.checked));
        }
        syncSendState();
      }
    });

    paneEl.addEventListener('contextmenu', function (event) {
      event.preventDefault();
      event.stopPropagation();
      if (pane.side === 'remote' && IS_TAURI && !isRemoteReady()) {
        return;
      }
      var row = event.target.closest('.tr-file-row');
      if (row) {
        var box = row.querySelector('.checkbox');
        if (box && !box.checked) {
          clearPaneChecks(paneEl);
          box.checked = true;
          var rowEntry = pane.files[Number(row.getAttribute('data-index'))];
          setPaneKeySelected(pane, entrySelectionKey(rowEntry), true);
          syncSendState();
        }
      }
      if (typeof state.openPaneContextMenu === 'function') {
        state.openPaneContextMenu(pane, event.clientX, event.clientY);
      }
    });
  }

  /* ── 文件面板自定义右键菜单（删除 / 重命名 / 全选，禁用 WKWebView 重新加载） ── */

  function setupContextMenu() {
    var ctxMenuEl = document.getElementById('tr-ctx-menu');
    var renameBackdropEl = document.getElementById('tr-rename-backdrop');
    var renameFormEl = document.getElementById('tr-rename-form');
    var renameInputEl = document.getElementById('tr-rename-input');
    var renameErrorEl = document.getElementById('tr-rename-error');
    var renameCancelBtn = document.getElementById('tr-rename-cancel');
    var deleteBackdropEl = document.getElementById('tr-delete-backdrop');
    var deleteDescEl = document.getElementById('tr-delete-desc');
    var deleteCancelBtn = document.getElementById('tr-delete-cancel');
    var deleteConfirmBtn = document.getElementById('tr-delete-confirm');

    var activeCtxPane = null;
    var renameTarget = null;
    var deleteTargets = null;

    window.addEventListener(
      'contextmenu',
      function (event) {
        event.preventDefault();
      },
      true
    );

    function closeCtxMenu() {
      if (ctxMenuEl) ctxMenuEl.hidden = true;
      activeCtxPane = null;
    }

    function selectedEntries(pane) {
      if (!pane || !pane.el) return [];
      var indices = checkedFiles(pane.el);
      var out = [];
      indices.forEach(function (idx) {
        var f = pane.files[idx];
        if (f && f.name !== '..' && f.name !== '.') {
          out.push({ index: idx, entry: f });
        }
      });
      return out;
    }

    state.openPaneContextMenu = function (pane, clientX, clientY) {
      if (!ctxMenuEl || !pane) return;
      activeCtxPane = pane;
      var selected = selectedEntries(pane);
      var hasFiles = Array.isArray(pane.files) && pane.files.length > 0;
      var renameBtn = ctxMenuEl.querySelector('[data-ctx-action="rename"]');
      var selectAllBtn = ctxMenuEl.querySelector('[data-ctx-action="select-all"]');
      var deleteBtn = ctxMenuEl.querySelector('[data-ctx-action="delete"]');
      if (renameBtn) renameBtn.disabled = selected.length !== 1;
      if (selectAllBtn) selectAllBtn.disabled = !hasFiles;
      if (deleteBtn) deleteBtn.disabled = selected.length === 0;

      ctxMenuEl.hidden = false;
      ctxMenuEl.style.left = '0px';
      ctxMenuEl.style.top = '0px';
      var rect = ctxMenuEl.getBoundingClientRect();
      var left = Math.min(clientX, Math.max(8, window.innerWidth - rect.width - 8));
      var top = Math.min(clientY, Math.max(8, window.innerHeight - rect.height - 8));
      ctxMenuEl.style.left = Math.round(left) + 'px';
      ctxMenuEl.style.top = Math.round(top) + 'px';
    };

    function closeRenameModal() {
      renameTarget = null;
      if (renameBackdropEl) renameBackdropEl.hidden = true;
      if (renameErrorEl) {
        renameErrorEl.textContent = '';
        renameErrorEl.hidden = true;
      }
    }

    function openRenameModal(pane, item) {
      if (!renameBackdropEl || !renameInputEl) return;
      renameTarget = { pane: pane, entry: item.entry, index: item.index };
      renameInputEl.value = item.entry.name || '';
      if (renameErrorEl) {
        renameErrorEl.textContent = '';
        renameErrorEl.hidden = true;
      }
      renameBackdropEl.hidden = false;
      window.setTimeout(function () {
        renameInputEl.focus();
        renameInputEl.select();
      }, 0);
    }

    function closeDeleteModal() {
      deleteTargets = null;
      if (deleteBackdropEl) deleteBackdropEl.hidden = true;
    }

    function openDeleteModal(pane, items) {
      if (!deleteBackdropEl || !deleteDescEl || !items.length) return;
      deleteTargets = { pane: pane, items: items };
      if (items.length === 1) {
        deleteDescEl.textContent = '确定永久删除「' + items[0].entry.name + '」吗？此操作不可撤销。';
      } else {
        deleteDescEl.textContent =
          '确定永久删除选中的 ' + items.length + ' 个文件/文件夹吗？此操作不可撤销。';
      }
      deleteBackdropEl.hidden = false;
    }

    if (ctxMenuEl) {
      ctxMenuEl.addEventListener('click', function (event) {
        var btn = event.target.closest('[data-ctx-action]');
        if (!btn || btn.disabled || !activeCtxPane) return;
        var pane = activeCtxPane;
        var action = btn.getAttribute('data-ctx-action');
        closeCtxMenu();

        if (action === 'select-all') {
          Array.prototype.forEach.call(pane.el.querySelectorAll('.tr-file-row'), function (rowEl) {
            var box = rowEl.querySelector('.checkbox');
            if (box) box.checked = true;
            var entry = pane.files[Number(rowEl.getAttribute('data-index'))];
            setPaneKeySelected(pane, entrySelectionKey(entry), true);
          });
          syncSendState();
          return;
        }
        var selected = selectedEntries(pane);
        if (!selected.length) return;
        if (action === 'rename' && selected.length === 1) {
          openRenameModal(pane, selected[0]);
          return;
        }
        if (action === 'delete') {
          openDeleteModal(pane, selected);
        }
      });
    }

    if (renameCancelBtn) renameCancelBtn.addEventListener('click', closeRenameModal);
    if (renameBackdropEl) {
      renameBackdropEl.addEventListener('click', function (event) {
        if (event.target === renameBackdropEl) closeRenameModal();
      });
    }
    if (renameFormEl) {
      renameFormEl.addEventListener('submit', function (event) {
        event.preventDefault();
        if (!renameTarget || !renameInputEl) return;
        var nextName = renameInputEl.value.trim();
        if (!nextName || nextName === '.' || nextName === '..' || nextName.indexOf('/') !== -1 || nextName.indexOf('\\') !== -1) {
          if (renameErrorEl) {
            renameErrorEl.textContent = '文件名不能为空，且不能包含斜杠或 . / ..';
            renameErrorEl.hidden = false;
          }
          return;
        }
        var pane = renameTarget.pane;
        var entry = renameTarget.entry;
        var idx = renameTarget.index;
        if (nextName === entry.name) {
          closeRenameModal();
          return;
        }
        closeRenameModal();
        if (!IS_TAURI) {
          if (pane.files[idx]) pane.files[idx].name = nextName;
          renderPane(pane);
          toast('已重命名（预览）');
          return;
        }
        if (pane.side === 'local') {
          Bridge.fileRenameLocal(entry.path, nextName).then(
            function () {
              toast('重命名成功');
              loadLocalDir(pane.dir, false);
            },
            function (err) {
              toast('重命名失败：' + errMessage(err));
            }
          );
        } else {
          Bridge.fileRenameRemote(entry.path, nextName).catch(function (err) {
            handleRemoteToolError(err, '重命名失败：');
          });
        }
      });
    }

    if (deleteCancelBtn) deleteCancelBtn.addEventListener('click', closeDeleteModal);
    if (deleteBackdropEl) {
      deleteBackdropEl.addEventListener('click', function (event) {
        if (event.target === deleteBackdropEl) closeDeleteModal();
      });
    }
    if (deleteConfirmBtn) {
      deleteConfirmBtn.addEventListener('click', function () {
        if (!deleteTargets || !deleteTargets.items.length) return;
        var pane = deleteTargets.pane;
        var items = deleteTargets.items;
        closeDeleteModal();
        clearPaneChecks(pane.el);
        if (!IS_TAURI) {
          var removedSet = Object.create(null);
          items.forEach(function (it) {
            removedSet[it.index] = true;
          });
          pane.files = pane.files.filter(function (_, i) {
            return !removedSet[i];
          });
          renderPane(pane);
          toast('已删除（预览）');
          return;
        }
        if (pane.side === 'local') {
          settleAll(
            items.map(function (it) {
              return Bridge.fileDeleteLocal(it.entry.path);
            })
          ).then(function (results) {
            var errs = results
              .filter(function (r) { return r.status === 'rejected'; })
              .map(function (r) { return errMessage(r.reason); });
            if (errs.length) toast('部分删除失败：' + errs[0]);
            else toast('已删除本机项目');
            loadLocalDir(pane.dir, false);
          });
        } else {
          settleAll(
            items.map(function (it) {
              return Bridge.fileDeleteRemote(it.entry.path);
            })
          ).then(function (results) {
            var failed = results.find(function (r) { return r.status === 'rejected'; });
            if (failed) handleRemoteToolError(failed.reason, '删除请求失败：');
          });
        }
      });
    }

    document.addEventListener('mousedown', function (event) {
      if (ctxMenuEl && !ctxMenuEl.hidden && !ctxMenuEl.contains(event.target)) {
        closeCtxMenu();
      }
    });
    document.addEventListener('keydown', function (event) {
      if (event.key === 'Escape') {
        if (ctxMenuEl && !ctxMenuEl.hidden) closeCtxMenu();
        if (renameBackdropEl && !renameBackdropEl.hidden) closeRenameModal();
        if (deleteBackdropEl && !deleteBackdropEl.hidden) closeDeleteModal();
      }
    });
    window.addEventListener('blur', closeCtxMenu);
    window.addEventListener('resize', closeCtxMenu);
  }

  ns.applyFileTransferPermission = applyFileTransferPermission;
  ns.schedulePaneRefresh = schedulePaneRefresh;
  ns.consumeMkdirTimer = consumeMkdirTimer;
  ns.loadLocalDir = loadLocalDir;
  ns.clearRemoteTimers = clearRemoteTimers;
  ns.loadRemoteDir = loadRemoteDir;
  ns.upsertTransfer = upsertTransfer;
  ns.mergeTransfers = mergeTransfers;
  ns.resetRemotePaneDisconnected = resetRemotePaneDisconnected;
  ns.triggerSessionReconnect = triggerSessionReconnect;
  ns.enqueueMock = enqueueMock;
  ns.startRealTransfer = startRealTransfer;
  ns.bindPane = bindPane;
  ns.setupContextMenu = setupContextMenu;
})();
