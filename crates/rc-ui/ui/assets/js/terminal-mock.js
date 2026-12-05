/* terminal-mock.js —— W3 终端远控共享常量、格式化/校验辅助与浏览器模拟传输层
 *
 * 加载顺序（由 terminal.html 维护）：
 *   1. terminal-mock.js     —— 本模块（常量、时间/名称/CSS/SVG 工具、createBrowserMockTransport）
 *   2. terminal-xterm.js    —— xterm.js/FitAddon/Unicode11Addon 实例、快捷键、ResizeObserver 与 Toast
 *   3. terminal-fonts.js    —— 终端字体管理（本机/远程字体列表、下载加载、字号与偏好持久化）
 *   4. terminal-sessions.js —— 会话管理列表、多标签、计时器、「...」菜单、重命名弹窗与视图切换
 *   5. terminal-events.js   —— 系统锁屏门禁、远端事件流与会话状态同步处理
 *   6. terminal.js          —— 本入口编排器（DOM 缓存、共享状态、Bridge 监听与 init 启动）
 *
 * 严禁使用 innerHTML / insertAdjacentHTML：所有自定义 DOM 节点一律经 createElement / createElementNS + textContent 渲染。
 */
(function () {
  'use strict';

  var ns = (globalThis.__rcTerminal = globalThis.__rcTerminal || {});

  var MAX_SESSIONS = 8;
  var MAX_NAME_CHARS = 64;
  var RESIZE_DEBOUNCE_MS = 100;
  var SVG_NS = 'http://www.w3.org/2000/svg';
  var DEFAULT_FONT_FAMILY = '"SF Mono", Menlo, Monaco, Consolas, "PingFang SC", monospace';

  function pad2(n) {
    return n < 10 ? '0' + n : String(n);
  }

  function formatHms(totalSec) {
    var s = Math.max(0, Math.floor(totalSec));
    var h = Math.floor(s / 3600);
    var m = Math.floor((s % 3600) / 60);
    var rem = s % 60;
    return pad2(h) + ':' + pad2(m) + ':' + pad2(rem);
  }

  function formatSessionTime(unixSec) {
    var sec = Number(unixSec);
    if (!sec || !isFinite(sec) || sec <= 0) {
      return '';
    }
    var d = new Date(sec * 1000);
    return (
      d.getFullYear() +
      '-' +
      pad2(d.getMonth() + 1) +
      '-' +
      pad2(d.getDate()) +
      ' ' +
      pad2(d.getHours()) +
      ':' +
      pad2(d.getMinutes())
    );
  }

  function validateSessionName(raw) {
    var trimmed = String(raw || '').trim();
    if (!trimmed) {
      return { ok: false, error: '会话名称不能为空' };
    }
    if (Array.from(trimmed).length > MAX_NAME_CHARS) {
      return { ok: false, error: '会话名称不能超过 ' + MAX_NAME_CHARS + ' 个字符' };
    }
    for (var i = 0; i < trimmed.length; i += 1) {
      var code = trimmed.charCodeAt(i);
      if (code < 0x20 || (code >= 0x7f && code <= 0x9f)) {
        return { ok: false, error: '会话名称不能包含控制字符' };
      }
    }
    return { ok: true, name: trimmed };
  }

  function createMoreIconSvg() {
    var svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('viewBox', '0 0 16 16');
    svg.setAttribute('width', '16');
    svg.setAttribute('height', '16');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('fill', 'currentColor');
    [3, 8, 13].forEach(function (cx) {
      var dot = document.createElementNS(SVG_NS, 'circle');
      dot.setAttribute('cx', String(cx));
      dot.setAttribute('cy', '8');
      dot.setAttribute('r', '1.35');
      svg.appendChild(dot);
    });
    return svg;
  }

  function errMessage(err, fallback) {
    if (!err) return fallback || '操作失败';
    if (typeof err === 'string') return err;
    if (err.message) return String(err.message);
    return String(err);
  }

  function readCssToken(name, fallback) {
    try {
      var val = window.getComputedStyle(document.documentElement).getPropertyValue(name);
      if (val && val.trim()) return val.trim();
    } catch (_e) {
      /* ignore */
    }
    return fallback;
  }

  /* ── 浏览器静态预览模拟传输层（!IS_TAURI） ───────────────── */
  function createBrowserMockTransport(emitEvent) {
    var nextId = 2;
    var nextSeq = 2;
    var mockList = [
      {
        termId: 1,
        name: 'session1',
        title: 'zsh',
        cwd: '/Users/yii',
        createdAtUnixSec: Math.floor(new Date(2026, 10, 21, 16, 45, 0).getTime() / 1000),
        cols: 80,
        rows: 24,
        attached: false,
        scrollback: 'yii@MacBook-Pro /Users/yii ~ > ',
        lineBuf: ''
      }
    ];

    function clonePublic(s) {
      return {
        termId: s.termId,
        name: s.name,
        title: s.title,
        cwd: s.cwd,
        createdAtUnixSec: s.createdAtUnixSec,
        cols: s.cols,
        rows: s.rows,
        attached: s.attached
      };
    }

    function findById(id) {
      for (var i = 0; i < mockList.length; i += 1) {
        if (mockList[i].termId === id) return mockList[i];
      }
      return null;
    }

    return {
      list: function () {
        window.setTimeout(function () {
          emitEvent({
            type: 'sessionList',
            sessions: mockList.map(clonePublic)
          });
        }, 0);
        return Promise.resolve();
      },
      open: function (cols, rows, name, attach) {
        if (mockList.length >= MAX_SESSIONS) {
          window.setTimeout(function () {
            emitEvent({
              type: 'opened',
              termId: 0,
              name: '',
              createdAtUnixSec: 0,
              title: '',
              cwd: '',
              attached: false,
              ok: false,
              error: '最多同时开启 ' + MAX_SESSIONS + ' 个终端会话'
            });
          }, 0);
          return Promise.resolve(0);
        }
        var termId = nextId++;
        var assignedName = name || 'session' + nextSeq++;
        var nowSec = Math.floor(Date.now() / 1000);
        var rec = {
          termId: termId,
          name: assignedName,
          title: 'zsh',
          cwd: '/Users/yii',
          createdAtUnixSec: nowSec,
          cols: cols,
          rows: rows,
          attached: Boolean(attach),
          scrollback: 'yii@MacBook-Pro /Users/yii ~ > ',
          lineBuf: ''
        };
        mockList.push(rec);
        window.setTimeout(function () {
          emitEvent({
            type: 'opened',
            termId: rec.termId,
            name: rec.name,
            createdAtUnixSec: rec.createdAtUnixSec,
            title: rec.title,
            cwd: rec.cwd,
            attached: rec.attached,
            ok: true,
            error: null
          });
          if (attach) {
            emitEvent({
              type: 'output',
              termId: rec.termId,
              textUtf8Lossy: rec.scrollback,
              bytes: []
            });
          }
        }, 0);
        return Promise.resolve(attach ? termId : 0);
      },
      attach: function (termId, cols, rows) {
        var rec = findById(termId);
        window.setTimeout(function () {
          if (!rec) {
            emitEvent({
              type: 'attached',
              termId: termId,
              session: null,
              ok: false,
              error: '终端会话不存在或已终止'
            });
            return;
          }
          rec.cols = cols;
          rec.rows = rows;
          rec.attached = true;
          emitEvent({
            type: 'attached',
            termId: termId,
            session: clonePublic(rec),
            ok: true,
            error: null
          });
          if (rec.scrollback) {
            emitEvent({
              type: 'output',
              termId: termId,
              textUtf8Lossy: rec.scrollback,
              bytes: []
            });
          }
        }, 0);
        return Promise.resolve();
      },
      detach: function (termId) {
        var rec = findById(termId);
        if (rec) rec.attached = false;
        return Promise.resolve();
      },
      rename: function (termId, name) {
        var check = validateSessionName(name);
        var rec = findById(termId);
        window.setTimeout(function () {
          if (!check.ok || !rec) {
            emitEvent({
              type: 'renamed',
              termId: termId,
              name: '',
              ok: false,
              error: !check.ok ? check.error : '终端会话不存在或已终止'
            });
            return;
          }
          rec.name = check.name;
          emitEvent({
            type: 'renamed',
            termId: termId,
            name: check.name,
            ok: true,
            error: null
          });
        }, 0);
        return Promise.resolve();
      },
      input: function (termId, data) {
        var rec = findById(termId);
        if (!rec) return Promise.resolve();
        var echo = '';
        for (var i = 0; i < data.length; i += 1) {
          var ch = data.charAt(i);
          if (ch === '\r' || ch === '\n') {
            var cmd = rec.lineBuf.trim();
            rec.lineBuf = '';
            echo += '\r\n' + (cmd ? cmd + '\r\n' : '') + 'yii@MacBook-Pro /Users/yii ~ > ';
          } else if (ch === '\x7f') {
            if (rec.lineBuf.length > 0) {
              rec.lineBuf = rec.lineBuf.slice(0, -1);
              echo += '\b \b';
            }
          } else if (ch >= ' ') {
            rec.lineBuf += ch;
            echo += ch;
          }
        }
        if (echo) {
          rec.scrollback += echo;
          if (rec.attached) {
            emitEvent({
              type: 'output',
              termId: termId,
              textUtf8Lossy: echo,
              bytes: []
            });
          }
        }
        return Promise.resolve();
      },
      inputBinary: function (termId, dataB64) {
        var decoded = '';
        try {
          decoded = typeof atob === 'function' ? atob(String(dataB64 || '')) : '';
        } catch (_e) {
          decoded = '';
        }
        return this.input(termId, decoded);
      },
      resize: function (termId, cols, rows) {
        var rec = findById(termId);
        if (rec) {
          rec.cols = cols;
          rec.rows = rows;
        }
        return Promise.resolve();
      },
      close: function (termId) {
        mockList = mockList.filter(function (item) {
          return item.termId !== termId;
        });
        window.setTimeout(function () {
          emitEvent({
            type: 'exited',
            termId: termId,
            code: 0
          });
        }, 0);
        return Promise.resolve();
      }
    };
  }

  ns.MAX_SESSIONS = MAX_SESSIONS;
  ns.MAX_NAME_CHARS = MAX_NAME_CHARS;
  ns.RESIZE_DEBOUNCE_MS = RESIZE_DEBOUNCE_MS;
  ns.DEFAULT_FONT_FAMILY = DEFAULT_FONT_FAMILY;
  ns.formatHms = formatHms;
  ns.formatSessionTime = formatSessionTime;
  ns.validateSessionName = validateSessionName;
  ns.createMoreIconSvg = createMoreIconSvg;
  ns.errMessage = errMessage;
  ns.readCssToken = readCssToken;
  ns.createBrowserMockTransport = createBrowserMockTransport;
})();
