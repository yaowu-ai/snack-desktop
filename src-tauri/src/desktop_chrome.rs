use tauri::{
    http::{header::CONTENT_TYPE, Request, Response, StatusCode},
    AppHandle, WebviewWindow,
};

pub(crate) const FALLBACK_SCHEME: &str = "snack-fallback";
pub(crate) const DESKTOP_SAFE_TOP_PX: u32 = 32;

/// Hide native macOS traffic light buttons in windowed mode so web/fallback chrome can
/// render 12px custom controls while keeping native Overlay window corners, shadow, and fullscreen.
///
/// AppKit requires the close and minimize buttons to be visible and enabled for Cmd+W and Cmd+M.
/// Keep them nearly transparent and off-screen in windowed mode so they do not intercept mouse
/// input. Restore their frames in fullscreen so the native controls can be used there.
#[cfg(target_os = "macos")]
pub(crate) fn sync_macos_traffic_lights(window: &WebviewWindow) {
    let handle = window.clone();
    let _ = window.run_on_main_thread(move || {
        use std::sync::OnceLock;

        use objc2::{
            msg_send,
            runtime::{AnyObject, Bool},
        };
        use objc2_foundation::{NSPoint, NSRect};

        static SAVED_CLOSE_ORIGIN: OnceLock<(f64, f64)> = OnceLock::new();
        static SAVED_MINIMIZE_ORIGIN: OnceLock<(f64, f64)> = OnceLock::new();
        const OFFSCREEN_ORIGIN: f64 = -1000.0;

        let is_fullscreen = handle.is_fullscreen().unwrap_or(false);
        let Ok(pointer) = handle.ns_window() else {
            return;
        };
        let ns_window = pointer.cast::<AnyObject>();
        if ns_window.is_null() {
            return;
        }
        unsafe {
            // NSWindowCloseButton = 0, NSWindowMiniaturizeButton = 1, NSWindowZoomButton = 2
            let zoom_button: *mut AnyObject = msg_send![ns_window, standardWindowButton: 2usize];
            if !zoom_button.is_null() {
                let hidden = if is_fullscreen { Bool::NO } else { Bool::YES };
                let enabled = if is_fullscreen { Bool::YES } else { Bool::NO };
                let alpha: f64 = if is_fullscreen { 1.0 } else { 0.0 };
                let (): () = msg_send![zoom_button, setHidden: hidden];
                let (): () = msg_send![zoom_button, setAlphaValue: alpha];
                let (): () = msg_send![zoom_button, setEnabled: enabled];
            }

            for (button_kind, saved_origin) in [
                (0usize, &SAVED_CLOSE_ORIGIN),
                (1usize, &SAVED_MINIMIZE_ORIGIN),
            ] {
                let button: *mut AnyObject =
                    msg_send![ns_window, standardWindowButton: button_kind];
                if button.is_null() {
                    continue;
                }
                let frame: NSRect = msg_send![button, frame];
                if frame.origin.x > -500.0 && frame.origin.y > -500.0 {
                    let _ = saved_origin.set((frame.origin.x, frame.origin.y));
                }
                let (): () = msg_send![button, setHidden: Bool::NO];
                let (): () = msg_send![button, setEnabled: Bool::YES];
                if is_fullscreen {
                    let (): () = msg_send![button, setAlphaValue: 1.0f64];
                    if let Some(&(orig_x, orig_y)) = saved_origin.get() {
                        let (): () =
                            msg_send![button, setFrameOrigin: NSPoint::new(orig_x, orig_y)];
                    }
                } else {
                    let (): () = msg_send![button, setAlphaValue: 0.001f64];
                    let (): () = msg_send![
                        button,
                        setFrameOrigin: NSPoint::new(OFFSCREEN_ORIGIN, OFFSCREEN_ORIGIN)
                    ];
                }
            }
        }
    });
}

pub(crate) fn fallback_offline_url(retry_url: &str, reason: &str) -> String {
    let base = if cfg!(windows) {
        format!("http://{FALLBACK_SCHEME}.localhost/offline")
    } else {
        format!("{FALLBACK_SCHEME}://offline")
    };
    if let Ok(mut parsed) = tauri::Url::parse(&base) {
        parsed
            .query_pairs_mut()
            .append_pair("retry", retry_url)
            .append_pair("reason", reason);
        return parsed.to_string();
    }
    base
}

