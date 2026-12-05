/* terminal-xterm.js —— W3 xterm.js 实例管理、剪贴板快捷键、ResizeObserver 与 Toast */
(function () {
  'use strict';

  var ns = (globalThis.__rcTerminal = globalThis.__rcTerminal || {});

  function initXterm(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var Bridge = ctx.Bridge;
    var Api = ctx.Api;
    var readCssToken = ns.readCssToken;
    var RESIZE_DEBOUNCE_MS = ns.RESIZE_DEBOUNCE_MS;

    var xterm = null;
    var fitAddon = null;
    var xtermMounted = false;
    var TERMINAL_INPUT_CHUNK_BYTES = 16 * 1024;
    var TERMINAL_INPUT_QUEUE_MAX_BYTES = 16 * 1024 * 1024;
    var TERMINAL_QUEUE_FULL_MAX_WAIT_MS = 10000;
    var inputQueues = Object.create(null);

    function utf8ByteLenOfCodePoint(cp) {
      if (cp <= 0x7f) return 1;
      if (cp <= 0x7ff) return 2;
      if (cp <= 0xffff) return 3;
      return 4;
    }

    /** 按 UTF-8 字节预算安全切片，绝不拆断 UTF-16 代理对或多字节 UTF-8 字符，返回精确字节数。 */
    function splitUtf8SafeItems(str, maxBytes) {
      if (!str) return { items: [], totalBytes: 0 };
      var len = str.length;
      var items = [];
      var totalBytes = 0;
      var start = 0;
      var curBytes = 0;
      var i = 0;
      while (i < len) {
        var unit = str.charCodeAt(i);
        var step = 1;
        var cp = unit;
        if (unit >= 0xd800 && unit <= 0xdbff && i + 1 < len) {
          var low = str.charCodeAt(i + 1);
          if (low >= 0xdc00 && low <= 0xdfff) {
            cp = 0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00);
            step = 2;
          }
        }
        var addBytes = utf8ByteLenOfCodePoint(cp);
        if (curBytes > 0 && curBytes + addBytes > maxBytes) {
          items.push({ binary: false, payload: str.slice(start, i), bytes: curBytes });
          totalBytes += curBytes;
          start = i;
          curBytes = 0;
        }
        curBytes += addBytes;
        i += step;
      }
      if (start < len) {
        items.push({
          binary: false,
          payload: start === 0 ? str : str.slice(start),
          bytes: curBytes
        });
        totalBytes += curBytes;
      }
      return { items: items, totalBytes: totalBytes };
    }

    var BASE64_CHARS = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';

    /** 将 Latin-1 二进制串（charCode 0x00..=0xFF）分块安全编码为标准 Base64，禁用 Function.apply 防栈溢出。 */
    function latin1SliceToBase64(str, start, end) {
      var len = end - start;
      if (len <= 0) return '';
      if (typeof window.btoa === 'function') {
        var parts = [];
        var step = 4096;
        for (var pos = start; pos < end; pos += step) {
          var lim = Math.min(end, pos + step);
          var seg = '';
          for (var k = pos; k < lim; k += 1) {
            seg += String.fromCharCode(str.charCodeAt(k) & 0xff);
          }
          parts.push(seg);
        }
        return window.btoa(parts.join(''));
      }
      var out = '';
      for (var i = start; i < end; i += 3) {
        var b0 = str.charCodeAt(i) & 0xff;
        var has1 = i + 1 < end;
        var has2 = i + 2 < end;
        var b1 = has1 ? str.charCodeAt(i + 1) & 0xff : 0;
        var b2 = has2 ? str.charCodeAt(i + 2) & 0xff : 0;
        var triple = (b0 << 16) | (b1 << 8) | b2;
        out +=
          BASE64_CHARS.charAt((triple >> 18) & 0x3f) +
          BASE64_CHARS.charAt((triple >> 12) & 0x3f) +
          (has1 ? BASE64_CHARS.charAt((triple >> 6) & 0x3f) : '=') +
          (has2 ? BASE64_CHARS.charAt(triple & 0x3f) : '=');
      }
      return out;
    }

    function splitBinaryBase64Chunks(str, maxBytes) {
      if (!str) return [];
      var out = [];
      for (var off = 0; off < str.length; off += maxBytes) {
        var end = Math.min(str.length, off + maxBytes);
        out.push({
          binary: true,
          payload: latin1SliceToBase64(str, off, end),
          bytes: end - off
        });
      }
      return out;
    }

    function isQueueFullError(err) {
      var msg = ns.errMessage(err, '').toLowerCase();
      return (
        msg.indexOf('队列繁忙') !== -1 ||
        msg.indexOf('queuefull') !== -1 ||
        msg.indexOf('queue full') !== -1
      );
    }

    function delayMs(ms) {
      return new Promise(function (resolve) {
        window.setTimeout(resolve, ms);
      });
    }

    function clearInputQueue(termId) {
      if (termId == null) {
        Object.keys(inputQueues).forEach(function (k) {
          inputQueues[k].items.length = 0;
          inputQueues[k].queuedBytes = 0;
          inputQueues[k].gen += 1;
        });
        return;
      }
      var q = inputQueues[String(termId)];
      if (q) {
        q.items.length = 0;
        q.queuedBytes = 0;
        q.gen += 1;
      }
    }

    function isTermSendable(termId) {
      var tab = state.tabByTermId[String(termId)];
      if (!tab || !tab.connected) return false;
      if (!state.sessionState.active || !state.sessionState.connected || state.sessionState.watchOnly) {
        return false;
      }
      if (state.terminalLockState && state.terminalLockState.required && !state.terminalLockState.unlocked) {
        return false;
      }
      return true;
    }

    function sendSingleItemWithRetry(termId, item, queue, expectedGen) {
      var waitedMs = 0;
      var attempt = 0;
      function tryOnce() {
        if (queue.gen !== expectedGen || !isTermSendable(termId)) {
          return Promise.resolve({ cancelled: true });
        }
        var call = item.binary
          ? typeof Api.inputBinary === 'function'
            ? Api.inputBinary(termId, item.payload)
            : Api.input(termId, item.payload)
          : Api.input(termId, item.payload);
        return Promise.resolve(call).then(
          function () {
            return { ok: true };
          },
          function (err) {
            if (queue.gen !== expectedGen || !isTermSendable(termId)) {
              return { cancelled: true };
            }
            if (isQueueFullError(err) && waitedMs < TERMINAL_QUEUE_FULL_MAX_WAIT_MS) {
              attempt += 1;
              var backoff = attempt === 1 ? 15 : attempt === 2 ? 30 : 50;
              waitedMs += backoff;
              return delayMs(backoff).then(tryOnce);
            }
            return Promise.reject(err);
          }
        );
      }
      return tryOnce();
    }

    function pumpTerminalQueue(termId) {
      var key = String(termId);
      var queue = inputQueues[key];
      if (!queue || queue.draining) return;
      queue.draining = true;
      var sentSinceYield = 0;

      function nextStep() {
        if (!queue.items.length) {
          queue.draining = false;
          queue.queuedBytes = 0;
          return;
        }
        if (!isTermSendable(termId)) {
          clearInputQueue(termId);
          queue.draining = false;
          return;
        }
        var item = queue.items.shift();
        queue.queuedBytes = Math.max(0, queue.queuedBytes - (item.bytes || 0));
        var expectedGen = queue.gen;
        sendSingleItemWithRetry(termId, item, queue, expectedGen).then(
          function (res) {
            if (!res || res.cancelled) {
              queue.draining = false;
              if (queue.items.length > 0 && isTermSendable(termId)) {
                pumpTerminalQueue(termId);
              }
              return;
            }
            sentSinceYield += 1;
            if (queue.items.length > 0 && sentSinceYield >= 4) {
              sentSinceYield = 0;
              delayMs(0).then(nextStep);
            } else {
              nextStep();
            }
          },
          function (err) {
            clearInputQueue(termId);
            queue.draining = false;
            showToast('终端输入发送失败：' + ns.errMessage(err, '未知错误'));
          }
        );
      }

      nextStep();
    }

    function enqueueTerminalItems(termId, items, totalBytes, isManualCtrlC) {
      if (!items.length) return;
      var key = String(termId);
      var queue = inputQueues[key];
      if (!queue) {
        queue = { items: [], queuedBytes: 0, draining: false, gen: 0 };
        inputQueues[key] = queue;
      }
      if (isManualCtrlC && queue.items.length > 0) {
        clearInputQueue(termId);
        showToast('已中止剩余粘贴输入');
      }
      if (queue.queuedBytes + totalBytes > TERMINAL_INPUT_QUEUE_MAX_BYTES) {
        showToast('粘贴内容过大（超过 16 MiB 上限），请改用文件传输');
        return;
      }
      for (var i = 0; i < items.length; i += 1) {
        queue.items.push(items[i]);
      }
      queue.queuedBytes += totalBytes;
      pumpTerminalQueue(termId);
    }

    function buildXtermTheme() {
      return {
        background: readCssToken('--terminal-bg', '#1A1B1F'),
        foreground: readCssToken('--terminal-fg', '#F2F3F5'),
        cursor: readCssToken('--accent', '#3370FF'),
        cursorAccent: readCssToken('--terminal-bg', '#1A1B1F'),
        selectionBackground: 'rgba(51, 112, 255, 0.35)',
        black: '#18181B',
        red: '#EF4444',
        green: '#22C55E',
        yellow: '#EAB308',
        blue: '#3B82F6',
        magenta: '#A855F7',
        cyan: '#06B6D4',
        white: '#E4E4E7',
        brightBlack: '#71717A',
        brightRed: '#F87171',
        brightGreen: '#4ADE80',
        brightYellow: '#FACC15',
        brightBlue: '#60A5FA',
        brightMagenta: '#C084FC',
        brightCyan: '#22D3EE',
        brightWhite: '#FAFAFA'
      };
    }

    function copyTextToClipboard(text) {
      if (!text) return false;
      if (Bridge && typeof Bridge.copyText === 'function') {
        Bridge.copyText(text).catch(function () {});
        return true;
      }
      if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
        navigator.clipboard.writeText(text).catch(function () {});
        return true;
      }
      return false;
    }

    function isAnyModalOpen() {
      if (dom.renameBackdropEl && !dom.renameBackdropEl.hidden) return true;
      if (dom.fontBackdropEl && !dom.fontBackdropEl.hidden) return true;
      if (dom.lockGateEl && !dom.lockGateEl.hidden) return true;
      return false;
    }

    function ensureXterm() {
      if (xterm) return xterm;
      if (typeof window.Terminal !== 'function') {
        return null;
      }
      var fontState = state.fontState;
      xterm = new window.Terminal({
        allowProposedApi: true,
        cursorBlink: true,
        cursorStyle: 'block',
        scrollback: 5000,
        convertEol: false,
        macOptionClickForcesSelection: true,
        fontFamily: ctx.fonts.resolveActiveFontFamilyCss(),
        fontSize: ctx.fonts.clampFontSize(fontState ? fontState.size : 13),
        lineHeight: 1.32,
        theme: buildXtermTheme()
      });

      if (window.FitAddon && typeof window.FitAddon.FitAddon === 'function') {
        fitAddon = new window.FitAddon.FitAddon();
        xterm.loadAddon(fitAddon);
      }

      if (window.Unicode11Addon && typeof window.Unicode11Addon.Unicode11Addon === 'function') {
        try {
          var u11 = new window.Unicode11Addon.Unicode11Addon();
          xterm.loadAddon(u11);
          if (xterm.unicode) {
            xterm.unicode.activeVersion = '11';
          }
        } catch (_e) {
          /* ignore if unsupported */
        }
      }

      xterm.onData(function (data) {
        if (state.viewMode !== 'terminal' || isAnyModalOpen()) return;
        var tab = ctx.sessions.getActiveTab();
        if (!tab || !tab.connected || tab.termId == null || !data) return;
        var sliced = splitUtf8SafeItems(data, TERMINAL_INPUT_CHUNK_BYTES);
        enqueueTerminalItems(tab.termId, sliced.items, sliced.totalBytes, data === '\x03');
      });

      xterm.onBinary(function (data) {
        if (state.viewMode !== 'terminal' || isAnyModalOpen()) return;
        var tab = ctx.sessions.getActiveTab();
        if (!tab || !tab.connected || tab.termId == null || !data) return;
        var items = splitBinaryBase64Chunks(data, TERMINAL_INPUT_CHUNK_BYTES);
        enqueueTerminalItems(tab.termId, items, data.length, false);
      });

      xterm.onTitleChange(function (title) {
        var tab = ctx.sessions.getActiveTab();
        if (tab && title) {
          tab.title = title;
          ctx.sessions.syncLiveChrome();
        }
      });

      xterm.attachCustomKeyEventHandler(function (e) {
        if (state.viewMode !== 'terminal' || isAnyModalOpen()) return false;
        if (e.type !== 'keydown') return true;
        var lower = (e.key || '').toLowerCase();

        // macOS Cmd+C：选中文本时复制并阻止 WKWebView 默认菜单竞态覆写剪贴板，无选中时忽略
        if (e.metaKey && !e.ctrlKey && !e.altKey && lower === 'c') {
          if (xterm.hasSelection()) {
            e.preventDefault();
            copyTextToClipboard(xterm.getSelection());
            return false;
          }
          return false;
        }
        // macOS Cmd+V：交由浏览器原生 paste 事件（xterm 内部自动处理括号粘贴）
        if (e.metaKey && !e.ctrlKey && !e.altKey && lower === 'v') {
          return false;
        }
        // macOS Cmd+A：全选终端缓冲
        if (e.metaKey && !e.ctrlKey && !e.altKey && lower === 'a') {
          e.preventDefault();
          xterm.selectAll();
          return false;
        }
        // macOS Cmd+K：清屏
        if (e.metaKey && !e.ctrlKey && !e.altKey && lower === 'k') {
          e.preventDefault();
          xterm.clear();
          return false;
        }
        // Ctrl+Shift+C / Ctrl+Shift+V 兼容 Linux/Win 习惯
        if (e.ctrlKey && e.shiftKey && !e.metaKey && !e.altKey) {
          if (lower === 'c' && xterm.hasSelection()) {
            copyTextToClipboard(xterm.getSelection());
            return false;
          }
          if (lower === 'v') {
            if (navigator.clipboard && typeof navigator.clipboard.readText === 'function') {
              navigator.clipboard
                .readText()
                .then(function (txt) {
                  if (txt && xterm) xterm.paste(txt);
                })
                .catch(function () {});
            }
            return false;
          }
        }
        return true;
      });

      return xterm;
    }

    function mountXtermIfNeeded() {
      var t = ensureXterm();
      if (!t) return null;
      if (!xtermMounted) {
        dom.screenEl.textContent = '';
        t.open(dom.screenEl);
        xtermMounted = true;
        ctx.fonts.applyActiveFontFromState();
      }
      return t;
    }

    function computeAndFitGrid(forceNotify) {
      var t = mountXtermIfNeeded();
      var cols = state.lastCols > 0 ? state.lastCols : 80;
      var rows = state.lastRows > 0 ? state.lastRows : 24;
      if (t && fitAddon && state.viewMode === 'terminal') {
        try {
          var dims = fitAddon.proposeDimensions();
          if (dims && dims.cols && dims.rows && isFinite(dims.cols) && isFinite(dims.rows)) {
            cols = Math.min(512, Math.max(40, Math.floor(dims.cols)));
            rows = Math.min(512, Math.max(12, Math.floor(dims.rows)));
            if (t.cols !== cols || t.rows !== rows) {
              t.resize(cols, rows);
            }
          }
        } catch (_e) {
          /* ignore layout-not-ready */
        }
      }
      var changed = cols !== state.lastCols || rows !== state.lastRows;
      state.lastCols = cols;
      state.lastRows = rows;
      if (changed || forceNotify) {
        var tab = ctx.sessions.getActiveTab();
        if (tab && tab.connected && tab.termId != null) {
          Api.resize(tab.termId, cols, rows).catch(function () {});
        }
      }
      return { cols: cols, rows: rows };
    }

    function resetXtermView() {
      var t = mountXtermIfNeeded();
      if (t) {
        t.reset();
      }
    }

    function writeSystemNoticeToXterm(text) {
      var t = mountXtermIfNeeded();
      if (t && text) {
        t.writeln('\r\n\x1b[90m' + String(text) + '\x1b[0m');
      }
    }

    function showToast(msg) {
      if (!dom.toastEl || !msg) return;
      dom.toastEl.textContent = String(msg);
      dom.toastEl.classList.add('is-visible');
      window.clearTimeout(state.toastTimer);
      state.toastTimer = window.setTimeout(function () {
        dom.toastEl.classList.remove('is-visible');
      }, 2000);
    }

    /* ── ResizeObserver（100ms 防抖） ───────────────────────── */

    function scheduleFitResize() {
      if (state.viewMode !== 'terminal') return;
      window.clearTimeout(state.resizeTimer);
      state.resizeTimer = window.setTimeout(function () {
        computeAndFitGrid(false);
      }, RESIZE_DEBOUNCE_MS);
    }

    if (typeof window.ResizeObserver === 'function') {
      var ro = new window.ResizeObserver(scheduleFitResize);
      ro.observe(dom.screenEl);
    } else {
      window.addEventListener('resize', scheduleFitResize);
    }

    ctx.xterm = {
      isAnyModalOpen: isAnyModalOpen,
      ensureXterm: ensureXterm,
      mountXtermIfNeeded: mountXtermIfNeeded,
      computeAndFitGrid: computeAndFitGrid,
      resetXtermView: resetXtermView,
      writeSystemNoticeToXterm: writeSystemNoticeToXterm,
      showToast: showToast,
      clearInputQueue: clearInputQueue,
      getXterm: function () {
        return xterm;
      },
      isXtermMounted: function () {
        return xtermMounted;
      }
    };
  }

  ns.initXterm = initXterm;
})();
