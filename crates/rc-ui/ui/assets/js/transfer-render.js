/* transfer-render.js —— W2 文件传输共享状态、格式化辅助与双栏/队列渲染
 *
 * 加载顺序（由 transfer.html 维护）：
 *   1. transfer-render.js  —— 本模块（Mock 数据、共享状态、图标、格式化、双栏与队列渲染）
 *   2. transfer-actions.js —— 目录加载、实时传输触发、面板事件绑定与右键菜单
 *   3. transfer.js         —— 会话状态同步、传输事件分发与 init 启动入口
 */
(function () {
  'use strict';

  var ns = (globalThis.__rcTransfer = globalThis.__rcTransfer || {});

  var Bridge = (ns.Bridge = window.RCBridge);
  var IS_TAURI = (ns.IS_TAURI = Boolean(Bridge && Bridge.isTauri));

  /* ── 纯 DOM 构造辅助（零 innerHTML，防文件系统名/路径注入）── */
  var SVG_NS = 'http://www.w3.org/2000/svg';

  function clearChildren(node) {
    while (node && node.firstChild) {
      node.removeChild(node.firstChild);
    }
  }

  function dom(tag, attrs, children) {
    var node = document.createElement(tag);
    if (attrs) {
      Object.keys(attrs).forEach(function (k) {
        var v = attrs[k];
        if (v == null || v === false) return;
        if (k === 'className') {
          node.className = String(v);
        } else if (k === 'textContent') {
          node.textContent = String(v);
        } else if (k === 'disabled') {
          node.disabled = Boolean(v);
        } else if (k === 'checked') {
          node.checked = Boolean(v);
          if (v) node.setAttribute('checked', '');
        } else if (k === 'value') {
          node.value = String(v);
        } else if (k === 'type') {
          node.type = String(v);
          node.setAttribute('type', String(v));
        } else if (v === true) {
          node.setAttribute(k, '');
        } else {
          node.setAttribute(k, String(v));
        }
      });
    }
    if (children != null) {
      var list = Array.isArray(children) ? children : [children];
      list.forEach(function (ch) {
        if (ch == null || ch === false) return;
        if (typeof ch === 'string' || typeof ch === 'number') {
          node.appendChild(document.createTextNode(String(ch)));
        } else {
          node.appendChild(ch);
        }
      });
    }
    return node;
  }

  /* ── §6.0 mock 数据（仅 !IS_TAURI 浏览器静态预览使用） ──────── */

  var MOCK_LOCAL_DIR = '/Users/yii/Downloads';
  var MOCK_REMOTE_DIR = '/Users/yii/Documents/mycode/data';

  var MOCK_LOCAL_FILES = [
    { name: 'openssl-3.5.tar.gz', date: '2026年11月21日', type: 'GZip 归档', size: '9.44 MB', folder: false },
    { name: 'Antigravity.dmg', date: '2026年11月21日', type: '磁盘映像', size: '225.02 MB', folder: false },
    { name: 'GUI-Server.exe', date: '2026年11月19日', type: 'Windows 程序', size: '24.35 MB', folder: false },
    { name: 'logs', date: '2026年11月19日', type: '文件夹', size: '--', folder: true },
    { name: 'logs.zip', date: '2026年11月19日', type: 'Zip 归档', size: '7.44 MB', folder: false },
    { name: 'expo-report.json', date: '2026年11月18日', type: 'JSON', size: '1.24 KB', folder: false },
    { name: 'notes.md', date: '2026年11月18日', type: 'Markdown', size: '3.10 KB', folder: false },
    { name: 'dump-1121.log', date: '2026年11月17日', type: '日志', size: '56.72 MB', folder: false }
  ];

  var MOCK_REMOTE_FILES = [
    { name: 'BiliBiliLiveRecorder.7z', date: '2026年11月07日', type: '7z', size: '10.80 MB', folder: false },
    { name: 'blivedm-go', date: '2026年11月05日', type: '文件夹', size: '--', folder: true },
    { name: 'browserclient', date: '2026年11月05日', type: '文件夹', size: '--', folder: true },
    { name: 'danmaku-coder.data', date: '2026年11月06日', type: 'data', size: '21.29 MB', folder: false },
    { name: 'danmaku-renderer.exe', date: '2026年11月07日', type: 'exe', size: '15.85 MB', folder: false },
    { name: 'docs', date: '2026年11月07日', type: '文件夹', size: '--', folder: true },
    { name: 'README.md', date: '2026年11月07日', type: 'Markdown', size: '2.42 KB', folder: false },
    { name: 'stream-config.toml', date: '2026年11月06日', type: 'TOML', size: '1.05 KB', folder: false }
  ];

  var MOCK_QUEUE = [
    {
      name: 'BiliBiliLiveRecorder-gui-master.7z',
      direction: 'upload',
      status: 'done',
      size: '10.80 MB',
      from: '/Users/yii/Downloads/…ter.7z',
      to: '\\Users\\yii\\data\\…coder'
    },
    {
      name: 'Stream-ug.na…22:11:18.har',
      direction: 'upload',
      status: 'done',
      size: '6.94 KB',
      from: '/Users/yii/Downloads/…18.har',
      to: '\\Users\\yii\\Downloads'
    },
    {
      name: 'danmaku-coder.data',
      direction: 'upload',
      status: 'active',
      size: '21.29 MB',
      progress: 47,
      from: '/Users/yii/Downloads/…data',
      to: '\\Users\\yii\\data'
    },
    {
      name: 'GUI-Server.exe',
      direction: 'upload',
      status: 'failed',
      size: '24.35 MB',
      from: '/Users/yii/Downloads/…exe',
      to: '\\Users\\yii\\data',
      hint: '连接中断'
    }
  ];

  ns.MOCK = {
    LOCAL_DIR: MOCK_LOCAL_DIR,
    REMOTE_DIR: MOCK_REMOTE_DIR,
    LOCAL_FILES: MOCK_LOCAL_FILES,
    REMOTE_FILES: MOCK_REMOTE_FILES,
    QUEUE: MOCK_QUEUE
  };

  var mockQueueSeq = 0;

  function nextMockRowId() {
    mockQueueSeq += 1;
    return mockQueueSeq;
  }

  function cloneInitialMockQueue() {
    return MOCK_QUEUE.map(function (item) {
      var copy = {};
      Object.keys(item).forEach(function (k) {
        copy[k] = item[k];
      });
      copy._mockId = nextMockRowId();
      return copy;
    });
  }

  function queueRowKey(row) {
    if (!row) return '';
    if (IS_TAURI) return String(row.id);
    if (row._mockId == null) {
      row._mockId = nextMockRowId();
    }
    return 'mock:' + String(row._mockId);
  }

  /* 运行态状态 */
  var ErrorDisplay = (ns.ErrorDisplay = window.RCErrorDisplay || null);
  var REMOTE_REQ_TIMEOUT_MS = (ns.REMOTE_REQ_TIMEOUT_MS = 15000);
  var state = (ns.state = {
    remoteSession: {
      active: !IS_TAURI,
      connected: !IS_TAURI,
      watchOnly: false,
      allowFileTransfer: true,
      permissionUiError: null,
      endedUiError: null,
      phase: !IS_TAURI ? 'connected' : '',
      reconnectingAttempt: 0,
      reconnectingMax: 8,
      reconnectingReason: '',
      endedReason: '',
      deviceName: ''
    },
    queue: IS_TAURI ? [] : cloneInitialMockQueue(),
    panes: {
      local: {
        side: 'local',
        el: null,
        dir: IS_TAURI ? '' : MOCK_LOCAL_DIR,
        targetDir: IS_TAURI ? '' : MOCK_LOCAL_DIR,
        lastRenderedDir: '',
        files: IS_TAURI ? [] : MOCK_LOCAL_FILES.slice(),
        selectedKeys: Object.create(null),
        history: [],
        reqSeq: 0,
        refreshDebounceId: 0,
        refreshExpectedDir: '',
        loading: false,
        error: '',
        mkdirOpen: false,
        editingPath: false,
        sortBy: null,
        sortAsc: true
      },
      remote: {
        side: 'remote',
        el: null,
        dir: IS_TAURI ? '' : MOCK_REMOTE_DIR,
        targetDir: IS_TAURI ? '' : MOCK_REMOTE_DIR,
        lastRenderedDir: '',
        files: IS_TAURI ? [] : MOCK_REMOTE_FILES.slice(),
        selectedKeys: Object.create(null),
        history: [],
        reqSeq: 0,
        pendingRemoteResponses: 0,
        pendingHistoryDir: null,
        timeoutId: 0,
        refreshDebounceId: 0,
        refreshExpectedDir: '',
        mkdirTimers: [],
        loading: false,
        error: '',
        mkdirOpen: false,
        editingPath: false,
        sortBy: null,
        sortAsc: true
      }
    },
    openPaneContextMenu: null
  });

  /* ── 内联 Lucide 图标（离线可跑，纯 DOM 构造） ───────────── */

  var ICON_SPECS = {
    file: { size: 16, shapes: [['path', { d: 'M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z' }], ['path', { d: 'M14 2v4a2 2 0 0 0 2 2h4' }]] },
    folder: { size: 16, shapes: [['path', { d: 'M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z' }]] },
    arrowLeft: { size: 16, shapes: [['path', { d: 'm12 19-7-7 7-7' }], ['path', { d: 'M19 12H5' }]] },
    arrowUp: { size: 16, shapes: [['path', { d: 'm5 12 7-7 7 7' }], ['path', { d: 'M12 19V5' }]] },
    rotateCw: { size: 16, shapes: [['path', { d: 'M21 12a9 9 0 1 1-9-9c2.52 0 4.93 1 6.74 2.74L21 8' }], ['path', { d: 'M21 3v5h-5' }]] },
    folderPlus: { size: 16, shapes: [['path', { d: 'M12 10v6' }], ['path', { d: 'M9 13h6' }], ['path', { d: 'M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z' }]] },
    chevronDown: { size: 12, shapes: [['path', { d: 'm6 9 6 6 6-6' }]] },
    check: { size: 14, shapes: [['path', { d: 'M20 6 9 17l-5-5' }]] },
    x: { size: 14, shapes: [['path', { d: 'M18 6 6 18' }], ['path', { d: 'm6 6 12 12' }]] },
    trash: { size: 16, shapes: [['path', { d: 'M3 6h18' }], ['path', { d: 'M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6' }], ['path', { d: 'M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2' }], ['line', { x1: '10', x2: '10', y1: '11', y2: '17' }], ['line', { x1: '14', x2: '14', y1: '11', y2: '17' }]] }
  };

  function svgIcon(name) {
    var spec = ICON_SPECS[name];
    if (!spec) return null;
    var s = String(spec.size);
    var svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('class', 'ico');
    svg.setAttribute('width', s);
    svg.setAttribute('height', s);
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('fill', 'none');
    svg.setAttribute('stroke', 'currentColor');
    svg.setAttribute('stroke-width', '1.5');
    svg.setAttribute('stroke-linecap', 'round');
    svg.setAttribute('stroke-linejoin', 'round');
    svg.setAttribute('aria-hidden', 'true');
    spec.shapes.forEach(function (item) {
      var el = document.createElementNS(SVG_NS, item[0]);
      Object.keys(item[1]).forEach(function (k) {
        el.setAttribute(k, item[1][k]);
      });
      svg.appendChild(el);
    });
    return svg;
  }

  /* ── Toast（§4 / §7.4） ─────────────────────────────────── */

  var toastEl = null;
  var toastTimer = 0;

  function toast(message) {
    if (!toastEl) toastEl = document.getElementById('toast');
    if (!toastEl) return;
    toastEl.textContent = String(message == null ? '' : message);
    toastEl.classList.add('is-visible');
    window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(function () {
      toastEl.classList.remove('is-visible');
    }, 1800);
  }

  /* ── 数据格式化辅助 ─────────────────────────────────────── */

  function pad2(n) {
    return n < 10 ? '0' + n : String(n);
  }

  function formatBytes(bytes) {
    var n = Number(bytes);
    if (!isFinite(n) || n < 0) return '--';
    if (n < 1024) return Math.round(n) + ' B';
    if (n < 1024 * 1024) return (n / 1024).toFixed(2) + ' KB';
    if (n < 1024 * 1024 * 1024) return (n / (1024 * 1024)).toFixed(2) + ' MB';
    return (n / (1024 * 1024 * 1024)).toFixed(2) + ' GB';
  }

  function formatDate(modifiedSec) {
    var sec = Number(modifiedSec);
    if (!isFinite(sec) || sec <= 0) return '--';
    var d = new Date(sec * 1000);
    if (isNaN(d.getTime())) return '--';
    return d.getFullYear() + '年' + pad2(d.getMonth() + 1) + '月' + pad2(d.getDate()) + '日';
  }

  function formatKind(entry) {
    if (entry.isDir) return '文件夹';
    var kind = String(entry.kind || '').toLowerCase();
    var map = {
      dir: '文件夹',
      image: '图片',
      video: '视频',
      audio: '音频',
      archive: '归档',
      code: '代码',
      text: '文本',
      doc: '文档',
      pdf: 'PDF',
      app: '程序',
      file: '文件'
    };
    return map[kind] || (entry.kind ? String(entry.kind) : '文件');
  }

  function mapEntries(entries) {
    if (!Array.isArray(entries)) return [];
    return entries.map(function (e) {
      return {
        name: String(e.name || ''),
        path: String(e.path || ''),
        folder: Boolean(e.isDir),
        isDir: Boolean(e.isDir),
        modifiedSec: Number(e.modifiedSec || 0),
        date: formatDate(e.modifiedSec),
        type: formatKind(e),
        size: e.isDir ? '--' : formatBytes(e.size),
        rawSize: Number(e.size || 0)
      };
    });
  }

  function applyPaneSort(pane) {
    if (!pane || !pane.sortBy || !Array.isArray(pane.files)) return;
    var key = pane.sortBy;
    var dirFactor = pane.sortAsc ? 1 : -1;
    pane.files.sort(function (a, b) {
      if (Boolean(a.folder) !== Boolean(b.folder)) {
        return a.folder ? -1 : 1;
      }
      var cmp = 0;
      if (key === 'size') {
        cmp = (Number(a.rawSize || 0) - Number(b.rawSize || 0));
      } else if (key === 'date') {
        if (a.modifiedSec != null || b.modifiedSec != null) {
          cmp = Number(a.modifiedSec || 0) - Number(b.modifiedSec || 0);
        } else {
          cmp = String(a.date || '').localeCompare(String(b.date || ''), 'zh-Hans-CN');
        }
      } else if (key === 'type') {
        cmp = String(a.type || '').localeCompare(String(b.type || ''), 'zh-Hans-CN');
      } else {
        cmp = String(a.name || '').localeCompare(String(b.name || ''), 'zh-Hans-CN');
      }
      if (cmp === 0) {
        cmp = String(a.name || '').localeCompare(String(b.name || ''), 'zh-Hans-CN');
      }
      return cmp * dirFactor;
    });
  }

  function isRemoteReady() {
    if (!IS_TAURI) return true;
    var rs = state.remoteSession;
    return Boolean(
      rs.active &&
        rs.connected &&
        !rs.watchOnly &&
        rs.allowFileTransfer
    );
  }

  function defaultFileForbiddenUiError() {
    return {
      code: 'tool.forbidden',
      title: '工具权限受限',
      message: '被控端未允许在本次会话中使用文件传输。',
      suggestion: '如需继续，请让被控端在「设置 → 安全」中开启「被远程协助时允许文件互传」。',
      severity: 'warning',
      presentation: 'banner',
      action: 'none',
      retryable: false,
      status: null,
      detail: null
    };
  }

  function renderPermissionBanner(uiErr) {
    var bannerEl = document.getElementById('tr-perm-banner');
    if (!bannerEl) return;
    if (!uiErr) {
      bannerEl.textContent = '';
      bannerEl.hidden = true;
      return;
    }
    if (ErrorDisplay) {
      ErrorDisplay.renderBanner(bannerEl, uiErr);
    } else {
      bannerEl.textContent = errMessage(uiErr);
      bannerEl.hidden = false;
    }
  }

  function syncTransferBanner() {
    var rs = state.remoteSession;
    renderPermissionBanner(rs.permissionUiError || rs.endedUiError || null);
  }

  function parentDir(dirPath) {
    if (!dirPath) return '';
    var s = String(dirPath);
    /* Windows 盘符根路径如 C:\ / C:/ / C: */
    if (/^[A-Za-z]:[\\/]?$/.test(s)) {
      return s;
    }
    /* Windows UNC 共享根路径如 \\server\share 或 \\server\share\ */
    if (/^(?:\\\\|\/\/)[^\\/]+[\\/][^\\/]+[\\/]?$/.test(s)) {
      return s;
    }
    var trimmed = s.replace(/[\\/]+$/, '');
    if (!trimmed) return '/';
    var slashIdx = Math.max(trimmed.lastIndexOf('/'), trimmed.lastIndexOf('\\'));
    if (slashIdx < 0) return trimmed;
    if (slashIdx === 0) return '/';
    var parent = trimmed.slice(0, slashIdx);
    if (/^[A-Za-z]:$/.test(parent)) {
      return parent + (trimmed.charAt(slashIdx) === '/' ? '/' : '\\');
    }
    return parent;
  }

  function errMessage(err) {
    if (!err) return '操作失败';
    if (ErrorDisplay) {
      var summary = ErrorDisplay.formatSummary(err, '');
      if (summary) return summary;
    }
    if (typeof err === 'string') return err;
    if (err.message) return String(err.message);
    return String(err);
  }

  function handleRemoteToolError(err, prefix) {
    var ui = ErrorDisplay ? ErrorDisplay.extractUiError(err) : null;
    if (ui && ui.code === 'tool.forbidden') {
      ns.applyFileTransferPermission(false, ui);
      if (ErrorDisplay) {
        ErrorDisplay.showToast(ui, { toastFn: toast });
      } else {
        toast(ui.message || '被控端已禁止使用文件传输');
      }
      return ui.message || '被控端已禁止使用文件传输';
    }
    var msg = errMessage(err);
    toast(prefix ? prefix + msg : msg);
    return msg;
  }

  function mapTransferItem(item) {
    var total = Number(item.totalBytes || 0);
    var done = Number(item.doneBytes || 0);
    var pct = total > 0 ? Math.min(100, Math.round((done * 100) / total)) : (item.status === 'done' ? 100 : 0);
    return {
      id: Number(item.id),
      name: String(item.name || ''),
      direction: item.direction === 'download' ? 'download' : 'upload',
      status: String(item.status || 'active'),
      totalBytes: total,
      doneBytes: done,
      size: formatBytes(total),
      progress: pct,
      from: String(item.fromPath || ''),
      to: String(item.toPath || ''),
      hint: item.error ? String(item.error) : ''
    };
  }

  /* ── 面板勾选状态持久化辅助 ──────────────────────────────── */

  function entrySelectionKey(file) {
    if (!file) return '';
    return String(file.path || file.name || '');
  }

  function paneForElement(paneEl) {
    if (!paneEl) return null;
    if (state.panes.local.el === paneEl) return state.panes.local;
    if (state.panes.remote.el === paneEl) return state.panes.remote;
    return null;
  }

  function clearPaneSelection(pane) {
    if (!pane) return;
    pane.selectedKeys = Object.create(null);
  }

  function setPaneKeySelected(pane, key, checked) {
    if (!pane || !key) return;
    if (!pane.selectedKeys) pane.selectedKeys = Object.create(null);
    if (checked) {
      pane.selectedKeys[key] = true;
    } else {
      delete pane.selectedKeys[key];
    }
  }

  function prunePaneSelection(pane) {
    if (!pane || !pane.selectedKeys) return;
    var existing = Object.create(null);
    (pane.files || []).forEach(function (file) {
      var k = entrySelectionKey(file);
      if (k) existing[k] = true;
    });
    Object.keys(pane.selectedKeys).forEach(function (k) {
      if (!existing[k]) {
        delete pane.selectedKeys[k];
      }
    });
  }

  /* ── 双栏文件浏览器渲染 ─────────────────────────────────── */

  function renderPane(pane) {
    var paneEl = pane.el;
    if (!paneEl) return;

    var sameDir = pane.dir === pane.lastRenderedDir;
    var prevTbody = paneEl.querySelector('.tr-tbody');
    var prevScrollTop = prevTbody && sameDir ? Number(prevTbody.scrollTop || 0) : 0;
    if (!sameDir) {
      clearPaneSelection(pane);
    }

    applyPaneSort(pane);
    prunePaneSelection(pane);
    var rs = state.remoteSession;
    var files = pane.files || [];
    var dirDisplay = pane.dir || (pane.loading ? '加载中…' : '--');
    var paneEnabled = pane.side === 'local' || isRemoteReady();

    function toolBtn(action, disabled, label, iconName) {
      var attrs = {
        type: 'button',
        className: 'btn btn--ghost',
        'aria-label': label,
        title: label
      };
      if (IS_TAURI) {
        attrs['data-action'] = action;
        if (disabled) attrs.disabled = true;
      } else {
        attrs['data-toast'] = true;
      }
      return dom('button', attrs, svgIcon(iconName));
    }

    var pathWidget;
    if (IS_TAURI && pane.editingPath) {
      pathWidget = dom(
        'form',
        {
          className: 'tr-path',
          'data-path-form': pane.side,
          style: 'flex:1;padding:0;border:0;background:transparent;display:flex;gap:6px;'
        },
        [
          dom('input', {
            type: 'text',
            className: 'tr-path',
            'data-path-input': true,
            autocomplete: 'off',
            spellcheck: 'false',
            value: dirDisplay,
            'aria-label': '输入目录路径',
            style: 'cursor:text;flex:1;'
          }),
          dom('button', {
            type: 'submit',
            className: 'btn btn--primary',
            style: 'height:28px;padding:0 10px;font-size:var(--size-secondary);',
            textContent: '前往'
          }),
          dom('button', {
            type: 'button',
            className: 'btn btn--secondary',
            'data-action': 'path-cancel',
            style: 'height:28px;padding:0 8px;font-size:var(--size-secondary);',
            textContent: '取消'
          })
        ]
      );
    } else {
      var pathBtnAttrs = {
        type: 'button',
        className: 'tr-path',
        'aria-label': '当前路径（点击可编辑跳转）',
        title: dirDisplay
      };
      if (IS_TAURI) {
        if (paneEnabled) {
          pathBtnAttrs['data-action'] = 'edit-path';
        } else {
          pathBtnAttrs.disabled = true;
        }
      } else {
        pathBtnAttrs['data-toast'] = true;
      }
      pathWidget = dom('button', pathBtnAttrs, [
        dom('span', { className: 'tr-path__icon' }, svgIcon('folder')),
        dom('span', { className: 'tr-path__value', textContent: dirDisplay }),
        dom('span', { className: 'tr-path__chevron' }, svgIcon('chevronDown'))
      ]);
    }

    var toolsEl = dom('div', { className: 'tr-pane__tools' }, [
      toolBtn('back', !(paneEnabled && pane.history.length), '返回', 'arrowLeft'),
      toolBtn('up', !(paneEnabled && pane.dir && parentDir(pane.dir) !== pane.dir), '上级', 'arrowUp'),
      toolBtn('refresh', !paneEnabled, '刷新', 'rotateCw'),
      toolBtn('mkdir', !(paneEnabled && pane.dir), '新建文件夹', 'folderPlus'),
      pathWidget
    ]);

    var mkdirBarEl = null;
    if (IS_TAURI && pane.mkdirOpen) {
      mkdirBarEl = dom('form', { className: 'tr-pane__tools', 'data-mkdir-form': pane.side }, [
        dom('input', {
          type: 'text',
          className: 'tr-path',
          'data-mkdir-input': true,
          autocomplete: 'off',
          spellcheck: 'false',
          placeholder: '输入新文件夹名称',
          'aria-label': '新文件夹名称',
          style: 'cursor:text;'
        }),
        dom('button', {
          type: 'submit',
          className: 'btn btn--primary',
          style: 'height:30px;padding:0 12px;font-size:var(--size-secondary);',
          textContent: '创建'
        }),
        dom('button', {
          type: 'button',
          className: 'btn btn--secondary',
          'data-action': 'mkdir-cancel',
          style: 'height:30px;padding:0 10px;font-size:var(--size-secondary);',
          textContent: '取消'
        })
      ]);
    }

    function thEl(colKey, label, extraCls) {
      var active = pane.sortBy === colKey;
      var arrowAttrs = { className: 'tr-th__sort' };
      if (active && !pane.sortAsc) {
        arrowAttrs.style = 'transform:rotate(180deg);display:inline-flex;';
      }
      return dom(
        'span',
        {
          role: 'columnheader',
          tabindex: '0',
          className: 'tr-th' + (extraCls ? ' ' + extraCls : '') + (active ? ' is-sorted' : ''),
          'data-sort': colKey,
          style: 'cursor:pointer;'
        },
        [label, dom('span', arrowAttrs, svgIcon('chevronDown'))]
      );
    }

    var theadEl = dom('div', { className: 'tr-thead', role: 'row' }, [
      dom('span', { role: 'columnheader' }),
      thEl('name', '名称', ''),
      thEl('date', '修改日期', ''),
      thEl('type', '类型', ''),
      thEl('size', '大小', 'tr-th--num')
    ]);

    var contentEl;
    if (pane.error) {
      if (pane.side === 'remote' && IS_TAURI && !isRemoteReady() && !rs.watchOnly && (rs.phase === 'reconnecting' || !rs.active)) {
        contentEl = dom('div', { className: 'tr-empty', style: 'flex-direction:column;gap:10px;padding:16px;text-align:center;' }, [
          dom('span', { textContent: pane.error }),
          dom('button', {
            type: 'button',
            className: 'btn btn--primary',
            'data-action': 'reconnect-now',
            style: 'height:30px;padding:0 14px;font-size:var(--size-secondary);',
            textContent: rs.phase === 'reconnecting' ? '立即重试' : '重新连接'
          })
        ]);
      } else {
        contentEl = dom('div', { className: 'tr-empty', textContent: pane.error });
      }
    } else if (pane.loading && !files.length) {
      contentEl = dom('div', { className: 'tr-empty', textContent: '正在读取目录…' });
    } else if (!files.length) {
      contentEl = dom('div', { className: 'tr-empty', textContent: '此文件夹为空' });
    } else {
      var tbodyEl = dom('div', { className: 'tr-tbody', role: 'rowgroup' });
      var rowsFrag = document.createDocumentFragment();
      files.forEach(function (file, index) {
        var selKey = entrySelectionKey(file);
        var isSelected = Boolean(selKey && pane.selectedKeys && pane.selectedKeys[selKey]);
        rowsFrag.appendChild(
          dom(
            'div',
            {
              className: 'tr-file-row' + (isSelected ? ' is-selected' : ''),
              role: 'row',
              'data-index': String(index)
            },
            [
              dom('span', { className: 'tr-file-row__check', role: 'cell' }, [
                dom('input', {
                  type: 'checkbox',
                  className: 'checkbox',
                  checked: isSelected,
                  'aria-label': file.name
                })
              ]),
              dom('span', { className: 'tr-file-row__name', role: 'cell' }, [
                dom(
                  'span',
                  { className: 'tr-file-row__icon' + (file.folder ? ' tr-file-row__icon--folder' : '') },
                  svgIcon(file.folder ? 'folder' : 'file')
                ),
                dom('span', { className: 'tr-file-row__label', 'data-full': file.name, title: file.name, textContent: file.name })
              ]),
              dom('span', { className: 'tr-file-row__meta', role: 'cell', textContent: file.date }),
              dom('span', { className: 'tr-file-row__meta', role: 'cell', textContent: file.type }),
              dom('span', { className: 'tr-file-row__size', role: 'cell', textContent: file.size })
            ]
          )
        );
      });
      tbodyEl.appendChild(rowsFrag);
      contentEl = tbodyEl;
    }

    clearChildren(paneEl);
    var paneFrag = document.createDocumentFragment();
    paneFrag.appendChild(toolsEl);
    if (mkdirBarEl) paneFrag.appendChild(mkdirBarEl);
    paneFrag.appendChild(dom('div', { className: 'tr-table' }, [theadEl, contentEl]));
    paneEl.appendChild(paneFrag);

    pane.lastRenderedDir = pane.dir;
    if (prevScrollTop > 0) {
      var nextTbody = paneEl.querySelector('.tr-tbody');
      if (nextTbody) nextTbody.scrollTop = prevScrollTop;
    }

    if (IS_TAURI && pane.editingPath) {
      var pathInput = paneEl.querySelector('[data-path-input]');
      if (pathInput) {
        pathInput.focus();
        pathInput.select();
      }
    } else if (IS_TAURI && pane.mkdirOpen) {
      var input = paneEl.querySelector('[data-mkdir-input]');
      if (input) input.focus();
    }

    syncSendState();
  }

  /* ── 队列按 ID 合帧增量渲染（零全量重建、零布局抖动） ──────── */

  var queueRowNodes = Object.create(null);
  var queueOrderKeys = [];
  var queueRafId = 0;
  var queueRafIsTimeout = false;
  var queueNeedsFullRebuild = false;
  var dirtyRowKeys = Object.create(null);

  function buildStatusCell(row) {
    if (row.status === 'done') {
      var doneLabel = row.direction === 'download' ? '已接收' : '已发送';
      return {
        el: dom('span', { className: 'tr-qrow__status tr-qrow__status--done', role: 'cell' }, [
          svgIcon('check'),
          dom('span', { className: 'tr-qrow__status-text', textContent: doneLabel })
        ]),
        fillEl: null,
        pctEl: null
      };
    }
    if (row.status === 'failed' || row.status === 'cancelled') {
      var failLabel = row.status === 'cancelled' ? '已取消' : '失败';
      var hint = row.hint || (row.status === 'cancelled' ? '已取消传输' : '传输失败');
      return {
        el: dom('span', { className: 'tr-qrow__status tr-qrow__status--failed', role: 'cell', title: hint }, [
          svgIcon('x'),
          dom('span', { className: 'tr-qrow__status-text', textContent: failLabel })
        ]),
        fillEl: null,
        pctEl: null
      };
    }
    var pct = Math.max(0, Math.min(100, Number(row.progress || 0)));
    var fillEl = dom('span', { className: 'progress__fill' });
    fillEl.style.width = pct + '%';
    var pctEl = dom('span', { className: 'progress__pct', textContent: pct + '%' });
    return {
      el: dom('span', { className: 'tr-qrow__status tr-qrow__status--active', role: 'cell' }, [
        dom('span', { className: 'tr-qrow__status-text', textContent: '进行中' }),
        dom('span', { className: 'progress' }, [
          dom('span', { className: 'progress__track' }, fillEl),
          pctEl
        ])
      ]),
      fillEl: fillEl,
      pctEl: pctEl
    };
  }

  function buildQueueOpBtn(row, index) {
    if (IS_TAURI && row.status === 'active') {
      return dom(
        'button',
        {
          type: 'button',
          className: 'btn btn--ghost',
          'data-cancel': String(row.id),
          'aria-label': '取消任务',
          title: '取消'
        },
        svgIcon('x')
      );
    }
    var removeVal = IS_TAURI ? String(row.id) : String(index);
    return dom(
      'button',
      {
        type: 'button',
        className: 'btn btn--ghost',
        'data-remove': removeVal,
        'aria-label': '移除任务',
        title: '移除'
      },
      svgIcon('trash')
    );
  }

  function updateQueueCount() {
    var count = document.getElementById('queue-count');
    if (!count) return;
    var done = 0;
    for (var i = 0; i < state.queue.length; i += 1) {
      if (state.queue[i].status === 'done') done += 1;
    }
    count.textContent = '已传输 ' + done + ' 个文件';
  }

  function cancelScheduledQueueRender() {
    if (!queueRafId) return;
    if (queueRafIsTimeout) {
      window.clearTimeout(queueRafId);
    } else if (typeof window.cancelAnimationFrame === 'function') {
      window.cancelAnimationFrame(queueRafId);
    }
    queueRafId = 0;
    queueRafIsTimeout = false;
  }

  function renderQueueFull() {
    var body = document.getElementById('queue-body');
    var queue = state.queue;
    updateQueueCount();
    queueRowNodes = Object.create(null);
    queueOrderKeys = [];
    queueNeedsFullRebuild = false;
    dirtyRowKeys = Object.create(null);

    if (!body) return;
    clearChildren(body);

    if (!queue.length) {
      body.appendChild(dom('div', { className: 'tr-qempty', textContent: '暂无传输任务' }));
      return;
    }

    var frag = document.createDocumentFragment();
    queue.forEach(function (row, index) {
      var key = queueRowKey(row);
      var isDownload = row.direction === 'download';
      var fromPill = dom('span', {
        className: isDownload ? 'pill pill--remote' : 'pill pill--local',
        textContent: isDownload ? '远端' : '本机'
      });
      var toPill = dom('span', {
        className: isDownload ? 'pill pill--local' : 'pill pill--remote',
        textContent: isDownload ? '本机' : '远端'
      });
      var labelEl = dom('span', {
        className: 'tr-qrow__label',
        'data-full': row.name,
        title: row.name,
        textContent: row.name
      });
      var statusBuilt = buildStatusCell(row);
      var sizeEl = dom('span', { className: 'tr-qrow__size', role: 'cell', textContent: row.size });
      var fromEl = dom('span', { className: 'tr-qrow__mono', title: row.from, textContent: row.from });
      var toEl = dom('span', { className: 'tr-qrow__mono', title: row.to, textContent: row.to });
      var opCellEl = dom('span', { className: 'tr-qrow__op', role: 'cell' }, buildQueueOpBtn(row, index));
      var rowEl = dom(
        'div',
        { className: 'tr-qrow', role: 'row', 'data-index': String(index), 'data-row-key': key },
        [
          dom('span', { className: 'tr-qrow__name', role: 'cell' }, [
            dom('span', { className: 'tr-qrow__icon' }, svgIcon('file')),
            labelEl
          ]),
          statusBuilt.el,
          sizeEl,
          dom('span', { className: 'tr-qrow__path', role: 'cell' }, [fromPill, fromEl]),
          dom('span', { className: 'tr-qrow__path', role: 'cell' }, [toPill, toEl]),
          opCellEl
        ]
      );
      queueOrderKeys.push(key);
      queueRowNodes[key] = {
        rowEl: rowEl,
        labelEl: labelEl,
        statusEl: statusBuilt.el,
        fillEl: statusBuilt.fillEl,
        pctEl: statusBuilt.pctEl,
        sizeEl: sizeEl,
        fromPillEl: fromPill,
        fromEl: fromEl,
        toPillEl: toPill,
        toEl: toEl,
        opCellEl: opCellEl,
        direction: row.direction,
        status: row.status,
        hint: row.hint || ''
      };
      frag.appendChild(rowEl);
    });
    body.appendChild(frag);
  }

  function patchQueueRow(entry, row, index) {
    if (entry.sizeEl.textContent !== row.size) entry.sizeEl.textContent = row.size;
    if (entry.labelEl.textContent !== row.name) {
      entry.labelEl.textContent = row.name;
      entry.labelEl.setAttribute('data-full', row.name);
      entry.labelEl.setAttribute('title', row.name);
    }
    if (entry.fromEl.textContent !== row.from) {
      entry.fromEl.textContent = row.from;
      entry.fromEl.setAttribute('title', row.from);
    }
    if (entry.toEl.textContent !== row.to) {
      entry.toEl.textContent = row.to;
      entry.toEl.setAttribute('title', row.to);
    }
    var dirChanged = entry.direction !== row.direction;
    if (dirChanged) {
      var isDl = row.direction === 'download';
      entry.fromPillEl.className = isDl ? 'pill pill--remote' : 'pill pill--local';
      entry.fromPillEl.textContent = isDl ? '远端' : '本机';
      entry.toPillEl.className = isDl ? 'pill pill--local' : 'pill pill--remote';
      entry.toPillEl.textContent = isDl ? '本机' : '远端';
      entry.direction = row.direction;
    }
    if (entry.status === 'active' && row.status === 'active' && entry.fillEl && entry.pctEl) {
      var pct = Math.max(0, Math.min(100, Number(row.progress || 0)));
      var pctText = pct + '%';
      if (entry.fillEl.style.width !== pctText) entry.fillEl.style.width = pctText;
      if (entry.pctEl.textContent !== pctText) entry.pctEl.textContent = pctText;
      return;
    }
    var nextHint = row.hint || '';
    if (entry.status !== row.status || entry.hint !== nextHint || (dirChanged && row.status === 'done')) {
      var nextStatus = buildStatusCell(row);
      if (entry.statusEl.parentNode) {
        entry.statusEl.parentNode.replaceChild(nextStatus.el, entry.statusEl);
      }
      entry.statusEl = nextStatus.el;
      entry.fillEl = nextStatus.fillEl;
      entry.pctEl = nextStatus.pctEl;
      if (entry.status !== row.status) {
        clearChildren(entry.opCellEl);
        entry.opCellEl.appendChild(buildQueueOpBtn(row, index));
      }
      entry.status = row.status;
      entry.hint = nextHint;
    }
  }

  function flushQueueRender() {
    cancelScheduledQueueRender();
    if (queueNeedsFullRebuild) {
      renderQueueFull();
      return;
    }
    var keys = Object.keys(dirtyRowKeys);
    dirtyRowKeys = Object.create(null);
    if (!keys.length) return;

    var byKey = Object.create(null);
    for (var i = 0; i < state.queue.length; i += 1) {
      byKey[queueRowKey(state.queue[i])] = { row: state.queue[i], index: i };
    }
    for (var k = 0; k < keys.length; k += 1) {
      var key = keys[k];
      var entry = queueRowNodes[key];
      var found = byKey[key];
      if (!entry || !found) {
        renderQueueFull();
        return;
      }
      patchQueueRow(entry, found.row, found.index);
    }
    updateQueueCount();
  }

  function scheduleQueueUpdate(rowKey) {
    if (rowKey && !queueNeedsFullRebuild && queueRowNodes[rowKey]) {
      dirtyRowKeys[rowKey] = true;
    } else {
      queueNeedsFullRebuild = true;
    }
    if (queueRafId) return;
    if (typeof window.requestAnimationFrame === 'function') {
      queueRafIsTimeout = false;
      queueRafId = window.requestAnimationFrame(flushQueueRender);
    } else {
      queueRafIsTimeout = true;
      queueRafId = window.setTimeout(flushQueueRender, 16);
    }
  }

  function renderQueue() {
    cancelScheduledQueueRender();
    renderQueueFull();
  }

  function reconcileQueueRender() {
    cancelScheduledQueueRender();
    var queue = state.queue;
    if (queue.length === queueOrderKeys.length && queue.length > 0) {
      var sameOrder = true;
      for (var i = 0; i < queue.length; i += 1) {
        var key = queueRowKey(queue[i]);
        if (queueOrderKeys[i] !== key || !queueRowNodes[key]) {
          sameOrder = false;
          break;
        }
      }
      if (sameOrder) {
        queueNeedsFullRebuild = false;
        dirtyRowKeys = Object.create(null);
        for (var j = 0; j < queue.length; j += 1) {
          var rowKey = queueOrderKeys[j];
          patchQueueRow(queueRowNodes[rowKey], queue[j], j);
        }
        updateQueueCount();
        return;
      }
    }
    renderQueueFull();
  }

  /* ── 勾选状态 → 发送按钮激活（§6 W2） ───────────────────── */

  function checkedFiles(paneEl) {
    if (!paneEl) return [];
    return Array.prototype.filter
      .call(paneEl.querySelectorAll('.tr-file-row'), function (row) {
        var box = row.querySelector('.checkbox');
        var checked = Boolean(box && box.checked);
        row.classList.toggle('is-selected', checked);
        return checked;
      })
      .map(function (row) {
        return Number(row.getAttribute('data-index'));
      });
  }

  function clearPaneChecks(paneEl) {
    if (!paneEl) return;
    clearPaneSelection(paneForElement(paneEl));
    Array.prototype.forEach.call(paneEl.querySelectorAll('.tr-file-row'), function (row) {
      var box = row.querySelector('.checkbox');
      if (box) box.checked = false;
      row.classList.remove('is-selected');
    });
    syncSendState();
  }

  function syncSendState() {
    var ready = isRemoteReady();
    var localChecked = checkedFiles(state.panes.local.el).length > 0;
    var remoteChecked = checkedFiles(state.panes.remote.el).length > 0;
    document.getElementById('send-to-remote').disabled = !(ready && localChecked);
    document.getElementById('send-to-local').disabled = !(ready && remoteChecked);
  }

  function settleAll(promises) {
    if (typeof Promise.allSettled === 'function') {
      return Promise.allSettled(promises);
    }
    return Promise.all(
      promises.map(function (p) {
        return Promise.resolve(p).then(
          function (value) {
            return { status: 'fulfilled', value: value };
          },
          function (reason) {
            return { status: 'rejected', reason: reason };
          }
        );
      })
    );
  }

  function sortQueueDesc() {
    state.queue.sort(function (a, b) {
      return Number(b.id || 0) - Number(a.id || 0);
    });
  }

  function setHeaderDeviceName(elId, name) {
    var el = document.getElementById(elId);
    if (!el) return;
    el.textContent = name;
    el.title = name;
  }

  ns.svgIcon = svgIcon;
  ns.toast = toast;
  ns.formatBytes = formatBytes;
  ns.formatDate = formatDate;
  ns.formatKind = formatKind;
  ns.mapEntries = mapEntries;
  ns.applyPaneSort = applyPaneSort;
  ns.isRemoteReady = isRemoteReady;
  ns.defaultFileForbiddenUiError = defaultFileForbiddenUiError;
  ns.renderPermissionBanner = renderPermissionBanner;
  ns.syncTransferBanner = syncTransferBanner;
  ns.parentDir = parentDir;
  ns.errMessage = errMessage;
  ns.handleRemoteToolError = handleRemoteToolError;
  ns.mapTransferItem = mapTransferItem;
  ns.renderPane = renderPane;
  ns.entrySelectionKey = entrySelectionKey;
  ns.clearPaneSelection = clearPaneSelection;
  ns.setPaneKeySelected = setPaneKeySelected;
  ns.nextMockRowId = nextMockRowId;
  ns.queueRowKey = queueRowKey;
  ns.scheduleQueueUpdate = scheduleQueueUpdate;
  ns.flushQueueRender = flushQueueRender;
  ns.reconcileQueueRender = reconcileQueueRender;
  ns.renderQueue = renderQueue;
  ns.checkedFiles = checkedFiles;
  ns.clearPaneChecks = clearPaneChecks;
  ns.syncSendState = syncSendState;
  ns.settleAll = settleAll;
  ns.sortQueueDesc = sortQueueDesc;
  ns.setHeaderDeviceName = setHeaderDeviceName;
})();
