/* settings.js —— 设置窗口总装配入口（必须在所有 settings-*.js 之后加载） */
(function () {
  "use strict";

  var ns = (globalThis.__rcSettings = globalThis.__rcSettings || {});
  var IS_TAURI = ns.IS_TAURI;
  var activateTab = ns.activateTab;

  /* 支持 #network / #security 直达对应设置 tab（待所有域脚本注册完毕后激活） */
  var initHash = (window.location.hash || "").replace(/^#/, "");
  if (initHash === "network") {
    var networkTab = document.getElementById("tab-network");
    if (networkTab && typeof activateTab === "function") activateTab(networkTab, { initial: true });
  } else if (initHash === "security") {
    var securityTab = document.getElementById("tab-security");
    if (securityTab && typeof activateTab === "function") activateTab(securityTab, { initial: true });
  }

  /* ── 交通灯关闭（浏览器预览时关闭本窗口；Tauri 下由原生按钮负责）── */
  var closeDot = document.querySelector("[data-rc-close]");
  if (closeDot) {
    closeDot.addEventListener("click", function () {
      window.close();
    });
  }
})();
