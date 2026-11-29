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
        Api.input(tab.termId, data).catch(function () {});
      });

      xterm.onBinary(function (data) {
        if (state.viewMode !== 'terminal' || isAnyModalOpen()) return;
        var tab = ctx.sessions.getActiveTab();
        if (!tab || !tab.connected || tab.termId == null || !data) return;
        Api.input(tab.termId, data).catch(function () {});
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