pub(crate) fn is_fallback_url(url: &tauri::Url) -> bool {
    url.scheme() == FALLBACK_SCHEME
        || (matches!(url.scheme(), "http" | "https")
            && url.host_str() == Some("snack-fallback.localhost"))
}

pub(crate) fn initialization_script() -> String {
    let platform = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    };
    let macos_traffic_lights = if cfg!(target_os = "macos") {
        "custom"
    } else {
        "none"
    };
    let safe_top = DESKTOP_SAFE_TOP_PX;

    format!(
        r#"(function () {{
  try {{
    if (window.self !== window.top) return;
  }} catch (_) {{
    return;
  }}

  try {{
    Object.defineProperty(window, '__SNACK_DESKTOP_CHROME__', {{
      value: Object.freeze({{ mode: 'integrated', platform: '{platform}', macosTrafficLights: '{macos_traffic_lights}' }}),
      configurable: true
    }});
  }} catch (_) {{}}

  if ('{platform}' !== 'windows' && '{platform}' !== 'macos') return;

  var safeTop = {safe_top};

  function invokeTauri(cmd, args) {{
    var inv = (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke)
      || (window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke);
    if (typeof inv === 'function') {{
      return inv(cmd, args || {{}});
    }}
    return Promise.resolve();
  }}

  var FALLBACK_ID = '__snack_emergency_titlebar__';
  function removeFallbackBar() {{
    var el = document.getElementById(FALLBACK_ID);
    if (el && el.parentNode) el.parentNode.removeChild(el);
  }}

  window.addEventListener('snack-web-titlebar-ready', removeFallbackBar);

  function mountFallbackBarIfNeeded() {{
    if (window.__SNACK_WEB_TITLEBAR_READY__) {{
      removeFallbackBar();
      return;
    }}
    if (document.getElementById(FALLBACK_ID) || !document.body) return;

    var bar = document.createElement('div');
    bar.id = FALLBACK_ID;
    bar.setAttribute('data-tauri-drag-region', 'deep');
    if ('{platform}' === 'macos') {{
      bar.style.cssText = 'position:fixed;top:0;left:0;right:0;height:' + safeTop + 'px;z-index:2147483647;display:flex;align-items:center;padding-left:11px;gap:7px;background:transparent;pointer-events:none;font-family:system-ui,-apple-system,sans-serif;';
      function makeMacDot(bg, title, onClick) {{
        var btn = document.createElement('button');
        btn.type = 'button';
        btn.title = title;
        btn.style.cssText = 'width:12px;height:12px;border-radius:9999px;border:0.5px solid rgba(0,0,0,0.12);background:' + bg + ';cursor:pointer;pointer-events:auto;padding:0;flex-shrink:0;';
        btn.onclick = onClick;
        return btn;
      }}
      bar.appendChild(makeMacDot('#ff5f57', '关闭', function () {{
        invokeTauri('plugin:window|close', {{ label: 'main' }});
      }}));
      bar.appendChild(makeMacDot('#febc2e', '最小化', function () {{
        invokeTauri('plugin:window|minimize', {{ label: 'main' }});
      }}));
      bar.appendChild(makeMacDot('#28c840', '全屏', function (e) {{
        if (e.altKey) {{
          invokeTauri('plugin:window|toggle_maximize', {{ label: 'main' }});
        }} else {{
          invokeTauri('plugin:window|is_fullscreen', {{ label: 'main' }}).then(function (fs) {{
            invokeTauri('plugin:window|set_fullscreen', {{ label: 'main', value: !fs }});
          }});
        }}
      }}));
      document.body.appendChild(bar);
      return;
    }}

    bar.style.cssText = 'position:fixed;top:0;left:0;right:0;height:' + safeTop + 'px;z-index:2147483647;display:flex;justify-content:flex-end;align-items:stretch;background:#ffffff;border-bottom:1px solid #f1f5f9;pointer-events:auto;font-family:system-ui,-apple-system,sans-serif;';

    var controls = document.createElement('div');
    controls.style.cssText = 'display:flex;align-items:stretch;';

    function makeBtn(label, title, onClick, isClose) {{
      var btn = document.createElement('button');
      btn.type = 'button';
      btn.textContent = label;
      btn.title = title;
      btn.style.cssText = 'width:42px;height:' + safeTop + 'px;border:none;background:transparent;color:#64748b;font-size:13px;cursor:pointer;display:flex;align-items:center;justify-content:center;';
      btn.onmouseenter = function () {{
        btn.style.background = isClose ? '#ef4444' : '#f1f5f9';
        btn.style.color = isClose ? '#ffffff' : '#0f172a';
      }};
      btn.onmouseleave = function () {{
        btn.style.background = 'transparent';
        btn.style.color = '#64748b';
      }};
      btn.onclick = onClick;
      return btn;
    }}

    controls.appendChild(makeBtn('☰', '快捷菜单（切换站点 / 清除缓存 / 后退）', function (e) {{
      var rect = e.currentTarget.getBoundingClientRect();
      invokeTauri('open_desktop_quick_menu', {{ x: Math.round(rect.left), y: Math.round(rect.bottom + 2) }});
    }}, false));
    controls.appendChild(makeBtn('—', '最小化', function () {{
      invokeTauri('plugin:window|minimize', {{ label: 'main' }});
    }}, false));
    controls.appendChild(makeBtn('□', '最大化/还原', function () {{
      invokeTauri('plugin:window|toggle_maximize', {{ label: 'main' }});
    }}, false));
    controls.appendChild(makeBtn('×', '关闭', function () {{
      invokeTauri('plugin:window|close', {{ label: 'main' }});
    }}, true));

    bar.appendChild(controls);
    document.body.appendChild(bar);
  }}

  function scheduleCheck() {{
    setTimeout(mountFallbackBarIfNeeded, 1500);
  }}

  if (document.readyState === 'loading') {{
    document.addEventListener('DOMContentLoaded', scheduleCheck, {{ once: true }});
  }} else {{
    scheduleCheck();
  }}
}})();"#
    )
}

