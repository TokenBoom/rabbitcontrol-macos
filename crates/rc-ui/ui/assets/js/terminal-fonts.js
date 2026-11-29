/* terminal-fonts.js —— W3 终端字体管理（本机 / 远程机器字体 + 字号 + 偏好持久化） */
(function () {
  'use strict';

  var ns = (globalThis.__rcTerminal = globalThis.__rcTerminal || {});

  function initFonts(ctx) {
    var dom = ctx.dom;
    var state = ctx.state;
    var Bridge = ctx.Bridge;
    var IS_TAURI = ctx.IS_TAURI;
    var errMessage = ns.errMessage;
    var DEFAULT_FONT_FAMILY = ns.DEFAULT_FONT_FAMILY;

    var FONT_STORAGE_KEY = 'rc.terminal.fontPrefs.v1';

    function clampFontSize(raw) {
      var n = Math.round(Number(raw) || 13);
      if (!isFinite(n)) return 13;
      return Math.max(10, Math.min(28, n));
    }

    function readCachedFontPrefs() {
      try {
        var raw = window.localStorage ? window.localStorage.getItem(FONT_STORAGE_KEY) : null;
        if (!raw) return null;
        var parsed = JSON.parse(raw);
        if (!parsed || typeof parsed !== 'object') return null;
        var src = String(parsed.source || 'default');
        if (src !== 'local' && src !== 'remote' && src !== 'default') src = 'default';
        return {
          source: src,
          family: src === 'default' || !parsed.family ? '' : String(parsed.family),
          fontId: src === 'default' || !parsed.fontId ? '' : String(parsed.fontId),
          size: clampFontSize(parsed.size)
        };
      } catch (_e) {
        return null;
      }
    }

    var fontState = (state.fontState = {
      source: 'default', /* 'default' | 'local' | 'remote' */
      family: '',
      fontId: '',
      size: 13,
      modalTab: 'local',
      draftSource: 'default',
      draftFamily: '',
      draftFontId: '',
      draftSize: 13,
      localFonts: null,
      remoteFonts: null,
      localLoading: false,
      remoteLoading: false,
      loadedAliases: Object.create(null),
      loadingLocalFaces: Object.create(null),
      pendingFetch: null,
      autoRestoredRemote: false
    });

    var cachedFontInit = readCachedFontPrefs();
    if (cachedFontInit) {
      fontState.source = cachedFontInit.source;
      fontState.family = cachedFontInit.family;
      fontState.fontId = cachedFontInit.fontId;
      fontState.size = cachedFontInit.size;
    }

    function writeCachedFontPrefs() {
      try {
        if (!window.localStorage) return;
        window.localStorage.setItem(
          FONT_STORAGE_KEY,
          JSON.stringify({
            source: fontState.source,
            family: fontState.source === 'default' ? '' : fontState.family || '',
            fontId: fontState.source === 'default' ? '' : fontState.fontId || '',
            size: clampFontSize(fontState.size)
          })
        );
      } catch (_e) {
        /* ignore storage restrictions */
      }
    }

    function sanitizeFontFamilyCss(name) {
      return String(name || '').replace(/['"\\;\r\n{}]/g, '').trim();
    }

    function remoteFontAlias(fontId) {
      return 'rc-remote-' + String(fontId || '').replace(/[^a-zA-Z0-9_-]/g, '').slice(0, 32);
    }

    function localAliasKey(fontId, family) {
      if (fontId) return 'local:' + String(fontId);
      if (family) return 'local-fam:' + String(family).toLowerCase();
      return '';
    }

    function localFontAlias(fontId, family) {
      var raw = String(fontId || family || 'font').replace(/[^a-zA-Z0-9_-]/g, '');
      return 'rc-local-' + (raw || 'font').slice(0, 32);
    }

    function toArrayBuffer(raw) {
      if (raw instanceof ArrayBuffer) return raw;
      if (ArrayBuffer.isView(raw)) {
        return raw.buffer.slice(raw.byteOffset, raw.byteOffset + raw.byteLength);
      }
      if (Array.isArray(raw)) {
        return new Uint8Array(raw).buffer;
      }
      return null;
    }

    function setFontStatus(msg) {
      if (dom.fontStatusEl) dom.fontStatusEl.textContent = msg ? String(msg) : '';
    }

    function resolveActiveFontFamilyCss() {
      if (fontState.source === 'local' && (fontState.family || fontState.fontId)) {
        var locKey = localAliasKey(fontState.fontId, fontState.family);
        var locAlias = locKey ? fontState.loadedAliases[locKey] : '';
        var safeLoc = sanitizeFontFamilyCss(fontState.family);
        var parts = [];
        if (locAlias) parts.push('"' + locAlias + '"');
        if (safeLoc) parts.push('"' + safeLoc + '"');
        if (parts.length > 0) {
          return parts.join(', ') + ', ' + DEFAULT_FONT_FAMILY;
        }
      }
      if (fontState.source === 'remote' && fontState.fontId) {
        var alias = fontState.loadedAliases[fontState.fontId];
        if (alias) {
          return '"' + alias + '", ' + DEFAULT_FONT_FAMILY;
        }
        var safeRem = sanitizeFontFamilyCss(fontState.family);
        if (safeRem) {
          return '"' + safeRem + '", ' + DEFAULT_FONT_FAMILY;
        }
      }
      return DEFAULT_FONT_FAMILY;
    }

    function applyFontToXterm(fontFamilyCss, sizePx) {
      var sz = clampFontSize(sizePx);
      var fam = fontFamilyCss || DEFAULT_FONT_FAMILY;
      var t = ctx.xterm.ensureXterm();
      if (t) {
        t.options.fontFamily = fam;
        t.options.fontSize = sz;
        if (ctx.xterm.isXtermMounted() && state.viewMode === 'terminal') {
          window.requestAnimationFrame(function () {
            ctx.xterm.computeAndFitGrid(true);
            var cur = ctx.xterm.getXterm();
            if (cur && typeof cur.refresh === 'function') {
              cur.refresh(0, Math.max(0, cur.rows - 1));
            }
          });
          if (
            document.fonts &&
            document.fonts.ready &&
            typeof document.fonts.ready.then === 'function'
          ) {
            document.fonts.ready.then(function () {
              var cur = ctx.xterm.getXterm();
              if (cur && ctx.xterm.isXtermMounted() && state.viewMode === 'terminal') {
                ctx.xterm.computeAndFitGrid(true);
                if (typeof cur.refresh === 'function') {
                  cur.refresh(0, Math.max(0, cur.rows - 1));
                }
              }
            });
          }
        }
      }
    }

    function applyActiveFontFromState() {
      applyFontToXterm(resolveActiveFontFamilyCss(), fontState.size);
    }

    function ensureLocalFontFaceLoaded(fontId, family) {
      var key = localAliasKey(fontId, family);
      if (!key || fontState.loadedAliases[key] || fontState.loadingLocalFaces[key]) {
        return Promise.resolve();
      }
      if (
        !IS_TAURI ||
        typeof Bridge.terminalGetLocalFontBytes !== 'function' ||
        typeof window.FontFace !== 'function'
      ) {
        return Promise.resolve();
      }
      fontState.loadingLocalFaces[key] = true;
      return Bridge.terminalGetLocalFontBytes(fontId || '', family || null)
        .then(function (raw) {
          var buf = toArrayBuffer(raw);
          if (!buf || buf.byteLength === 0) return;
          var targetAlias = localFontAlias(fontId, family);
          var face = new window.FontFace(targetAlias, buf);
          return face.load().then(function (loadedFace) {
            if (document.fonts && typeof document.fonts.add === 'function') {
              document.fonts.add(loadedFace);
            }
            fontState.loadedAliases[key] = targetAlias;
            if (
              fontState.source === 'local' &&
              localAliasKey(fontState.fontId, fontState.family) === key
            ) {
              applyActiveFontFromState();
            }
            if (dom.fontBackdropEl && !dom.fontBackdropEl.hidden) {
              updateFontPreview();
            }
          });
        })
        .catch(function () {
          /* 本机系统字体名称 fallback 仍可用，静默降级 */
        })
        .then(function () {
          delete fontState.loadingLocalFaces[key];
        });
    }

    function persistFontPrefs() {
      writeCachedFontPrefs();
      if (!IS_TAURI || typeof Bridge.terminalSetFontPrefs !== 'function') {
        return Promise.resolve();
      }
      return Bridge.terminalSetFontPrefs({
        terminalFontSource: fontState.source,
        terminalFontFamily: fontState.family || '',
        terminalFontId: fontState.fontId || '',
        clearFont: fontState.source === 'default',
        terminalFontSize: clampFontSize(fontState.size)
      })
        .then(function (saved) {
          if (saved && typeof saved === 'object') {
            var src = String(saved.terminalFontSource || fontState.source);
            if (src === 'local' || src === 'remote' || src === 'default') {
              fontState.source = src;
            }
            fontState.family = saved.terminalFontFamily ? String(saved.terminalFontFamily) : '';
            fontState.fontId = saved.terminalFontId ? String(saved.terminalFontId) : '';
            fontState.size = clampFontSize(saved.terminalFontSize);
            writeCachedFontPrefs();
          }
          return saved;
        })
        .catch(function (err) {
          ctx.xterm.showToast('保存终端字体设置失败：' + errMessage(err, '写入配置失败'));
          throw err;
        });
    }

    function updateFontPreview() {
      if (!dom.fontPreviewEl) return;
      var sz = clampFontSize(fontState.draftSize);
      if (dom.fontSizeValEl) dom.fontSizeValEl.textContent = sz + ' px';
      dom.fontPreviewEl.style.setProperty('--tm-preview-font-size', sz + 'px');
      var cssFam = 'var(--font-mono)';
      if (fontState.draftSource === 'local' && (fontState.draftFamily || fontState.draftFontId)) {
        var locAlias = fontState.loadedAliases[localAliasKey(fontState.draftFontId, fontState.draftFamily)];
        var safeLoc = sanitizeFontFamilyCss(fontState.draftFamily);
        var parts = [];
        if (locAlias) parts.push("'" + locAlias + "'");
        if (safeLoc) parts.push("'" + safeLoc + "'");
        if (parts.length > 0) cssFam = parts.join(', ') + ', var(--font-mono)';
      } else if (fontState.draftSource === 'remote' && fontState.draftFontId) {
        var alias = fontState.loadedAliases[fontState.draftFontId];
        if (alias) cssFam = "'" + alias + "', var(--font-mono)";
        else if (fontState.draftFamily) {
          cssFam = "'" + sanitizeFontFamilyCss(fontState.draftFamily) + "', var(--font-mono)";
        }
      }
      dom.fontPreviewEl.style.setProperty('--tm-preview-font-family', cssFam);
    }

    function renderFontList() {
      if (!dom.fontListEl) return;
      while (dom.fontListEl.firstChild) dom.fontListEl.removeChild(dom.fontListEl.firstChild);

      var tab = fontState.modalTab;
      var loading = tab === 'local' ? fontState.localLoading : fontState.remoteLoading;
      var rawList = tab === 'local' ? fontState.localFonts : fontState.remoteFonts;

      if (loading) {
        var loadingEl = document.createElement('div');
        loadingEl.className = 'tm-font-empty';
        loadingEl.textContent = tab === 'local' ? '正在扫描本机字体…' : '正在向远端请求字体列表…';
        dom.fontListEl.appendChild(loadingEl);
        return;
      }

      if (tab === 'remote' && !ctx.events.isSessionReady()) {
        var discEl = document.createElement('div');
        discEl.className = 'tm-font-empty';
        discEl.textContent = '请先连接远端设备后再加载远程机器字体';
        dom.fontListEl.appendChild(discEl);
        return;
      }

      var items = Array.isArray(rawList) ? rawList : [];
      var hasExactDraftId = Boolean(
        fontState.draftFontId &&
          items.some(function (f) {
            return f && f.id === fontState.draftFontId;
          })
      );
      var q = dom.fontSearchEl ? dom.fontSearchEl.value.trim().toLowerCase() : '';
      var monoOnly = dom.fontMonoOnlyEl ? Boolean(dom.fontMonoOnlyEl.checked) : true;
      var filtered = items.filter(function (f) {
        if (!f || !f.family) return false;
        if (monoOnly && !f.monospace) return false;
        if (q && String(f.family).toLowerCase().indexOf(q) === -1) return false;
        return true;
      });

      if (!filtered.length) {
        var emptyEl = document.createElement('div');
        emptyEl.className = 'tm-font-empty';
        emptyEl.textContent = items.length ? '无匹配的字体（可取消“仅等宽字体”或清空搜索）' : '未找到可用字体';
        dom.fontListEl.appendChild(emptyEl);
        return;
      }

      filtered.forEach(function (item) {
        var btn = document.createElement('button');
        btn.type = 'button';
        btn.className = 'tm-font-item';
        btn.setAttribute('role', 'option');
        var selected =
          fontState.draftSource === tab &&
          ((hasExactDraftId && fontState.draftFontId === item.id) ||
            (!hasExactDraftId && fontState.draftFamily === item.family));
        btn.classList.toggle('is-selected', Boolean(selected));
        btn.setAttribute('aria-selected', selected ? 'true' : 'false');

        var nameSpan = document.createElement('span');
        nameSpan.textContent = item.family;
        btn.appendChild(nameSpan);

        var badge = document.createElement('span');
        badge.className = 'tm-font-item__badge';
        badge.textContent = item.monospace ? '等宽' : '比例';
        btn.appendChild(badge);

        btn.addEventListener('click', function () {
          fontState.draftSource = tab;
          fontState.draftFamily = String(item.family || '');
          fontState.draftFontId = String(item.id || '');
          renderFontList();
          updateFontPreview();
          setFontStatus('已选择：' + fontState.draftFamily);
          if (tab === 'local') {
            ensureLocalFontFaceLoaded(fontState.draftFontId, fontState.draftFamily);
          }
        });
        dom.fontListEl.appendChild(btn);
      });
    }

    function loadLocalFonts(forceRefresh) {
      if (fontState.localLoading) return;
      if (Array.isArray(fontState.localFonts) && !forceRefresh) {
        renderFontList();
        return;
      }
      if (!IS_TAURI || typeof Bridge.terminalListLocalFonts !== 'function') {
        fontState.localFonts = [
          { id: 'mock-local-sf', family: 'SF Mono', monospace: true, sizeBytes: 0 },
          { id: 'mock-local-menlo', family: 'Menlo', monospace: true, sizeBytes: 0 }
        ];
        renderFontList();
        return;
      }
      fontState.localLoading = true;
      renderFontList();
      Bridge.terminalListLocalFonts()
        .then(function (list) {
          fontState.localLoading = false;
          fontState.localFonts = Array.isArray(list) ? list : [];
          if (fontState.modalTab === 'local') renderFontList();
        })
        .catch(function (err) {
          fontState.localLoading = false;
          setFontStatus('加载本机字体失败：' + String(err || '未知错误'));
          if (fontState.modalTab === 'local') renderFontList();
        });
    }

    function loadRemoteFonts(forceRefresh) {
      if (fontState.remoteLoading) return;
      if (Array.isArray(fontState.remoteFonts) && !forceRefresh) {
        renderFontList();
        return;
      }
      if (!ctx.events.isSessionReady()) {
        renderFontList();
        return;
      }
      if (!IS_TAURI || typeof Bridge.terminalListRemoteFonts !== 'function') {
        fontState.remoteFonts = [
          { id: 'mock-remote-jb', family: 'JetBrains Mono', monospace: true, sizeBytes: 0 },
          { id: 'mock-remote-fira', family: 'Fira Code', monospace: true, sizeBytes: 0 }
        ];
        renderFontList();
        return;
      }
      fontState.remoteLoading = true;
      renderFontList();
      Bridge.terminalListRemoteFonts().catch(function (err) {
        fontState.remoteLoading = false;
        setFontStatus('请求远程字体列表失败：' + String(err || '未知错误'));
        if (fontState.modalTab === 'remote') renderFontList();
      });
    }

    function installAndUseRemoteFont(fontId, family, size, showSuccessToast, shouldPersist) {
      var doPersist = shouldPersist !== false;
      var alias = fontState.loadedAliases[fontId];
      if (alias) {
        fontState.source = 'remote';
        fontState.fontId = fontId;
        fontState.family = family || fontState.family;
        fontState.size = clampFontSize(size);
        applyActiveFontFromState();
        var finishCached = function () {
          if (showSuccessToast) ctx.xterm.showToast('已应用远程字体：' + (fontState.family || fontId));
        };
        if (doPersist) {
          return persistFontPrefs().then(finishCached);
        }
        finishCached();
        return Promise.resolve();
      }
      if (!IS_TAURI || typeof Bridge.terminalGetRemoteFontBytes !== 'function') {
        fontState.loadedAliases[fontId] = sanitizeFontFamilyCss(family) || 'monospace';
        fontState.source = 'remote';
        fontState.fontId = fontId;
        fontState.family = family || fontState.family;
        fontState.size = clampFontSize(size);
        applyActiveFontFromState();
        return Promise.resolve();
      }
      return Bridge.terminalGetRemoteFontBytes(fontId).then(function (raw) {
        var buf = toArrayBuffer(raw);
        if (!buf || buf.byteLength === 0) {
          throw new Error('远程字体数据为空');
        }
        var targetAlias = remoteFontAlias(fontId);
        var face = new window.FontFace(targetAlias, buf);
        return face.load().then(function (loadedFace) {
          if (document.fonts && typeof document.fonts.add === 'function') {
            document.fonts.add(loadedFace);
          }
          fontState.loadedAliases[fontId] = targetAlias;
          fontState.source = 'remote';
          fontState.fontId = fontId;
          fontState.family = family || loadedFace.family || fontState.family;
          fontState.size = clampFontSize(size);
          applyActiveFontFromState();
          var finishLoaded = function () {
            if (showSuccessToast) ctx.xterm.showToast('已加载并应用远程字体：' + fontState.family);
          };
          if (doPersist) {
            return persistFontPrefs().then(finishLoaded);
          }
          finishLoaded();
        });
      });
    }

    function fetchAndApplyRemoteFont(fontId, family, size, userInitiated) {
      if (!fontId) return;
      if (fontState.loadedAliases[fontId]) {
        installAndUseRemoteFont(fontId, family, size, userInitiated, true)
          .then(function () {
            if (userInitiated && dom.fontBackdropEl && !dom.fontBackdropEl.hidden) {
              closeFontModal();
            }
          })
          .catch(function () {
            if (userInitiated && dom.fontBackdropEl && !dom.fontBackdropEl.hidden) {
              closeFontModal();
            }
          });
        return;
      }
      if (!IS_TAURI || typeof Bridge.terminalFetchRemoteFont !== 'function') {
        installAndUseRemoteFont(fontId, family, size, userInitiated, true).then(function () {
          if (userInitiated && dom.fontBackdropEl && !dom.fontBackdropEl.hidden) {
            closeFontModal();
          }
        });
        return;
      }
      if (!ctx.events.isSessionReady()) {
        if (userInitiated) setFontStatus('远控会话未就绪，无法下载远程字体');
        return;
      }
      if (userInitiated) {
        setFontStatus('正在从远程机器下载字体…');
        if (dom.fontApplyBtn) dom.fontApplyBtn.disabled = true;
      }
      Bridge.terminalFetchRemoteFont(fontId)
        .then(function (reqId) {
          fontState.pendingFetch = {
            reqId: Number(reqId),
            fontId: fontId,
            family: family || '',
            size: size,
            userInitiated: Boolean(userInitiated)
          };
        })
        .catch(function (err) {
          if (!userInitiated) fontState.autoRestoredRemote = false;
          if (dom.fontApplyBtn) dom.fontApplyBtn.disabled = false;
          if (userInitiated) setFontStatus('下载远程字体失败：' + String(err || '未知错误'));
        });
    }

    function openFontModal() {
      if (!dom.fontBackdropEl) return;
      ctx.sessions.closeMoreMenu();
      fontState.draftSource = fontState.source;
      fontState.draftFamily = fontState.family;
      fontState.draftFontId = fontState.fontId;
      fontState.draftSize = fontState.size;
      fontState.modalTab = fontState.source === 'remote' ? 'remote' : 'local';
      if (dom.fontTabLocalEl) {
        var isLoc = fontState.modalTab === 'local';
        dom.fontTabLocalEl.classList.toggle('is-active', isLoc);
        dom.fontTabLocalEl.setAttribute('aria-selected', isLoc ? 'true' : 'false');
      }
      if (dom.fontTabRemoteEl) {
        var isRem = fontState.modalTab === 'remote';
        dom.fontTabRemoteEl.classList.toggle('is-active', isRem);
        dom.fontTabRemoteEl.setAttribute('aria-selected', isRem ? 'true' : 'false');
      }
      if (dom.fontSizeInputEl) dom.fontSizeInputEl.value = String(fontState.draftSize);
      if (dom.fontApplyBtn) dom.fontApplyBtn.disabled = false;
      setFontStatus('');
      updateFontPreview();
      dom.fontBackdropEl.hidden = false;
      if (fontState.modalTab === 'local') loadLocalFonts(false);
      else loadRemoteFonts(false);
    }

    function closeFontModal() {
      if (dom.fontBackdropEl) dom.fontBackdropEl.hidden = true;
      if (dom.fontApplyBtn) dom.fontApplyBtn.disabled = false;
      setFontStatus('');
      if (state.viewMode === 'terminal') ctx.sessions.focusTerminal();
    }

    if (dom.fontBtnEl) {
      dom.fontBtnEl.addEventListener('click', function () {
        openFontModal();
      });
    }
    [dom.fontTabLocalEl, dom.fontTabRemoteEl].forEach(function (tabBtn) {
      if (!tabBtn) return;
      tabBtn.addEventListener('click', function () {
        var nextTab = tabBtn.getAttribute('data-font-source') === 'remote' ? 'remote' : 'local';
        fontState.modalTab = nextTab;
        if (dom.fontTabLocalEl) {
          dom.fontTabLocalEl.classList.toggle('is-active', nextTab === 'local');
          dom.fontTabLocalEl.setAttribute('aria-selected', nextTab === 'local' ? 'true' : 'false');
        }
        if (dom.fontTabRemoteEl) {
          dom.fontTabRemoteEl.classList.toggle('is-active', nextTab === 'remote');
          dom.fontTabRemoteEl.setAttribute('aria-selected', nextTab === 'remote' ? 'true' : 'false');
        }
        setFontStatus('');
        if (nextTab === 'local') loadLocalFonts(false);
        else loadRemoteFonts(false);
      });
    });
    if (dom.fontSearchEl) {
      dom.fontSearchEl.addEventListener('input', function () {
        renderFontList();
      });
    }
    if (dom.fontMonoOnlyEl) {
      dom.fontMonoOnlyEl.addEventListener('change', function () {
        renderFontList();
      });
    }
    if (dom.fontRefreshBtn) {
      dom.fontRefreshBtn.addEventListener('click', function () {
        if (fontState.modalTab === 'local') loadLocalFonts(true);
        else loadRemoteFonts(true);
      });
    }
    if (dom.fontSizeInputEl) {
      dom.fontSizeInputEl.addEventListener('input', function () {
        fontState.draftSize = Math.max(10, Math.min(28, Math.round(Number(dom.fontSizeInputEl.value) || 13)));
        updateFontPreview();
      });
    }
    if (dom.fontResetBtn) {
      dom.fontResetBtn.addEventListener('click', function () {
        fontState.source = 'default';
        fontState.family = '';
        fontState.fontId = '';
        fontState.size = 13;
        fontState.draftSource = 'default';
        fontState.draftFamily = '';
        fontState.draftFontId = '';
        fontState.draftSize = 13;
        applyActiveFontFromState();
        closeFontModal();
        persistFontPrefs()
          .then(function () {
            ctx.xterm.showToast('已恢复默认终端字体');
          })
          .catch(function () {});
      });
    }
    if (dom.fontCancelBtn) {
      dom.fontCancelBtn.addEventListener('click', closeFontModal);
    }
    if (dom.fontBackdropEl) {
      dom.fontBackdropEl.addEventListener('click', function (e) {
        if (e.target === dom.fontBackdropEl) closeFontModal();
      });
      document.addEventListener('keydown', function (e) {
        if (e.key === 'Escape' && !dom.fontBackdropEl.hidden) {
          e.preventDefault();
          closeFontModal();
        }
      });
    }
    if (dom.fontApplyBtn) {
      dom.fontApplyBtn.addEventListener('click', function () {
        var nextSize = clampFontSize(fontState.draftSize);
        if (fontState.draftSource === 'local' && fontState.draftFamily) {
          fontState.source = 'local';
          fontState.family = fontState.draftFamily;
          fontState.fontId = fontState.draftFontId;
          fontState.size = nextSize;
          applyActiveFontFromState();
          ensureLocalFontFaceLoaded(fontState.fontId, fontState.family);
          closeFontModal();
          var appliedFamily = fontState.family;
          persistFontPrefs()
            .then(function () {
              ctx.xterm.showToast('已应用本机字体：' + appliedFamily);
            })
            .catch(function () {});
          return;
        }
        if (fontState.draftSource === 'remote' && fontState.draftFontId) {
          fetchAndApplyRemoteFont(
            fontState.draftFontId,
            fontState.draftFamily,
            nextSize,
            true
          );
          return;
        }
        fontState.size = nextSize;
        applyActiveFontFromState();
        closeFontModal();
        persistFontPrefs()
          .then(function () {
            ctx.xterm.showToast('已更新终端字号：' + nextSize + 'px');
          })
          .catch(function () {});
      });
    }

    function loadInitialAppFontPrefs() {
      if (!IS_TAURI || typeof Bridge.getAppPrefs !== 'function') return;
      Bridge.getAppPrefs()
        .then(function (prefs) {
          if (!prefs || typeof prefs !== 'object') return;
          var src = String(prefs.terminalFontSource || 'default');
          fontState.source =
            src === 'local' || src === 'remote' || src === 'default' ? src : 'default';
          fontState.family =
            fontState.source !== 'default' && prefs.terminalFontFamily
              ? String(prefs.terminalFontFamily)
              : '';
          fontState.fontId =
            fontState.source !== 'default' && prefs.terminalFontId
              ? String(prefs.terminalFontId)
              : '';
          var sz = Number(prefs.terminalFontSize);
          fontState.size = isFinite(sz) && sz >= 10 && sz <= 28 ? Math.round(sz) : 13;
          writeCachedFontPrefs();
          applyActiveFontFromState();
          if (fontState.source === 'local' && (fontState.fontId || fontState.family)) {
            ensureLocalFontFaceLoaded(fontState.fontId, fontState.family);
          } else if (fontState.source === 'remote' && fontState.fontId) {
            if (!fontState.loadedAliases[fontState.fontId]) {
              installAndUseRemoteFont(
                fontState.fontId,
                fontState.family,
                fontState.size,
                false,
                false
              ).catch(function () {
                ctx.events.maybeAutoRestoreRemoteFont();
              });
            }
          }
        })
        .catch(function () {});
    }

    ctx.fonts = {
      clampFontSize: clampFontSize,
      resolveActiveFontFamilyCss: resolveActiveFontFamilyCss,
      applyActiveFontFromState: applyActiveFontFromState,
      installAndUseRemoteFont: installAndUseRemoteFont,
      fetchAndApplyRemoteFont: fetchAndApplyRemoteFont,
      renderFontList: renderFontList,
      closeFontModal: closeFontModal,
      setFontStatus: setFontStatus,
      loadInitialAppFontPrefs: loadInitialAppFontPrefs
    };
  }

  ns.initFonts = initFonts;
})();
