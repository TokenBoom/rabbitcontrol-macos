/* transfer.js —— W2 文件传输 / §6 W2 + §6.0 mock + §7 交互 + Tauri 真实双向文件传输
 *
 * 模块加载顺序（由 transfer.html 维护）：
 *   1. transfer-render.js  —— Mock 数据、共享状态、图标、格式化、双栏与队列渲染
 *   2. transfer-actions.js —— 目录加载、实时传输触发、面板事件绑定与右键菜单
 *   3. transfer.js         —— 本入口编排器（会话状态同步、事件分发与 init）
 *
 * 浏览器预览（!IS_TAURI）：
 *   mock 数据逐字取自 docs/reference/design/08-ui-design.md §6.0，行为 100% 保持。
 * Tauri 真窗口（IS_TAURI）：
 *   接入 RCBridge 本地/远端目录浏览、新建文件夹、上传/下载、实时进度与取消/清理队列。
 * 安全纪律：所有动态文件名/路径/错误信息均通过纯 DOM API（textContent / setAttribute）写入，零 innerHTML。
 */

(function () {
  'use strict';

  var ns = (globalThis.__rcTransfer = globalThis.__rcTransfer || {});
  var Bridge = ns.Bridge;
  var IS_TAURI = ns.IS_TAURI;
  var ErrorDisplay = ns.ErrorDisplay;
  var state = ns.state;

  var toast = ns.toast;
  var errMessage = ns.errMessage;
  var mapEntries = ns.mapEntries;
  var syncTransferBanner = ns.syncTransferBanner;
  var renderPane = ns.renderPane;
  var renderQueue = ns.renderQueue;
  var checkedFiles = ns.checkedFiles;
  var syncSendState = ns.syncSendState;
  var settleAll = ns.settleAll;
  var setHeaderDeviceName = ns.setHeaderDeviceName;

  var applyFileTransferPermission = ns.applyFileTransferPermission;
  var schedulePaneRefresh = ns.schedulePaneRefresh;
  var consumeMkdirTimer = ns.consumeMkdirTimer;
  var loadLocalDir = ns.loadLocalDir;
  var loadRemoteDir = ns.loadRemoteDir;
  var upsertTransfer = ns.upsertTransfer;
  var mergeTransfers = ns.mergeTransfers;
  var resetRemotePaneDisconnected = ns.resetRemotePaneDisconnected;
  var enqueueMock = ns.enqueueMock;
  var startRealTransfer = ns.startRealTransfer;
  var bindPane = ns.bindPane;
  var setupConflictModal = ns.setupConflictModal;
  var setupContextMenu = ns.setupContextMenu;

  function applyActiveSessionInfo(raw) {
    var remoteSession = state.remoteSession;
    var panes = state.panes;
    var s = raw && typeof raw === 'object' ? raw : {};
    var nextActive = Boolean(s.active);
    var nextConnected = Boolean(s.connected);
    var nextWatch = Boolean(s.watchOnly !== undefined ? s.watchOnly : s.watch_only);
    var toolPerms = s.toolPermissions || s.tool_permissions || null;
    var nextAllowFt = true;
    if (toolPerms && typeof toolPerms === 'object') {
      if (typeof toolPerms.allowFileTransfer === 'boolean') {
        nextAllowFt = toolPerms.allowFileTransfer;
      } else if (typeof toolPerms.allow_file_transfer === 'boolean') {
        nextAllowFt = toolPerms.allow_file_transfer;
      }
    }
    var rawPhase = s.phase ? String(s.phase) : '';
    var nextPhase = rawPhase || (nextConnected ? 'connected' : nextActive ? 'connecting' : '');
    var nextName = String(
      s.deviceName || s.device_name || s.target || ''
    );
    remoteSession.active = nextActive;
    remoteSession.connected = nextConnected;
    remoteSession.watchOnly = nextWatch;
    remoteSession.phase = nextPhase;
    if (nextName) remoteSession.deviceName = nextName;
    var remoteTitleName = nextActive ? nextName || remoteSession.deviceName || '远程设备' : '未连接远端';
    setHeaderDeviceName('tr-remote-name', remoteTitleName);
    document.title =
      nextActive && remoteTitleName && remoteTitleName !== '未连接远端'
        ? '文件传输 · ' + remoteTitleName + ' — RabbitControl'
        : '文件传输 — RabbitControl';

    if (!nextActive) {
      remoteSession.allowFileTransfer = true;
      remoteSession.permissionUiError = null;
      syncTransferBanner();
      resetRemotePaneDisconnected(remoteSession.endedReason || '请先建立远控会话', true);
      return;
    }
    if (nextWatch) {
      remoteSession.permissionUiError = null;
      remoteSession.endedUiError = null;
      syncTransferBanner();
      resetRemotePaneDisconnected('当前为只读观看模式，无法使用文件传输', false);
      return;
    }
    if (!nextAllowFt) {
      remoteSession.endedUiError = null;
      applyFileTransferPermission(false, null);
      return;
    }
    remoteSession.endedUiError = null;
    if (!remoteSession.allowFileTransfer) {
      remoteSession.allowFileTransfer = true;
      remoteSession.permissionUiError = null;
    }
    syncTransferBanner();
    if (nextPhase === 'reconnecting') {
      resetRemotePaneDisconnected(
        '连接中断，正在自动重连 (' +
          (remoteSession.reconnectingAttempt || 1) +
          '/' +
          (remoteSession.reconnectingMax || 8) +
          ')…',
        false
      );
      return;
    }
    if (!nextConnected) {
      resetRemotePaneDisconnected('正在建立安全连接…', false);
      return;
    }
    remoteSession.endedReason = '';
    syncSendState();
    if (!panes.remote.dir && !panes.remote.loading) {
      loadRemoteDir(null, false);
    }
    Bridge.fileListTransfers()
      .then(function (items) {
        mergeTransfers(items, true);
      })
      .catch(function () {});
  }

  function handleFileEvent(ev) {
    if (!ev || !ev.type) return;
    var panes = state.panes;
    if (ev.type === 'remoteDir') {
      var pane = panes.remote;
      if (pane.pendingRemoteResponses <= 0) {
        return;
      }
      pane.pendingRemoteResponses -= 1;
      if (pane.pendingRemoteResponses > 0 || !pane.loading) {
        /* 丢弃已过期的早期目录响应或已超时请求的迟到响应，避免覆盖新请求状态 */
        return;
      }
      window.clearTimeout(pane.timeoutId);
      pane.timeoutId = 0;
      var pendingPrevDir = pane.pendingHistoryDir;
      pane.pendingHistoryDir = null;
      pane.loading = false;
      if (ev.error) {
        pane.targetDir = pane.dir;
        pane.error = String(ev.error);
        pane.files = [];
        renderPane(pane);
        toast(pane.error);
      } else {
        var nextDir = ev.path || '';
        if (pendingPrevDir && pendingPrevDir !== nextDir) {
          pane.history.push(pendingPrevDir);
        }
        pane.error = '';
        pane.dir = nextDir;
        pane.targetDir = nextDir;
        pane.files = mapEntries(ev.entries || []);
        renderPane(pane);
      }
      return;
    }
    if (ev.type === 'mkdirResult') {
      consumeMkdirTimer(ev.path);
      if (ev.ok) {
        toast('已新建远端文件夹');
        if (panes.remote.dir) {
          schedulePaneRefresh('remote', panes.remote.dir);
        } else {
          loadRemoteDir(null, false);
        }
      } else {
        toast('新建失败：' + String(ev.error || '未知错误'));
      }
      return;
    }
    if (ev.type === 'deleteResult') {
      if (ev.ok) {
        toast('已删除远端项目');
        if (panes.remote.dir) schedulePaneRefresh('remote', panes.remote.dir);
      } else {
        toast('删除失败：' + String(ev.error || '未知错误'));
      }
      return;
    }
    if (ev.type === 'renameResult') {
      if (ev.ok) {
        toast('重命名成功');
        if (panes.remote.dir) schedulePaneRefresh('remote', panes.remote.dir);
      } else {
        toast('重命名失败：' + String(ev.error || '未知错误'));
      }
      return;
    }
    if (ev.type === 'transferUpdated') {
      upsertTransfer(ev.item || ev);
    }
  }

  function handleSessionUpdate(upd) {
    if (!upd || !upd.kind) return;
    var remoteSession = state.remoteSession;
    var data = upd.data || {};
    if (upd.kind === 'connecting') {
      remoteSession.active = true;
      remoteSession.connected = false;
      remoteSession.allowFileTransfer = true;
      remoteSession.permissionUiError = null;
      remoteSession.endedUiError = null;
      syncTransferBanner();
      remoteSession.phase = 'connecting';
      remoteSession.endedReason = '';
      var connName = data.device_name || data.device || remoteSession.deviceName;
      if (connName) {
        remoteSession.deviceName = String(connName);
        setHeaderDeviceName('tr-remote-name', String(connName));
        document.title = '文件传输 · ' + String(connName) + ' — RabbitControl';
      }
      resetRemotePaneDisconnected('正在建立安全连接…', false);
      return;
    }
    if (upd.kind === 'tool_permissions_updated') {
      var allowFt =
        typeof data.allow_file_transfer === 'boolean'
          ? data.allow_file_transfer
          : typeof data.allowFileTransfer === 'boolean'
            ? data.allowFileTransfer
            : true;
      applyFileTransferPermission(allowFt, null);
      return;
    }
    if (upd.kind === 'tool_permission_denied') {
      var deniedUi = (data && (data.ui_error || data.uiError)) || null;
      if (data && data.channel === 1) {
        applyFileTransferPermission(false, deniedUi);
      }
      if (ErrorDisplay && deniedUi) {
        ErrorDisplay.showToast(deniedUi, { toastFn: toast });
      } else {
        var chName = ErrorDisplay ? ErrorDisplay.channelLabel(data && data.channel) : '远程工具';
        toast('被控端已禁止本次远程协助使用' + chName);
      }
      return;
    }
    if (upd.kind === 'reconnecting') {
      remoteSession.active = true;
      remoteSession.connected = false;
      remoteSession.phase = 'reconnecting';
      remoteSession.reconnectingAttempt = Number(data.attempt) || 1;
      remoteSession.reconnectingMax = Number(data.max_attempts || data.maxAttempts) || 8;
      remoteSession.reconnectingReason = data.reason ? String(data.reason) : '';
      var recText =
        '连接中断，正在自动重连 (' +
        remoteSession.reconnectingAttempt +
        '/' +
        remoteSession.reconnectingMax +
        ')…' +
        (remoteSession.reconnectingReason ? '（' + remoteSession.reconnectingReason + '）' : '');
      resetRemotePaneDisconnected(recText, false);
      return;
    }
    if (upd.kind === 'ended') {
      var endedUi = ErrorDisplay ? ErrorDisplay.extractUiError(data) : null;
      var reason =
        (endedUi && endedUi.message) ||
        (data.reason ? String(data.reason) : '远控会话已断开');
      remoteSession.active = false;
      remoteSession.connected = false;
      remoteSession.watchOnly = false;
      remoteSession.allowFileTransfer = true;
      remoteSession.permissionUiError = null;
      remoteSession.endedUiError =
        endedUi && endedUi.code !== 'session.cancelled' ? endedUi : null;
      syncTransferBanner();
      remoteSession.phase = 'ended';
      remoteSession.endedReason = reason;
      setHeaderDeviceName('tr-remote-name', '未连接远端');
      document.title = '文件传输 — RabbitControl';
      resetRemotePaneDisconnected(reason, true);
      return;
    }
    if (upd.kind === 'negotiated') {
      var dName = data.device_name || data.device || remoteSession.deviceName;
      remoteSession.active = true;
      remoteSession.connected = true;
      remoteSession.phase = 'connected';
      remoteSession.endedReason = '';
      remoteSession.endedUiError = null;
      if (typeof data.watch_only === 'boolean') {
        remoteSession.watchOnly = data.watch_only;
      }
      if (dName) {
        remoteSession.deviceName = String(dName);
        setHeaderDeviceName('tr-remote-name', String(dName));
        document.title = '文件传输 · ' + String(dName) + ' — RabbitControl';
      }
      if (!remoteSession.watchOnly && remoteSession.allowFileTransfer) {
        syncTransferBanner();
        syncSendState();
        loadRemoteDir(null, false);
        Bridge.fileListTransfers()
          .then(function (items) {
            mergeTransfers(items, true);
          })
          .catch(function () {});
      }
    }
  }

  /* ── 启动 ───────────────────────────────────────────────── */

  function init() {
    var panes = state.panes;
    if (typeof setupConflictModal === 'function') setupConflictModal();
    setupContextMenu();
    panes.local.el = document.getElementById('pane-local');
    panes.remote.el = document.getElementById('pane-remote');

    bindPane(panes.local);
    bindPane(panes.remote);

    document.getElementById('send-to-remote').addEventListener('click', function () {
      if (IS_TAURI) {
        startRealTransfer('local');
      } else {
        enqueueMock(panes.local.files, checkedFiles(panes.local.el), false);
      }
    });

    document.getElementById('send-to-local').addEventListener('click', function () {
      if (IS_TAURI) {
        startRealTransfer('remote');
      } else {
        enqueueMock(panes.remote.files, checkedFiles(panes.remote.el), true);
      }
    });

    document.getElementById('clear-finished').addEventListener('click', function () {
      if (IS_TAURI) {
        Bridge.fileClearFinished().then(
          function () {
            state.queue = state.queue.filter(function (row) {
              return row.status === 'active';
            });
            renderQueue();
          },
          function (err) {
            toast(errMessage(err));
          }
        );
        return;
      }
      state.queue = state.queue.filter(function (row) {
        return row.status === 'active';
      });
      renderQueue();
    });

    var cancelAllBtn = document.getElementById('cancel-all');
    if (cancelAllBtn) {
      cancelAllBtn.addEventListener('click', function (event) {
        if (!IS_TAURI) {
          return; /* 由下方 [data-toast] 监听器处理 */
        }
        event.stopImmediatePropagation();
        var active = state.queue.filter(function (row) {
          return row.status === 'active';
        });
        if (!active.length) {
          toast('当前没有进行中的任务');
          return;
        }
        var cancelPromises = active.map(function (row) {
          return Bridge.fileCancel(row.id);
        });
        settleAll(cancelPromises).then(function (results) {
          var failed = results.filter(function (res) {
            return res.status === 'rejected';
          });
          if (failed.length === 0) {
            toast('已取消全部进行中任务');
          } else if (failed.length === results.length) {
            toast('取消失败：' + errMessage(failed[0].reason));
          } else {
            toast(
              '已取消 ' +
                (results.length - failed.length) +
                ' 个任务，' +
                failed.length +
                ' 个失败：' +
                errMessage(failed[0].reason)
            );
          }
        });
      });
    }

    document.getElementById('queue-body').addEventListener('click', function (event) {
      var cancelBtn = event.target.closest('[data-cancel]');
      if (cancelBtn && IS_TAURI) {
        var cancelId = Number(cancelBtn.getAttribute('data-cancel'));
        Bridge.fileCancel(cancelId).then(
          function () { toast('已取消传输'); },
          function (err) { toast(errMessage(err)); }
        );
        return;
      }

      var removeBtn = event.target.closest('[data-remove]');
      if (!removeBtn) return;

      if (IS_TAURI) {
        var removeId = Number(removeBtn.getAttribute('data-remove'));
        Bridge.fileRemoveTransfer(removeId).then(
          function () {
            state.queue = state.queue.filter(function (row) {
              return row.id !== removeId;
            });
            renderQueue();
          },
          function (err) {
            toast(errMessage(err));
          }
        );
        return;
      }

      state.queue.splice(Number(removeBtn.getAttribute('data-remove')), 1);
      renderQueue();
    });

    Array.prototype.forEach.call(document.querySelectorAll('.tr-queue__actions [data-toast]'), function (btn) {
      btn.addEventListener('click', function () {
        toast('功能开发中');
      });
    });

    if (IS_TAURI) {
      setHeaderDeviceName('tr-local-name', '本机');
      setHeaderDeviceName('tr-remote-name', '未连接远端');
      document.title = '文件传输 — RabbitControl';
      renderPane(panes.local);
      renderPane(panes.remote);
      renderQueue();

      /* 本地目录不依赖事件流可直接加载；远端目录与队列等待事件监听及会话状态就绪后再拉取，消除首包竞态 */
      loadLocalDir(null, false);
      if (typeof Bridge.getHostStatus === 'function') {
        Bridge.getHostStatus()
          .then(function (host) {
            if (host && (host.displayAddr || host.listenAddr)) {
              setHeaderDeviceName('tr-local-name', '本机 (' + (host.displayAddr || host.listenAddr) + ')');
            }
          })
          .catch(function () {});
      }
      Promise.all([
        Promise.resolve(Bridge.onFileEvent(handleFileEvent)).catch(function () {}),
        Promise.resolve(
          typeof Bridge.onSessionUpdate === 'function'
            ? Bridge.onSessionUpdate(handleSessionUpdate)
            : null
        ).catch(function () {}),
        Promise.resolve(
          typeof Bridge.onActiveSessionState === 'function'
            ? Bridge.onActiveSessionState(applyActiveSessionInfo)
            : null
        ).catch(function () {})
      ]).then(function () {
        if (typeof Bridge.getActiveSessionInfo === 'function') {
          Bridge.getActiveSessionInfo()
            .then(applyActiveSessionInfo)
            .catch(function () {
              resetRemotePaneDisconnected('请先建立远控会话', false);
            });
        } else {
          loadRemoteDir(null, false);
          Bridge.fileListTransfers()
            .then(function (items) {
              mergeTransfers(items, true);
            })
            .catch(function () {});
        }
      });
    } else {
      renderPane(panes.local);
      renderPane(panes.remote);
      renderQueue();
    }

    syncSendState();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();
