/* portmap.js —— W4 端口映射 / §6 W4 + §6.0 mock + §7.1 校验 + §7.2 空态 + §7.4 浮层 + Tauri 真实端口映射
 *
 * 浏览器预览（!IS_TAURI）：
 *   mock 数据逐字取自 docs/reference/design/08-ui-design.md §6.0，行为 100% 保持。
 * Tauri 真窗口（IS_TAURI）：
 *   先订阅 portmap://update 再调用 portmap_list；支持添加、启停切换、删除与状态/流量提示。
 * 安全纪律：全部动态文本与属性通过纯 DOM API（textContent / setAttribute）写入，零 innerHTML。
 */

(function () {
  'use strict';

  var Validate = window.RCValidate;
  var Bridge = window.RCBridge;
  var IS_TAURI = Boolean(Bridge && Bridge.isTauri);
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
        } else if (k === 'checked') {
          node.checked = Boolean(v);
        } else if (k === 'disabled') {
          node.disabled = Boolean(v);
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

  function formatBytes(bytes) {
    var n = Number(bytes);
    if (!isFinite(n) || n < 0) return '0 B';
    if (n < 1024) return Math.round(n) + ' B';
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' KB';
    if (n < 1024 * 1024 * 1024) return (n / (1024 * 1024)).toFixed(2) + ' MB';
    return (n / (1024 * 1024 * 1024)).toFixed(2) + ' GB';
  }

  function errMessage(err) {
    if (!err) return '操作失败';
    if (typeof err === 'string') return err;
    if (err.message) return String(err.message);
    return String(err);
  }

  /* ── §6.0 mock 映射 3 行（仅 !IS_TAURI 使用） ────────────── */

  var MOCK_MAPPINGS = [
    { name: 'deepseek harness', localPort: '3080', targetAddr: '127.0.0.1', targetPort: '3080', status: 'ok', enabled: true },
    { name: 'ssh-tunnel', localPort: '2222', targetAddr: '10.0.0.8', targetPort: '22', status: 'fail', enabled: true },
    { name: 'jupyter-lab', localPort: '8888', targetAddr: '127.0.0.1', targetPort: '8888', status: 'pending', enabled: true }
  ];

  var mappings = IS_TAURI ? [] : MOCK_MAPPINGS.map(function (r) {
    return {
      name: r.name,
      localPort: r.localPort,
      targetAddr: r.targetAddr,
      targetPort: r.targetPort,
      status: r.status,
      enabled: r.enabled
    };
  });

  var sortAsc = null; /* null = 原始顺序；true/false = 名称升/降序 */
  var pendingDeleteRule = null;
  var sessionOnline = !IS_TAURI;
  var sessionWatchOnly = false;
  var sessionPhase = IS_TAURI ? 'offline' : 'online'; /* offline | connecting | reconnecting | online */
  var reconnectAttempt = 0;
  var reconnectMax = 8;
  var lastEndedReason = '';
  var triggerReconnectFn = null;
  var openAddBtn = document.getElementById('open-add');

  var ICON_SPECS = {
    ellipsis: { size: 16, shapes: [['circle', { cx: '12', cy: '12', r: '1' }], ['circle', { cx: '19', cy: '12', r: '1' }], ['circle', { cx: '5', cy: '12', r: '1' }]] },
    check: { size: 14, shapes: [['path', { d: 'M20 6 9 17l-5-5' }]] },
    x: { size: 14, shapes: [['path', { d: 'M18 6 6 18' }], ['path', { d: 'm6 6 12 12' }]] },
    clock: { size: 14, shapes: [['circle', { cx: '12', cy: '12', r: '10' }], ['polyline', { points: '12 6 12 12 16 14' }]] },
    pause: { size: 14, shapes: [['rect', { x: '6', y: '4', width: '4', height: '16', rx: '1' }], ['rect', { x: '14', y: '4', width: '4', height: '16', rx: '1' }]] }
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

  var toastEl = document.getElementById('toast');
  var toastTimer = 0;

  function toast(message) {
    if (!toastEl) return;
    toastEl.textContent = String(message == null ? '' : message);
    toastEl.classList.add('is-visible');
    window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(function () {
      toastEl.classList.remove('is-visible');
    }, 1800);
  }

  /* ── 数据归一 ───────────────────────────────────────────── */

  function normalizeRule(rule) {
    return {
      id: rule.id != null ? Number(rule.id) : null,
      name: String(rule.name || ''),
      localPort: String(rule.localPort != null ? rule.localPort : ''),
      targetAddr: String(rule.targetAddr || ''),
      targetPort: String(rule.targetPort != null ? rule.targetPort : ''),
      enabled: rule.enabled !== false,
      status: String(rule.status || 'pending'),
      activeConns: Number(rule.activeConns || 0),
      bytesTx: Number(rule.bytesTx || 0),
      bytesRx: Number(rule.bytesRx || 0),
      error: rule.error ? String(rule.error) : ''
    };
  }

  function findRuleById(id) {
    for (var i = 0; i < mappings.length; i += 1) {
      if (mappings[i].id === id) {
        return mappings[i];
      }
    }
    return null;
  }

  function hasDuplicateLocalPort(portVal) {
    var target = String(portVal == null ? '' : portVal).trim();
    if (!target) return false;
    return mappings.some(function (row) {
      return String(row.localPort == null ? '' : row.localPort).trim() === target;
    });
  }

  function applyRulesList(rules) {
    if (!Array.isArray(rules)) return;
    mappings = rules.map(normalizeRule);
    if (
      pendingDeleteRule &&
      pendingDeleteRule.id != null &&
      !findRuleById(pendingDeleteRule.id)
    ) {
      closeDeleteModal();
    }
    render();
  }

  function upsertRule(rule) {
    var norm = normalizeRule(rule);
    var idx = -1;
    for (var i = 0; i < mappings.length; i += 1) {
      if (mappings[i].id === norm.id) {
        idx = i;
        break;
      }
    }
    if (idx >= 0) {
      mappings[idx] = norm;
    } else {
      mappings.push(norm);
    }
    render();
  }

  /* ── 列表渲染 ───────────────────────────────────────────── */

  function statusTooltip(row) {
    if (row.error) {
      return row.error;
    }
    if (IS_TAURI) {
      return (
        '活跃连接 ' +
        row.activeConns +
        ' · 发送 ' +
        formatBytes(row.bytesTx) +
        ' · 接收 ' +
        formatBytes(row.bytesRx)
      );
    }
    return '';
  }

  function statusNode(row) {
    var tip = statusTooltip(row);
    var statusMod = 'pending';
    var iconName = 'clock';
    var label = '连接中';
    if (!row.enabled) {
      statusMod = 'paused';
      iconName = 'pause';
      label = '已暂停';
    } else if (row.status === 'ok') {
      statusMod = 'ok';
      iconName = 'check';
      label = IS_TAURI ? '正常' : '成功';
    } else if (row.status === 'fail') {
      statusMod = 'fail';
      iconName = 'x';
      label = '失败';
    }

    var badgeAttrs = {
      className: 'pm-row__status pm-row__status--' + statusMod,
      title: tip || null
    };
    if (!IS_TAURI) {
      badgeAttrs.role = 'cell';
    }
    var badgeEl = dom('span', badgeAttrs, [svgIcon(iconName), dom('span', { textContent: label })]);
    if (!IS_TAURI) {
      return badgeEl;
    }

    var metricsText =
      row.activeConns +
      ' 连接 · ↑ ' +
      formatBytes(row.bytesTx) +
      ' / ↓ ' +
      formatBytes(row.bytesRx);
    var children = [
      badgeEl,
      dom('span', { className: 'pm-row__metrics', title: metricsText, textContent: metricsText })
    ];
    if (row.error) {
      children.push(dom('span', { className: 'pm-row__err', title: row.error, textContent: row.error }));
    }
    return dom('div', { className: 'pm-row__status-wrap', role: 'cell' }, children);
  }

  function orderedIndices() {
    var indices = mappings.map(function (_, index) {
      return index;
    });
    if (sortAsc === null) {
      return indices;
    }
    indices.sort(function (a, b) {
      var result = mappings[a].name.localeCompare(mappings[b].name, 'zh-Hans-CN');
      return sortAsc ? result : -result;
    });
    return indices;
  }

  function render() {
    var body = document.getElementById('map-body');
    var sortEl = document.getElementById('sort-name');
    sortEl.classList.toggle('is-asc', sortAsc === true);
    sortEl.classList.toggle('is-desc', sortAsc === false);

    clearChildren(body);
    if (!mappings.length) {
      if (IS_TAURI && sessionPhase === 'connecting') {
        body.appendChild(dom('div', { className: 'pm-empty', textContent: '正在建立安全连接…' }));
        return;
      }
      if (IS_TAURI && sessionPhase === 'reconnecting') {
        body.appendChild(
          dom('div', { className: 'pm-empty', style: 'flex-direction:column;gap:10px;' }, [
            dom('span', { textContent: '连接中断，正在自动重连 (' + (reconnectAttempt || 1) + '/' + (reconnectMax || 8) + ')…' }),
            dom('button', { type: 'button', className: 'btn btn--primary', 'data-reconnect-now': true, textContent: '立即重试' })
          ])
        );
        return;
      }
      if (IS_TAURI && !sessionOnline && !sessionWatchOnly) {
        body.appendChild(
          dom('div', { className: 'pm-empty', style: 'flex-direction:column;gap:10px;' }, [
            dom('span', { textContent: lastEndedReason || '远控会话未连接' }),
            dom('button', { type: 'button', className: 'btn btn--primary', 'data-reconnect-now': true, textContent: '重新连接' })
          ])
        );
        return;
      }
      body.appendChild(dom('div', { className: 'pm-empty', textContent: '暂无映射，点击右上角添加' }));
      return;
    }

    var frag = document.createDocumentFragment();
    orderedIndices().forEach(function (index) {
      var row = mappings[index];
      var moreTitle = IS_TAURI ? '删除映射' : '更多';
      var moreAria = IS_TAURI ? '删除映射 ' + row.name : '更多操作';
      var ruleId = IS_TAURI && row.id != null ? String(row.id) : null;
      var rowEl = dom(
        'div',
        {
          className: 'pm-row' + (row.enabled ? '' : ' is-off'),
          role: 'row',
          'data-index': String(index),
          'data-rule-id': ruleId
        },
        [
          dom('span', { className: 'pm-row__name', role: 'cell', title: row.name, textContent: row.name }),
          dom('span', { className: 'pm-row__port', role: 'cell', textContent: row.localPort }),
          dom('span', { className: 'pm-row__addr', role: 'cell', title: row.targetAddr, textContent: row.targetAddr }),
          dom('span', { className: 'pm-row__port', role: 'cell', textContent: row.targetPort }),
          statusNode(row),
          dom('span', { className: 'pm-row__op', role: 'cell' }, [
            dom('input', {
              type: 'checkbox',
              className: 'switch',
              'data-toggle': String(index),
              'data-rule-id': ruleId,
              'aria-label': '启用 ' + row.name,
              checked: Boolean(row.enabled)
            }),
            dom(
              'button',
              {
                type: 'button',
                className: 'btn btn--ghost',
                'data-more': String(index),
                'data-rule-id': ruleId,
                'aria-label': moreAria,
                title: moreTitle
              },
              svgIcon('ellipsis')
            )
          ])
        ]
      );
      frag.appendChild(rowEl);
    });
    body.appendChild(frag);
  }

  /* ── 添加 Modal ─────────────────────────────────────────── */

  var modal = document.getElementById('add-modal');
  var form = document.getElementById('add-form');
  var saveBtn = document.getElementById('save-add');

  var deleteModal = document.getElementById('delete-modal');
  var deleteDescEl = document.getElementById('delete-modal-desc');
  var cancelDeleteBtn = document.getElementById('cancel-delete');
  var confirmDeleteBtn = document.getElementById('confirm-delete');

  var FIELDS = [
    { key: 'name', input: 'f-name', error: 'e-name' },
    { key: 'localPort', input: 'f-local-port', error: 'e-local-port' },
    { key: 'targetAddr', input: 'f-target-addr', error: 'e-target-addr' },
    { key: 'targetPort', input: 'f-target-port', error: 'e-target-port' }
  ];

  var attempted = false;
  var touched = { name: false, localPort: false, targetAddr: false, targetPort: false };
  var submitting = false;

  function readForm() {
    return {
      name: document.getElementById('f-name').value,
      localPort: document.getElementById('f-local-port').value,
      targetAddr: document.getElementById('f-target-addr').value,
      targetPort: document.getElementById('f-target-port').value
    };
  }

  function paint(errors) {
    var valid = true;
    var anyTouched = FIELDS.some(function (field) {
      return touched[field.key];
    });
    FIELDS.forEach(function (field) {
      var input = document.getElementById(field.input);
      var error = document.getElementById(field.error);
      var message = errors[field.key];
      if (message) {
        valid = false;
      }
      var show = Boolean(message) && (touched[field.key] || anyTouched || attempted);
      input.classList.toggle('is-invalid', show);
      input.setAttribute('aria-invalid', show ? 'true' : 'false');
      error.textContent = show ? message : '';
      error.classList.toggle('is-shown', show);
    });
    saveBtn.disabled = !valid || submitting;
    return valid;
  }

  function withDuplicatePortCheck(values, errors, valid) {
    var nextErrors = {
      name: errors && errors.name ? errors.name : '',
      localPort: errors && errors.localPort ? errors.localPort : '',
      targetAddr: errors && errors.targetAddr ? errors.targetAddr : '',
      targetPort: errors && errors.targetPort ? errors.targetPort : ''
    };
    var nextValid = Boolean(valid);
    if (!nextErrors.localPort && hasDuplicateLocalPort(values.localPort)) {
      nextErrors.localPort = '该本地端口已存在映射';
      nextValid = false;
    }
    return { errors: nextErrors, valid: nextValid };
  }

  function validateLive() {
    var values = readForm();
    var base = Validate.validateMapForm(values);
    var checked = withDuplicatePortCheck(values, base.errors, base.valid);
    paint(checked.errors);
  }

  function openModal() {
    if (IS_TAURI && (!sessionOnline || sessionWatchOnly)) {
      toast(sessionWatchOnly ? '观看模式不可管理端口映射' : '远控会话未就绪，请先连接设备');
      return;
    }
    attempted = false;
    submitting = false;
    touched = { name: false, localPort: false, targetAddr: false, targetPort: false };
    form.reset();
    validateLive();
    modal.classList.add('is-open');
    modal.setAttribute('aria-hidden', 'false');
    document.getElementById('f-name').focus();
  }

  function closeModal() {
    submitting = false;
    modal.classList.remove('is-open');
    modal.setAttribute('aria-hidden', 'true');
  }

  function openDeleteModal(rule) {
    if (!deleteModal || !rule) return;
    pendingDeleteRule = rule;
    if (confirmDeleteBtn) confirmDeleteBtn.disabled = false;
    if (deleteDescEl) {
      deleteDescEl.textContent =
        '确定删除映射「' +
        rule.name +
        '」（本地 ' +
        rule.localPort +
        ' → ' +
        rule.targetAddr +
        ':' +
        rule.targetPort +
        '）吗？';
    }
    deleteModal.classList.add('is-open');
    deleteModal.setAttribute('aria-hidden', 'false');
    if (confirmDeleteBtn) confirmDeleteBtn.focus();
  }

  function closeDeleteModal() {
    pendingDeleteRule = null;
    if (confirmDeleteBtn) confirmDeleteBtn.disabled = false;
    if (!deleteModal) return;
    deleteModal.classList.remove('is-open');
    deleteModal.setAttribute('aria-hidden', 'true');
  }

  /* ── 事件接线 ───────────────────────────────────────────── */

  if (openAddBtn) {
    openAddBtn.addEventListener('click', openModal);
  }
  document.getElementById('cancel-add').addEventListener('click', closeModal);

  if (cancelDeleteBtn) {
    cancelDeleteBtn.addEventListener('click', closeDeleteModal);
  }

  if (confirmDeleteBtn) {
    confirmDeleteBtn.addEventListener('click', function () {
      var rule = pendingDeleteRule;
      if (!rule || rule.id == null) {
        closeDeleteModal();
        return;
      }
      confirmDeleteBtn.disabled = true;
      Bridge.portmapDelete(rule.id).then(
        function () {
          confirmDeleteBtn.disabled = false;
          mappings = mappings.filter(function (item) {
            return item.id !== rule.id;
          });
          render();
          closeDeleteModal();
          toast('已删除映射');
        },
        function (err) {
          confirmDeleteBtn.disabled = false;
          closeDeleteModal();
          toast('删除失败：' + errMessage(err));
        }
      );
    });
  }

  FIELDS.forEach(function (field) {
    var el = document.getElementById(field.input);
    el.addEventListener('input', function () {
      touched[field.key] = true;
      validateLive();
    });
    el.addEventListener('blur', function () {
      touched[field.key] = true;
      validateLive();
    });
  });

  form.addEventListener('submit', function (event) {
    event.preventDefault();
    if (submitting) return;
    attempted = true;
    var values = readForm();

    function commitIfValid(errors, valid) {
      var checked = withDuplicatePortCheck(values, errors, valid);
      paint(checked.errors);
      if (!checked.valid) {
        return;
      }
      var cleanName = values.name.trim();
      var cleanLocalPort = Number(values.localPort);
      var cleanTargetAddr = values.targetAddr.trim();
      var cleanTargetPort = Number(values.targetPort);

      if (IS_TAURI) {
        submitting = true;
        saveBtn.disabled = true;
        Bridge.portmapAdd(cleanName, cleanLocalPort, cleanTargetAddr, cleanTargetPort).then(
          function (created) {
            submitting = false;
            if (created) {
              upsertRule(created);
            }
            closeModal();
            if (created && created.status === 'fail') {
              toast(created.error || '本地端口绑定失败');
            } else {
              toast('已添加映射');
            }
          },
          function (err) {
            submitting = false;
            saveBtn.disabled = false;
            toast('添加失败：' + errMessage(err));
          }
        );
        return;
      }

      mappings.push({
        name: cleanName,
        localPort: String(cleanLocalPort),
        targetAddr: cleanTargetAddr,
        targetPort: String(cleanTargetPort),
        status: 'pending',
        enabled: true
      });
      render();
      closeModal();
    }

    if (IS_TAURI) {
      Bridge.validateMapForm(values).then(
        function (res) {
          commitIfValid(
            {
              name: res.name || '',
              localPort: res.localPort || '',
              targetAddr: res.targetAddr || '',
              targetPort: res.targetPort || ''
            },
            Boolean(res.valid)
          );
        },
        function () {
          var fallback = Validate.validateMapForm(values);
          commitIfValid(fallback.errors, fallback.valid);
        }
      );
      return;
    }

    var result = Validate.validateMapForm(values);
    commitIfValid(result.errors, result.valid);
  });

  document.getElementById('map-body').addEventListener('click', function (event) {
    var reconnectEl = event.target.closest('[data-reconnect-now]');
    if (reconnectEl) {
      if (typeof triggerReconnectFn === 'function') {
        triggerReconnectFn();
      }
      return;
    }
    var more = event.target.closest('[data-more]');
    if (!more) return;
    if (!IS_TAURI) {
      toast('功能开发中');
      return;
    }
    if (!sessionOnline || sessionWatchOnly) {
      toast(sessionWatchOnly ? '观看模式不可管理端口映射' : '远控会话未就绪');
      return;
    }
    var ruleIdAttr = more.getAttribute('data-rule-id');
    var rule =
      ruleIdAttr != null && isFinite(Number(ruleIdAttr))
        ? findRuleById(Number(ruleIdAttr))
        : mappings[Number(more.getAttribute('data-more'))];
    if (rule) {
      openDeleteModal(rule);
    }
  });

  document.getElementById('map-body').addEventListener('change', function (event) {
    var toggle = event.target.closest('[data-toggle]');
    if (!toggle) return;

    var nextEnabled = Boolean(toggle.checked);

    if (IS_TAURI) {
      if (!sessionOnline || sessionWatchOnly) {
        toggle.checked = !nextEnabled;
        toast(sessionWatchOnly ? '观看模式不可管理端口映射' : '远控会话未就绪');
        return;
      }
      var ruleIdAttr = toggle.getAttribute('data-rule-id');
      var ruleId = ruleIdAttr != null ? Number(ruleIdAttr) : NaN;
      var currentRule = isFinite(ruleId) ? findRuleById(ruleId) : null;
      if (!currentRule) return;

      currentRule.enabled = nextEnabled;
      render();
      Bridge.portmapToggle(ruleId, nextEnabled).then(
        function (updated) {
          if (updated) {
            upsertRule(updated);
          }
        },
        function (err) {
          var latest = findRuleById(ruleId);
          if (latest) {
            latest.enabled = !nextEnabled;
          }
          render();
          toast('切换失败：' + errMessage(err));
        }
      );
      return;
    }

    var index = Number(toggle.getAttribute('data-toggle'));
    var rule = mappings[index];
    if (!rule) return;
    var rowEl = toggle.closest('.pm-row');
    rule.enabled = nextEnabled;
    if (rowEl) {
      rowEl.classList.toggle('is-off', !nextEnabled);
    }
  });

  /* 名称列可排序（§6 W4「名称，可排序」） */
  var sortEl = document.getElementById('sort-name');
  function toggleSort() {
    sortAsc = sortAsc === null ? true : sortAsc ? false : null;
    render();
  }
  sortEl.addEventListener('click', toggleSort);
  sortEl.addEventListener('keydown', function (event) {
    if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault();
      toggleSort();
    }
  });

  /* Esc 关闭当前浮层（§7.3） */
  document.addEventListener('keydown', function (event) {
    if (event.key !== 'Escape') return;
    if (deleteModal && deleteModal.classList.contains('is-open')) {
      event.preventDefault();
      closeDeleteModal();
      return;
    }
    if (modal.classList.contains('is-open')) {
      event.preventDefault();
      closeModal();
    }
  });

  /* 初始渲染与 Tauri 真实数据同步 */
  render();
  validateLive();

  if (IS_TAURI) {
    var headerEl = document.querySelector('.pm-header');
    var headerNameEl = document.getElementById('pm-device-name');
    var headerDotEl = document.getElementById('pm-status-dot');
    var headerStateEl = document.getElementById('pm-status-text');
    var headerReconnectBtn = null;
    if (headerEl) {
      headerReconnectBtn = document.createElement('button');
      headerReconnectBtn.type = 'button';
      headerReconnectBtn.className = 'btn btn--secondary';
      headerReconnectBtn.style.marginLeft = 'auto';
      headerReconnectBtn.style.height = '28px';
      headerReconnectBtn.style.padding = '0 12px';
      headerReconnectBtn.style.fontSize = 'var(--size-secondary)';
      headerReconnectBtn.hidden = true;
      headerReconnectBtn.textContent = '重新连接';
      headerReconnectBtn.addEventListener('click', function () {
        if (typeof triggerReconnectFn === 'function') {
          triggerReconnectFn();
        }
      });
      headerEl.appendChild(headerReconnectBtn);
    }
    var deviceParam = new URLSearchParams(window.location.search).get('device') || '';
    var currentDeviceName = '';

    triggerReconnectFn = function () {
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
      lastEndedReason = '';
      updateHeaderStatus('connecting', currentDeviceName, false);
      toast('正在重新连接…');
      fn().catch(function (err) {
        var msg = errMessage(err);
        lastEndedReason = msg;
        updateHeaderStatus('offline', '', false);
        toast(msg);
      });
    };

    function syncToolbarAvailability() {
      var blocked = !sessionOnline || sessionWatchOnly;
      if (openAddBtn) {
        openAddBtn.disabled = blocked;
        openAddBtn.title = sessionWatchOnly
          ? '观看模式（只读）不可添加映射'
          : !sessionOnline
          ? '请先连接远控设备'
          : '添加端口映射';
      }
      if (blocked) {
        if (modal && modal.classList.contains('is-open')) {
          closeModal();
        }
        if (deleteModal && deleteModal.classList.contains('is-open')) {
          closeDeleteModal();
        }
      }
    }

    function updateHeaderStatus(state, nameOverride, watchOnlyFlag) {
      var isOnline = state === 'online';
      var isConnecting = state === 'connecting';
      var isReconnecting = state === 'reconnecting';
      var isWatchOnly = Boolean(isOnline && watchOnlyFlag);
      var wasReady = sessionOnline && !sessionWatchOnly;

      sessionPhase = state || 'offline';
      sessionOnline = isOnline;
      sessionWatchOnly = isWatchOnly;
      if (state === 'offline') {
        currentDeviceName = '';
      } else if (nameOverride) {
        currentDeviceName = String(nameOverride);
      }
      syncToolbarAvailability();

      if (headerNameEl) {
        headerNameEl.textContent =
          currentDeviceName ||
          deviceParam ||
          (isOnline || isConnecting || isReconnecting ? '远程设备' : '未连接设备');
      }
      var titleDev = currentDeviceName || deviceParam || '';
      document.title =
        titleDev && (isOnline || isConnecting || isReconnecting)
          ? '端口映射 · ' + titleDev + ' — RabbitControl'
          : '端口映射 — RabbitControl';
      if (headerDotEl) {
        headerDotEl.classList.toggle('status-dot--online', isOnline);
        headerDotEl.classList.toggle('dot--offline', !isOnline);
      }
      if (headerStateEl) {
        headerStateEl.textContent = isWatchOnly
          ? '观看模式（只读）'
          : isOnline
          ? '已连接'
          : isReconnecting
          ? '连接中断，正在自动重连 (' + (reconnectAttempt || 1) + '/' + (reconnectMax || 8) + ')…'
          : isConnecting
          ? '正在建立安全连接…'
          : '未连接';
      }
      if (headerReconnectBtn) {
        if (isReconnecting) {
          headerReconnectBtn.textContent = '立即重试';
          headerReconnectBtn.hidden = false;
        } else if (!isOnline && !isConnecting && !isWatchOnly) {
          headerReconnectBtn.textContent = '重新连接';
          headerReconnectBtn.hidden = false;
        } else {
          headerReconnectBtn.hidden = true;
        }
      }

      var nowReady = sessionOnline && !sessionWatchOnly;
      if (!wasReady && nowReady) {
        fetchPortmapList(true);
      } else if (!isOnline && !isConnecting && !isReconnecting && mappings.length) {
        mappings = [];
        render();
      } else if (!mappings.length) {
        render();
      }
    }

    function applyActiveSessionInfo(info) {
      if (!info || !info.active) {
        updateHeaderStatus('offline', '', false);
        return;
      }
      var name = info.deviceName || info.target || '';
      var phase = info.phase ? String(info.phase) : '';
      if (phase === 'reconnecting') {
        updateHeaderStatus('reconnecting', name, false);
      } else if (info.connected) {
        lastEndedReason = '';
        updateHeaderStatus('online', name, Boolean(info.watchOnly));
      } else {
        updateHeaderStatus('connecting', name, false);
      }
    }

    function handleSessionUpdate(upd) {
      if (!upd || !upd.kind) {
        return;
      }
      var data = upd.data || {};
      var devName = data.device_name || data.device || '';
      if (upd.kind === 'negotiated') {
        lastEndedReason = '';
        var nextWatch = typeof data.watch_only === 'boolean' ? data.watch_only : sessionWatchOnly;
        updateHeaderStatus('online', devName, nextWatch);
      } else if (upd.kind === 'hud') {
        lastEndedReason = '';
        updateHeaderStatus('online', devName, sessionWatchOnly);
      } else if (upd.kind === 'connecting') {
        lastEndedReason = '';
        updateHeaderStatus('connecting', devName, false);
      } else if (upd.kind === 'reconnecting') {
        reconnectAttempt = Number(data.attempt) || 1;
        reconnectMax = Number(data.max_attempts || data.maxAttempts) || 8;
        updateHeaderStatus('reconnecting', devName, false);
      } else if (upd.kind === 'ended') {
        lastEndedReason = data.reason ? String(data.reason) : '远控会话已断开';
        updateHeaderStatus('offline', '', false);
      }
    }

    var portmapListInFlight = false;

    function fetchPortmapList(showErrToast) {
      if (portmapListInFlight || typeof Bridge.portmapList !== 'function') {
        return;
      }
      portmapListInFlight = true;
      Bridge.portmapList()
        .then(function (rules) {
          portmapListInFlight = false;
          applyRulesList(rules);
        })
        .catch(function (err) {
          portmapListInFlight = false;
          if (showErrToast) {
            toast(errMessage(err));
          }
        });
    }

    function handlePortmapConflict(ev) {
      if (!ev || typeof ev !== 'object') return;
      var portNum = Number(ev.localPort || ev.local_port || 0);
      var ruleName = ev.name ? String(ev.name) : '';
      var label = ruleName
        ? '「' + ruleName + '」' + (portNum > 0 ? '（本地端口 ' + portNum + '）' : '')
        : portNum > 0
          ? '本地端口 ' + portNum
          : '部分规则';
      toast('端口映射' + label + '与其他会话端口冲突，已自动暂停');
      if (sessionOnline && !sessionWatchOnly && !portmapListInFlight) {
        var alreadyPaused =
          portNum > 0 &&
          mappings.some(function (m) {
            return (
              m &&
              Number(m.localPort) === portNum &&
              !m.enabled &&
              (!ruleName || m.name === ruleName)
            );
          });
        if (!alreadyPaused) {
          fetchPortmapList(false);
        }
      }
    }

    /* Tauri 真窗口默认先置为未连接，避免静态写死的 mock 设备名/在线态误导 */
    updateHeaderStatus('offline', '', false);

    /* 等待异步监听注册完成后再拉取初始活动会话与端口映射快照 */
    Promise.all([
      Promise.resolve(Bridge.onPortmapUpdate(applyRulesList)).catch(function () {}),
      Promise.resolve(
        typeof Bridge.onPortmapConflict === 'function'
          ? Bridge.onPortmapConflict(handlePortmapConflict)
          : null
      ).catch(function () {}),
      Promise.resolve(
        typeof Bridge.onActiveSessionState === 'function'
          ? Bridge.onActiveSessionState(applyActiveSessionInfo)
          : null
      ).catch(function () {}),
      Promise.resolve(
        typeof Bridge.onSessionUpdate === 'function'
          ? Bridge.onSessionUpdate(handleSessionUpdate)
          : null
      ).catch(function () {})
    ]).then(function () {
      if (typeof Bridge.getActiveSessionInfo === 'function') {
        Bridge.getActiveSessionInfo()
          .then(function (info) {
            applyActiveSessionInfo(info);
          })
          .catch(function () {
            if (typeof Bridge.sessionSnapshot === 'function') {
              Bridge.sessionSnapshot().then(handleSessionUpdate).catch(function () {});
            }
          });
      } else {
        Bridge.portmapList()
          .then(applyRulesList)
          .catch(function (err) {
            toast(errMessage(err));
          });
        if (typeof Bridge.sessionSnapshot === 'function') {
          Bridge.sessionSnapshot()
            .then(handleSessionUpdate)
            .catch(function () {});
        }
      }
    });
  }
})();
