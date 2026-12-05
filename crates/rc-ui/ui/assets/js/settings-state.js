/* settings-state.js —— 设置页共享命名空间、Tab 图标与 Tab 切换
 *
 * 加载顺序（由 settings.html 维护）：
 *   1. settings-state.js    —— 共享命名空间、Toast、Tab 图标与切换
 *   2. settings-general.js  —— 常规设置、默认画质/连接模式、日志/下载路径与更新镜像
 *   3. settings-service.js  —— 系统级后台被控服务托管
 *   4. settings-security.js —— 安全设置与设备证书状态
 *   5. settings-network.js  —— 信令与中继服务器设置
 *   6. settings-upnp.js     —— UPnP / NAT-PMP 自动端口映射
 *   7. settings-proxy.js    —— 网络代理设置
 *   8. settings.js          —— 末尾启动入口（初始 hash 路由与交通灯关窗）
 */
(function () {
  "use strict";

  var ns = (globalThis.__rcSettings = globalThis.__rcSettings || {});
  var RCO = (ns.RCO = window.RCOverlay);
  var Bridge = (ns.Bridge = window.RCBridge);
  var IS_TAURI = (ns.IS_TAURI = Boolean(Bridge && Bridge.isTauri));
  var win = (ns.win = document.getElementById("settings-window"));

  /* Toast 落点在窗口内（距窗口底缘 24，§3.6） */
  if (RCO) RCO.toastHost = win;

  function toast(text) {
    if (RCO && typeof RCO.toast === "function") RCO.toast(text);
  }
  ns.toast = toast;

  /* tabs 图标（Lucide 内联，size 16，纯 DOM 构造，零 innerHTML / DOMParser） */
  Array.prototype.forEach.call(document.querySelectorAll(".rc-tab[data-icon]"), function (tab) {
    if (!RCO || typeof RCO.iconEl !== "function") return;
    var svgEl = RCO.iconEl(tab.getAttribute("data-icon"), 16);
    if (svgEl) {
      tab.insertBefore(svgEl, tab.firstChild);
    }
  });

  /* ── Tab 切换（§7：常规 / 安全 / 网络有内容，键盘为空态）──── */
  var tabs = (ns.tabs = Array.prototype.slice.call(document.querySelectorAll(".rc-tab")));
  var panels = (ns.panels = {
    general: document.getElementById("panel-general"),
    security: document.getElementById("panel-security"),
    network: document.getElementById("panel-network")
  });
  var panelEmpty = document.getElementById("panel-empty");

  function activateTab(target, opts) {
    var key = target.getAttribute("data-tab");
    tabs.forEach(function (tab) {
      var active = tab === target;
      tab.classList.toggle("is-active", active);
      tab.setAttribute("aria-selected", active ? "true" : "false");
      tab.tabIndex = active ? 0 : -1;
    });
    Object.keys(panels).forEach(function (panelKey) {
      if (panels[panelKey]) panels[panelKey].hidden = panelKey !== key;
    });
    if (panelEmpty) {
      panelEmpty.hidden = Boolean(panels[key]);
    }
    if (key === "network" && !(opts && opts.initial) && typeof ns.refreshUpnpStatus === "function") {
      ns.refreshUpnpStatus();
    }
  }
  ns.activateTab = activateTab;

  tabs.forEach(function (tab, i) {
    tab.addEventListener("click", function () {
      activateTab(tab);
    });
    tab.addEventListener("keydown", function (e) {
      var next = i;
      if (e.key === "ArrowRight") next = (i + 1) % tabs.length;
      else if (e.key === "ArrowLeft") next = (i - 1 + tabs.length) % tabs.length;
      else if (e.key === "Home") next = 0;
      else if (e.key === "End") next = tabs.length - 1;
      else return;
      e.preventDefault();
      activateTab(tabs[next]);
      tabs[next].focus();
    });
  });
})();