pub(crate) fn handle_fallback_request(
    _app: &AppHandle,
    _request: Request<Vec<u8>>,
) -> Response<Vec<u8>> {
    let html = FALLBACK_HTML.as_bytes().to_vec();
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/html; charset=utf-8")
        .body(html)
        .unwrap_or_else(|_| Response::new(Vec::new()))
}

#[tauri::command]
pub(crate) fn open_desktop_quick_menu(
    app: AppHandle,
    window: WebviewWindow,
    x: Option<f64>,
    y: Option<f64>,
) -> Result<(), String> {
    let _span = crate::ui_watchdog::enter_span(Some(&app), "desktop_chrome.open_quick_menu");
    crate::logging::write_app_log(
        &app,
        "info",
        "app-menu",
        "Opening desktop quick menu",
        Some(&serde_json::json!({ "x": x, "y": y })),
    );
    #[cfg(any(target_os = "macos", windows))]
    {
        let result = crate::app_menu::popup_quick_menu(&app, &window, x, y);
        if let Err(ref error) = result {
            crate::logging::write_app_log(
                &app,
                "warn",
                "app-menu",
                "Desktop quick menu failed",
                Some(&serde_json::json!({ "error": error })),
            );
        }
        result
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (&app, &window, x, y);
        Ok(())
    }
}

