/* app-p3-devices.js —— P3 全部设备页、设备信息/重命名/移除弹窗与右键上下文菜单 */
(() => {
  "use strict";

  var ns = (globalThis.__rcApp = globalThis.__rcApp || {});

  /* ── 设备上下文菜单 / 信息 / 重命名 / 移除弹窗 ───────────────── */
  function closeDeviceContextMenu(ctx) {
    var activeCtxMenu = ctx.runtime.activeCtxMenu;
    if (activeCtxMenu && activeCtxMenu.parentNode) {
      activeCtxMenu.parentNode.removeChild(activeCtxMenu);
    }
    ctx.runtime.activeCtxMenu = null;
  }

  function formatDeviceField(value) {
    var s = value == null ? "" : String(value).trim();
    return s ? s : "—";
  }

  function formatDeviceMemoryMb(mb) {
    var n = Number(mb);
    if (!Number.isFinite(n) || n <= 0) return "—";
    return String(Math.floor(n)) + " MB";
  }

  function openDeviceInfoModal(ctx, device) {
    if (!device) return;
    var wrap = ns.el("div", "rc-device-info");

    var topCard = ns.el("div", "rc-device-info__card");
    var nameRow = ns.el("div", "rc-device-info__row");
    nameRow.appendChild(ns.el("span", "rc-device-info__label", "名称"));
    var nameVal = ns.el("span", "rc-device-info__val", formatDeviceField(device.name));
    if (device.name) nameVal.title = device.name;
    nameRow.appendChild(nameVal);
    topCard.appendChild(nameRow);

    var renameRow = ns.el("div", "rc-device-info__rename-row");
    var renameBtn = ns.el("button", "rc-device-info__rename-btn", "重命名");
    renameBtn.type = "button";
    renameBtn.addEventListener("click", function () {
      openRenameDeviceModal(ctx, device);
    });
    renameRow.appendChild(renameBtn);
    topCard.appendChild(renameRow);
    wrap.appendChild(topCard);

    var specsCard = ns.el("div", "rc-device-info__card rc-device-info__card--specs");
    var specs = [
      ["处理器", formatDeviceField(device.cpuModel), false],
      ["网卡", formatDeviceField(device.macAddress), true],
      ["总内存", formatDeviceMemoryMb(device.totalMemoryMb), false],
      ["系统版本", formatDeviceField(device.osVersion), false],
      ["显卡", formatDeviceField(device.gpuModel), false]
    ];
    specs.forEach(function (pair) {
      var r = ns.el("div", "rc-device-info__row");
      r.appendChild(ns.el("span", "rc-device-info__label", pair[0]));
      var valCls = pair[2]
        ? "rc-device-info__val rc-device-info__val--mono"
        : "rc-device-info__val";
      var valEl = ns.el("span", valCls, pair[1]);
      if (pair[1] !== "—") valEl.title = pair[1];
      r.appendChild(valEl);
      specsCard.appendChild(r);
    });
    wrap.appendChild(specsCard);

    if (typeof ns.mountDeviceAutoUnlockCard === "function") {
      ns.mountDeviceAutoUnlockCard(ctx, wrap, device);
    }

    var canRemove = Boolean(!device.isLocal && (device.isMine || !ctx.IS_TAURI));
    var actions = ns.el(
      "div",
      canRemove
        ? "rc-modal__actions rc-modal__actions--split rc-device-info__footer"
        : "rc-modal__actions rc-device-info__footer"
    );
    if (canRemove) {
      var removeBtn = ns.el(
        "button",
        "rc-btn rc-btn--secondary rc-device-info__remove-btn",
        "移除设备"
      );
      removeBtn.type = "button";
      removeBtn.addEventListener("click", function () {
        openRemoveDeviceModal(ctx, device);
      });
      actions.appendChild(removeBtn);
    }

    var doneBtn = ns.el("button", "rc-btn rc-btn--primary rc-device-info__done-btn", "完成");
    doneBtn.type = "button";
    doneBtn.addEventListener("click", function () {
      ns.closeModal(ctx);
    });
    actions.appendChild(doneBtn);

    ns.showModal(ctx, {
      modalClass: "rc-modal--device-info",
      content: wrap,
      actions: actions,
      focusEl: doneBtn
    });
  }

  function openRenameDeviceModal(ctx, device) {
    var targetId = device && (device.deviceId || device.id);
    if (!device || !targetId) return;
    var input = ns.el("input", "rc-modal__input");
    input.type = "text";
    input.value = device.alias || device.name || "";
    input.placeholder = "请输入设备备注名称";
    input.setAttribute("aria-label", "设备备注");

    var actions = ns.el("div", "rc-modal__actions");
    var cancelBtn = ns.el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var saveBtn = ns.el("button", "rc-btn rc-btn--primary", "保存");
    saveBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(saveBtn);

    var submit = function () {
      var nextAlias = input.value.trim();
      if (!ctx.IS_TAURI) {
        if (!device._baseName) device._baseName = device.name;
        device.alias = nextAlias;
        device.name = nextAlias || device.hostname || device._baseName || device.name;
        ns.closeModal(ctx);
        ns.toast(ctx, "已更新设备备注");
        ns.paintSidebarRows(ctx);
        if (ctx.state.route === "p3") renderP3(ctx);
        if (ctx.state.route === "p1") {
          ns.renderP1(ctx);
          ns.renderTitlebar(ctx);
        }
        return;
      }
      saveBtn.disabled = true;
      ctx.Bridge.renameMyDevice(device.deviceId, nextAlias)
        .then(function () {
          ns.closeModal(ctx);
          ns.toast(ctx, "已更新设备备注");
          ns.refreshMyDevices(ctx, true);
        })
        .catch(function (err) {
          saveBtn.disabled = false;
          ns.toast(ctx, "修改备注失败：" + err);
          if (String(err || "").indexOf("登录") !== -1) {
            ns.closeModal(ctx, true);
            ns.refreshGateStatus(ctx);
          }
        });
    };

    cancelBtn.addEventListener("click", function () {
      ns.closeModal(ctx);
    });
    saveBtn.addEventListener("click", submit);
    input.addEventListener("keydown", function (e) {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter") {
        e.preventDefault();
        submit();
      }
    });

    ns.showModal(ctx, {
      title: "修改设备备注",
      desc:
        device.formattedId || device.deviceId
          ? "设备码：" + (device.formattedId || device.deviceId)
          : "",
      content: input,
      actions: actions,
      focusEl: input
    });
  }

  function openRemoveDeviceModal(ctx, device) {
    var targetId = device && (device.deviceId || device.id);
    if (!device || !targetId || device.isLocal) return;
    var actions = ns.el("div", "rc-modal__actions");
    var cancelBtn = ns.el("button", "rc-btn rc-btn--secondary", "取消");
    cancelBtn.type = "button";
    var delBtn = ns.el("button", "rc-btn rc-btn--danger", "移除设备");
    delBtn.type = "button";
    actions.appendChild(cancelBtn);
    actions.appendChild(delBtn);

    cancelBtn.addEventListener("click", function () {
      ns.closeModal(ctx);
    });
    delBtn.addEventListener("click", function () {
      if (!ctx.IS_TAURI) {
        ctx.MOCK.p3.computers = ctx.MOCK.p3.computers.filter(function (item) {
          return item.id !== targetId;
        });
        ctx.MOCK.p3.mobiles = ctx.MOCK.p3.mobiles.filter(function (item) {
          return item.id !== targetId;
        });
        ctx.MOCK.devices = ctx.MOCK.devices.filter(function (item) {
          return item.id !== targetId;
        });
        if (ctx.state.deviceId === targetId) {
          ctx.state.deviceId = ctx.MOCK.devices[0] ? ctx.MOCK.devices[0].id : null;
        }
        ns.closeModal(ctx);
        ns.toast(ctx, "已移除设备「" + device.name + "」");
        ns.paintSidebarRows(ctx);
        if (ctx.state.route === "p3") renderP3(ctx);
        if (ctx.state.route === "p1") {
          ns.renderP1(ctx);
          ns.renderTitlebar(ctx);
        }
        return;
      }
      delBtn.disabled = true;
      ctx.Bridge.removeMyDevice(device.deviceId)
        .then(function () {
          ns.closeModal(ctx);
          ns.toast(ctx, "已移除设备「" + device.name + "」");
          ns.refreshMyDevices(ctx, true);
        })
        .catch(function (err) {
          delBtn.disabled = false;
          ns.toast(ctx, "移除设备失败：" + err);
          if (String(err || "").indexOf("登录") !== -1) {
            ns.closeModal(ctx, true);
            ns.refreshGateStatus(ctx);
          }
        });
    });

    ns.showModal(ctx, {
      title: "确认移除设备",
      desc: "移除后「" + device.name + "」将从您的账号设备列表解绑，如需再次使用请重新登录绑定。",
      actions: actions,
      focusEl: cancelBtn
    });
  }

  function openDeviceContextMenu(ctx, x, y, device) {
    closeDeviceContextMenu(ctx);
    if (!ctx.IS_TAURI || !device || !device.isMine) return;
    var menu = ns.el("div", "rc-ctx-menu");
    menu.setAttribute("role", "menu");
    var canControl = ns.canEnterDeviceControlPage(device);

    if (canControl) {
      var connBtn = ns.el("button", "rc-ctx-menu__item", "连接桌面");
      connBtn.type = "button";
      connBtn.disabled = Boolean(device.isLocal || !device.online);
      connBtn.addEventListener("click", function () {
        closeDeviceContextMenu(ctx);
        ns.openSession(ctx, false, device);
      });

      var transferBtn = ns.el("button", "rc-ctx-menu__item", "文件传输");
      transferBtn.type = "button";
      transferBtn.disabled = Boolean(
        device.isLocal || !device.online || ns.isActiveFileTransferForbiddenForDevice(ctx, device)
      );
      if (ns.isActiveFileTransferForbiddenForDevice(ctx, device)) {
        transferBtn.title = "被控端已禁止本次远程协助使用文件传输";
      }
      transferBtn.addEventListener("click", function () {
        closeDeviceContextMenu(ctx);
        ns.openTool(ctx, "transfer", device);
      });

      var terminalBtn = ns.el("button", "rc-ctx-menu__item", "远程终端");
      terminalBtn.type = "button";
      terminalBtn.disabled = Boolean(
        device.isLocal || !device.online || ns.isActiveToolForbiddenForDevice(ctx, "terminal", device)
      );
      if (ns.isActiveToolForbiddenForDevice(ctx, "terminal", device)) {
        terminalBtn.title = "远程终端仅限本人账号使用";
      }
      terminalBtn.addEventListener("click", function () {
        closeDeviceContextMenu(ctx);
        ns.openTool(ctx, "terminal", device);
      });

      var portmapBtn = ns.el("button", "rc-ctx-menu__item", "端口映射");
      portmapBtn.type = "button";
      portmapBtn.disabled = Boolean(
        device.isLocal || !device.online || ns.isActiveToolForbiddenForDevice(ctx, "portmap", device)
      );
      if (ns.isActiveToolForbiddenForDevice(ctx, "portmap", device)) {
        portmapBtn.title = "端口映射仅限本人账号使用";
      }
      portmapBtn.addEventListener("click", function () {
        closeDeviceContextMenu(ctx);
        ns.openTool(ctx, "portmap", device);
      });

      menu.appendChild(connBtn);
      menu.appendChild(transferBtn);
      menu.appendChild(terminalBtn);
      menu.appendChild(portmapBtn);

      if (!device.isLocal && !device.online && device.wolCapable) {
        var wolReady =
          typeof ns.isDeviceWolReachable === "function"
            ? ns.isDeviceWolReachable(device)
            : device.wolReachable !== false;
        var wolBtn = ns.el("button", "rc-ctx-menu__item", "远程开机");
        wolBtn.type = "button";
        wolBtn.disabled = !wolReady;
        wolBtn.title =
          typeof ns.wolDisabledReason === "function"
            ? wolReady
              ? typeof ns.wolReadyTooltip === "function"
                ? ns.wolReadyTooltip(device.wolReachabilityReason)
                : ns.wolReasonText(device.wolReachabilityReason)
              : ns.wolDisabledReason(device)
            : "";
        wolBtn.addEventListener("click", function () {
          closeDeviceContextMenu(ctx);
          ns.triggerDeviceWol(ctx, device);
        });
        menu.appendChild(wolBtn);
      }

      if (!device.isLocal && device.online) {
        var canPow =
          typeof ns.canPowerControlDevice === "function"
            ? ns.canPowerControlDevice(device)
            : Boolean(device.powerControlCapable);
        var powTip =
          typeof ns.powerDisabledReason === "function" ? ns.powerDisabledReason(device) : "";

        var rebootBtn = ns.el("button", "rc-ctx-menu__item", "重启设备");
        rebootBtn.type = "button";
        rebootBtn.disabled = !canPow;
        if (!canPow && powTip) rebootBtn.title = powTip;
        rebootBtn.addEventListener("click", function () {
          closeDeviceContextMenu(ctx);
          if (typeof ns.openPowerConfirmModal === "function") {
            ns.openPowerConfirmModal(ctx, device, "reboot");
          }
        });
        menu.appendChild(rebootBtn);

        var shutdownBtn = ns.el("button", "rc-ctx-menu__item rc-ctx-menu__item--danger", "关机");
        shutdownBtn.type = "button";
        shutdownBtn.disabled = !canPow;
        if (!canPow && powTip) shutdownBtn.title = powTip;
        shutdownBtn.addEventListener("click", function () {
          closeDeviceContextMenu(ctx);
          if (typeof ns.openPowerConfirmModal === "function") {
            ns.openPowerConfirmModal(ctx, device, "shutdown");
          }
        });
        menu.appendChild(shutdownBtn);
      }

      var supportsRemoteUpdate =
        typeof ns.isRemoteUpdateSupportedOs === "function"
          ? ns.isRemoteUpdateSupportedOs(device.os)
          : String(device.os || "").toLowerCase() === "macos";
      if (supportsRemoteUpdate) {
        var updateBtn = ns.el("button", "rc-ctx-menu__item", "检查并更新此设备");
        updateBtn.type = "button";
        updateBtn.disabled = Boolean(device.isLocal || !device.online);
        updateBtn.addEventListener("click", function () {
          closeDeviceContextMenu(ctx);
          ns.openMainRemoteUpdateModal(ctx, device);
        });
        menu.appendChild(updateBtn);
      }
    }

    var codeToCopy = device.formattedId || device.deviceId;
    if (codeToCopy) {
      var copyIdBtn = ns.el("button", "rc-ctx-menu__item", "复制设备码");
      copyIdBtn.type = "button";
      copyIdBtn.addEventListener("click", function () {
        closeDeviceContextMenu(ctx);
        ns.copyTextWithFeedback(ctx, codeToCopy, "已复制设备码");
      });
      menu.appendChild(copyIdBtn);
    }

    var renameBtn = ns.el("button", "rc-ctx-menu__item", "修改备注");
    renameBtn.type = "button";
    renameBtn.addEventListener("click", function () {
      closeDeviceContextMenu(ctx);
      openRenameDeviceModal(ctx, device);
    });

    menu.appendChild(renameBtn);
    if (!device.isLocal) {
      var removeBtn = ns.el("button", "rc-ctx-menu__item rc-ctx-menu__item--danger", "移除设备");
      removeBtn.type = "button";
      removeBtn.addEventListener("click", function () {
        closeDeviceContextMenu(ctx);
        openRemoveDeviceModal(ctx, device);
      });
      menu.appendChild(removeBtn);
    }
    document.body.appendChild(menu);

    var vw = window.innerWidth || document.documentElement.clientWidth;
    var vh = window.innerHeight || document.documentElement.clientHeight;
    var left = Math.max(8, Math.min(x, vw - menu.offsetWidth - 8));
    var top = Math.max(8, Math.min(y, vh - menu.offsetHeight - 8));
    menu.style.left = left + "px";
    menu.style.top = top + "px";
    ctx.runtime.activeCtxMenu = menu;
  }

  /* ── P3 全部设备（§6 P3）───────────────────────────────────── */
  function buildP3Group(ctx, key, title, list) {
    var p3Collapsed = ctx.state.p3Collapsed;
    var group = ns.el("div", "p3__group");
    if (p3Collapsed[key]) group.classList.add("is-collapsed");

    var head = ns.el("button", "p3__group-head");
    head.type = "button";
    head.setAttribute("aria-expanded", p3Collapsed[key] ? "false" : "true");

    var chev = ns.el("span", "p3__group-head-icon");
    chev.appendChild(ns.useIcon("chevron-down", 16));
    head.appendChild(chev);

    head.appendChild(ns.el("span", "p3__group-title", title));
    head.appendChild(ns.el("span", "p3__group-count", String(list.length)));

    head.addEventListener("click", function () {
      p3Collapsed[key] = !p3Collapsed[key];
      group.classList.toggle("is-collapsed", p3Collapsed[key]);
      head.setAttribute("aria-expanded", p3Collapsed[key] ? "false" : "true");
    });
    group.appendChild(head);

    var rows = ns.el("div", "p3__rows");
    list.forEach(function (device) {
      rows.appendChild(buildP3Row(ctx, device));
    });
    group.appendChild(rows);
    return group;
  }

  function buildP3Row(ctx, device) {
    var rcDisabled = ns.isRemoteControlDisabled(device);
    var showDesktopRcDisabled = rcDisabled && !ns.isMobileDevice(device);
    var canEnterControl = ns.canEnterDeviceControlPage(device);
    var rowCls = "p3__row";
    if (!canEnterControl) rowCls += " p3__row--info-only";
    if (showDesktopRcDisabled) rowCls += " p3__row--rc-disabled";

    var row = ns.el("div", rowCls);
    row.setAttribute("role", "button");
    row.tabIndex = 0;
    row.setAttribute("aria-label", device.name);

    var icon = ns.el("span", "p3__icon");
    var iconSpec = ns.p3IconSpec(device);
    icon.appendChild(ns.useIcon(iconSpec.name, 20, iconSpec.filled));
    row.appendChild(icon);

    var ident = ns.el("span", "p3__ident");
    ident.appendChild(ns.el("span", "dot " + (device.online ? "dot--online" : "dot--offline")));
    ident.appendChild(ns.el("span", "p3__name", device.name));
    if (device.isLocal) {
      ident.appendChild(ns.el("span", "pill pill--local", "本机"));
    }
    if (showDesktopRcDisabled) {
      ident.appendChild(ns.el("span", "pill pill--warning p3__rc-off-pill", "未开启远控"));
    }
    row.appendChild(ident);

    var actions = ns.el("span", "p3__actions");

    var infoBtn = ns.el("button", "rc-btn rc-btn--ghost p3__row-btn p3__info-btn");
    infoBtn.type = "button";
    infoBtn.setAttribute("aria-label", "设备信息");
    infoBtn.title = "设备信息";
    infoBtn.appendChild(ns.useIcon("info", 16));
    infoBtn.addEventListener("click", function (e) {
      e.stopPropagation();
      openDeviceInfoModal(ctx, device);
    });
    actions.appendChild(infoBtn);

    if (canEnterControl) {
      var enterBtn = ns.el("button", "rc-btn rc-btn--ghost p3__row-btn p3__enter-btn");
      enterBtn.type = "button";
      enterBtn.setAttribute("aria-label", "进入设备");
      enterBtn.title = "进入设备";
      enterBtn.appendChild(ns.useIcon("chevron-right", 16));
      enterBtn.addEventListener("click", function (e) {
        e.stopPropagation();
        ns.selectDevice(ctx, device.id, "p1");
      });
      actions.appendChild(enterBtn);
    }

    row.appendChild(actions);

    if (device.isMine) {
      row.addEventListener("contextmenu", function (e) {
        e.preventDefault();
        openDeviceContextMenu(ctx, e.clientX, e.clientY, device);
      });
    }

    var handleRowActivate = function () {
      if (canEnterControl) {
        ns.selectDevice(ctx, device.id, "p1");
        return;
      }
      if (showDesktopRcDisabled) {
        ns.toast(ctx, "设备「" + device.name + "」未开启允许远程控制，请先在设备端开启");
      }
      openDeviceInfoModal(ctx, device);
    };
    row.addEventListener("click", handleRowActivate);
    row.addEventListener("keydown", function (e) {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        handleRowActivate();
      }
    });

    return row;
  }

  function renderP3(ctx) {
    var p3Groups = ctx.dom.p3Groups;
    var p3Empty = ctx.dom.p3Empty;
    p3Groups.textContent = "";
    if (ctx.IS_TAURI) {
      var computers = [];
      var mobiles = [];
      ctx.state.myDevices.forEach(function (d) {
        if (d.group === "mobiles") mobiles.push(d);
        else computers.push(d);
      });
      var totalMine = ctx.state.myDevices.length;
      p3Empty.hidden = totalMine > 0;
      if (totalMine === 0) return;
      if (computers.length > 0) {
        p3Groups.appendChild(buildP3Group(ctx, "computers", "电脑", computers));
      }
      if (mobiles.length > 0) {
        p3Groups.appendChild(buildP3Group(ctx, "mobiles", "手机/平板", mobiles));
      }
      return;
    }

    var total = ctx.MOCK.p3.computers.length + ctx.MOCK.p3.mobiles.length;

    /* §7.2 无设备空态：40px monitor-smartphone + 「暂无设备」+ 开始协助 */
    p3Empty.hidden = total > 0;

    if (total === 0) return;

    p3Groups.appendChild(buildP3Group(ctx, "computers", "电脑", ctx.MOCK.p3.computers));
    p3Groups.appendChild(buildP3Group(ctx, "mobiles", "手机/平板", ctx.MOCK.p3.mobiles));
  }

  function wireP3(ctx) {
    if (ctx.dom.p3EmptyAssist) {
      ctx.dom.p3EmptyAssist.addEventListener("click", function () {
        ns.go(ctx, "p2", "assist");
      });
    }
    document.addEventListener(
      "pointerdown",
      function (e) {
        if (ctx.runtime.activeCtxMenu && !ctx.runtime.activeCtxMenu.contains(e.target)) {
          closeDeviceContextMenu(ctx);
        }
      },
      true
    );
  }

  ns.closeDeviceContextMenu = closeDeviceContextMenu;
  ns.formatDeviceField = formatDeviceField;
  ns.formatDeviceMemoryMb = formatDeviceMemoryMb;
  ns.openDeviceInfoModal = openDeviceInfoModal;
  ns.openRenameDeviceModal = openRenameDeviceModal;
  ns.openRemoveDeviceModal = openRemoveDeviceModal;
  ns.openDeviceContextMenu = openDeviceContextMenu;
  ns.buildP3Group = buildP3Group;
  ns.buildP3Row = buildP3Row;
  ns.renderP3 = renderP3;
  ns.wireP3 = wireP3;
})();
