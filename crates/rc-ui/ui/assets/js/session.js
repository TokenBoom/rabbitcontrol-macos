/* session.js —— S1–S4 会话窗口与 W3 终端计时入口编排器
 *
 * 模块加载顺序（由 session.html 维护）：
 *   1. session-state.js          —— 共享状态、DOM 缓存、常量、时钟注入、Toast 与格式化工具
 *   2. session-hud.js            —— HUD 性能渲染、舞台覆盖层、连接模式切换与重连/接管面板
 *   3. session-menus.js          —— 浮层定位与开合、S3 控制中心/子菜单、工具窗口、全屏与退窗
 *   4. session-net-popover.js    —— 顶部网络信号图标与 4 段式网络/媒体详情浮层
 *   5. session-quality.js        —— 码率/帧率/视频编码器菜单与高刷甜点评估
 *   6. session-resolution.js     —— 分辨率预设/二级「更多」收起、多屏与虚拟屏管理
 *   7. session-security.js       —— S2 安全状态气泡、防窥隐私幕布、声音、锁屏与 mTLS
 *   8. session-remote-update.js  —— 远程升级被控端确认弹窗、进度条与 Markdown 说明
 *   9. session-cursor.js         —— WindowServer 硬件光标位图缓存与可见性同步
 *  10. session-input.js          —— 外设、系统快捷键弹窗、键鼠/滚轮热路径合并转发与 Stage Rect
 *  11. session-lifecycle.js      —— 会话生命周期状态机、Prefs 恢复与 session://update 分发
 *  12. session.js                —— 本入口编排器与 window.RCSession 时钟注入点
 */
(() => {
  'use strict';

  var ns = (globalThis.__rcSession = globalThis.__rcSession || {});

  /* ════════════════════════════════════════════════════════════════
   * W3 终端（terminal.html）
   * ════════════════════════════════════════════════════════════════ */
  function initTerminal() {
    var timerEl = document.getElementById('terminal-timer');
    if (!timerEl || typeof ns.startTicker !== 'function') return;
    ns.startTicker(function (elapsed, text) {
      timerEl.textContent = text;
    });
  }

  /* ════════════════════════════════════════════════════════════════
   * S1–S4 会话窗口（session.html）
   * ════════════════════════════════════════════════════════════════ */
  function initSession() {
    if (typeof ns.createSessionContext !== 'function') return;
    var ctx = ns.createSessionContext();
    if (!ctx) return;

    ns.initHud(ctx);
    ns.initMenus(ctx);
    if (typeof ns.initNetPopover === 'function') {
      ns.initNetPopover(ctx);
    }
    ns.initQuality(ctx);
    if (typeof ns.initCodecChoice === 'function') {
      ns.initCodecChoice(ctx);
    }
    ns.initResolution(ctx);
    ns.initSecurity(ctx);
    ns.initRemoteUpdate(ctx);
    if (typeof ns.initCursor === 'function') {
      ns.initCursor(ctx);
    }
    ns.initInput(ctx);
    ns.initLifecycle(ctx);
    ns.applyPreview(ctx);
  }

  /* ── 启动 ─────────────────────────────────────────────────────── */
  function boot() {
    initTerminal();
    initSession();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', boot);
  } else {
    boot();
  }

  /* 时钟注入点（§8.6.2）：传一个返回毫秒的函数；换钟后计时从新钟的当前时刻起算 */
  window.RCSession = {
    setClock: function (fn) {
      if (typeof fn === 'function' && ns.clock) ns.clock.nowMs = fn;
    },
    formatHms: ns.formatHms
  };
})();