const FALLBACK_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Snack</title>
  <style>
    * { box-sizing: border-box; margin: 0; padding: 0; }
    html, body {
      height: 100%;
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", sans-serif;
      background: #f8fafc;
      color: #0f172a;
      overflow: hidden;
      overscroll-behavior: none;
      -webkit-user-select: none;
      user-select: none;
      -webkit-touch-callout: none;
    }
    img, a { -webkit-user-drag: none; }
    :focus:not(:focus-visible) { outline: none; }
    .topbar {
      position: fixed;
      top: 0; left: 0; right: 0;
      height: 32px;
      display: flex;
      align-items: center;
      justify-content: space-between;
      padding-left: 14px;
      background: #ffffff;
      border-bottom: 1px solid #f1f5f9;
    }
    body.platform-macos .topbar,
    html[data-desktop-platform="macos"] .topbar { padding-left: 14px; }
    body.platform-macos .win-only,
    html[data-desktop-platform="macos"] .win-only { display: none; }
    .mac-controls { display: none; align-items: center; gap: 7px; margin-right: 10px; }
    body.platform-macos .mac-controls,
    html[data-desktop-platform="macos"] .mac-controls { display: flex; }
    .mac-dot {
      width: 12px; height: 12px; border-radius: 9999px;
      border: 0.5px solid rgba(0,0,0,0.12); padding: 0; cursor: pointer;
    }
    .mac-dot.close { background: #ff5f57; }
    .mac-dot.min { background: #febc2e; }
    .mac-dot.zoom { background: #28c840; }
    .topbar-left { display: flex; align-items: center; }
    .brand { font-size: 12px; font-weight: 600; color: #334155; }
    .controls { display: flex; height: 100%; }
    .ctrl-btn {
      width: 42px; height: 100%;
      border: none; background: transparent;
      color: #64748b; font-size: 13px; cursor: pointer;
      display: flex; align-items: center; justify-content: center;
    }
    .ctrl-btn:hover { background: #f1f5f9; color: #0f172a; }
    .ctrl-btn.close:hover { background: #ef4444; color: #ffffff; }
    .main {
      height: 100%;
      padding: 56px 24px 24px;
      display: flex;
      flex-direction: column;
      align-items: center;
      justify-content: center;
      text-align: center;
    }
    .card {
      width: 100%;
      max-width: 420px;
      background: #ffffff;
      border: 1px solid #e2e8f0;
      border-radius: 16px;
      padding: 32px 28px;
      box-shadow: 0 4px 20px rgba(15, 23, 42, 0.06);
    }
    h1 { font-size: 18px; font-weight: 600; margin-bottom: 10px; }
    p { font-size: 13px; color: #64748b; line-height: 1.6; margin-bottom: 24px; }
    .status { font-size: 12px; color: #fe720a; min-height: 18px; margin-bottom: 12px; }
    .actions { display: flex; flex-direction: column; gap: 10px; }
    .btn {
      height: 40px;
      border-radius: 10px;
      border: 1px solid #e2e8f0;
      background: #ffffff;
      color: #334155;
      font-size: 14px;
      font-weight: 500;
      cursor: pointer;
    }
    .btn:hover { background: #f1f5f9; }
    .btn.primary {
      background: #fe720a;
      border-color: #fe720a;
      color: #ffffff;
    }
    .btn.primary:hover { background: #e86300; }
  </style>
</head>
<body>
  <div class="topbar" data-tauri-drag-region="deep">
    <div class="topbar-left">
      <div class="mac-controls">
        <button class="mac-dot close" id="btn-mac-close" title="关闭"></button>
        <button class="mac-dot min" id="btn-mac-min" title="最小化"></button>
        <button class="mac-dot zoom" id="btn-mac-zoom" title="全屏"></button>
      </div>
      <span class="brand">Snack</span>
    </div>
    <div class="controls">
      <button class="ctrl-btn" id="btn-menu" title="快捷菜单（切换站点 / 清除缓存 / 后退）">☰</button>
      <button class="ctrl-btn win-only" id="btn-min" title="最小化">—</button>
      <button class="ctrl-btn win-only" id="btn-max" title="最大化/还原">□</button>
      <button class="ctrl-btn close win-only" id="btn-close" title="关闭">×</button>
    </div>
  </div>
  <div class="main">
    <div class="card">
      <h1 id="fallback-title">页面加载失败</h1>
      <p id="fallback-desc">当前无法连接到 Snack 服务，请检查网络或代理设置，也可尝试切换站点、清除缓存。</p>
      <div class="status" id="online-status"></div>
      <div class="actions">
        <button class="btn primary" id="action-retry">重新加载</button>
        <button class="btn" id="action-menu">切换站点 / 清除缓存 / 后退</button>
      </div>
    </div>
  </div>
  <script>
    window.__SNACK_WEB_TITLEBAR_READY__ = true;
    if (/Mac/i.test(navigator.platform || navigator.userAgent || '')) {
      document.body.classList.add('platform-macos');
    }
    (function applyReasonCopy() {
      var params = new URLSearchParams(location.search);
      var reason = params.get('reason');
      var titleEl = document.getElementById('fallback-title');
      var descEl = document.getElementById('fallback-desc');
      if (reason === 'offline') {
        if (titleEl) titleEl.textContent = '网络未连接';
        if (descEl) descEl.textContent = '当前设备未连接到网络，连上 Wi-Fi 或有线网络后将自动重连。';
      }
    })();
    window.addEventListener('contextmenu', function (e) { e.preventDefault(); });
    function invokeTauri(cmd, args) {
      var inv = (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke)
        || (window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke);
      return typeof inv === 'function' ? inv(cmd, args || {}) : Promise.resolve();
    }
    function openMenuFromEl(el) {
      var rect = el.getBoundingClientRect();
      invokeTauri('open_desktop_quick_menu', { x: Math.round(rect.left), y: Math.round(rect.bottom + 2) });
    }
    function retryNavigation() {
      var status = document.getElementById('online-status');
      if (status) status.textContent = '正在重新连接…';
      var params = new URLSearchParams(location.search);
      var retry = params.get('retry');
      if (retry && /^https?:\/\//.test(retry)) {
        location.href = retry;
      } else {
        history.back();
      }
    }
    document.getElementById('btn-menu').onclick = function (e) { openMenuFromEl(e.currentTarget); };
    document.getElementById('action-menu').onclick = function (e) { openMenuFromEl(e.currentTarget); };
    document.getElementById('btn-min').onclick = function () { invokeTauri('plugin:window|minimize', { label: 'main' }); };
    document.getElementById('btn-max').onclick = function () { invokeTauri('plugin:window|toggle_maximize', { label: 'main' }); };
    document.getElementById('btn-close').onclick = function () { invokeTauri('plugin:window|close', { label: 'main' }); };
    document.getElementById('btn-mac-close').onclick = function () { invokeTauri('plugin:window|close', { label: 'main' }); };
    document.getElementById('btn-mac-min').onclick = function () { invokeTauri('plugin:window|minimize', { label: 'main' }); };
    document.getElementById('btn-mac-zoom').onclick = function (e) {
      if (e.altKey) {
        invokeTauri('plugin:window|toggle_maximize', { label: 'main' });
      } else {
        invokeTauri('plugin:window|is_fullscreen', { label: 'main' }).then(function (fs) {
          invokeTauri('plugin:window|set_fullscreen', { label: 'main', value: !fs });
        });
      }
    };
    document.getElementById('action-retry').onclick = retryNavigation;
    // Native StartupRecovery + NetworkMonitor is the single driver for auto-reconnection;
    // keep the DOM online event strictly as a status hint to avoid duplicate navigation races.
    window.addEventListener('online', function () {
      var status = document.getElementById('online-status');
      if (status) status.textContent = '检测到网络已恢复，正在重新连接…';
    });
  </script>
</body>
</html>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_offline_page_uses_compact_32px_topbar_and_macos_12px_controls() {
        assert!(FALLBACK_HTML.contains("height: 32px;"));
        assert!(FALLBACK_HTML.contains("body.platform-macos .mac-controls"));
        assert!(FALLBACK_HTML.contains("width: 12px; height: 12px;"));
        assert!(FALLBACK_HTML.contains("data-tauri-drag-region=\"deep\""));
    }

    #[test]
    fn initialization_script_skips_subframes() {
        let script = initialization_script();
        let top_frame_guard = script
            .find("if (window.self !== window.top) return;")
            .expect("top-frame guard should be present");
        let chrome_define = script
            .find("__SNACK_DESKTOP_CHROME__")
            .expect("desktop chrome flag should be defined");
        let fallback_id = script
            .find("__snack_emergency_titlebar__")
            .expect("fallback titlebar id should be present");

        assert!(top_frame_guard < chrome_define);
        assert!(top_frame_guard < fallback_id);
    }
}
