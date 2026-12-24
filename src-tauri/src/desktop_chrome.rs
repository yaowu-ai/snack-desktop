use tauri::{
    http::{header::CONTENT_TYPE, Request, Response, StatusCode},
    AppHandle, WebviewWindow,
};

pub(crate) const FALLBACK_SCHEME: &str = "snack-fallback";
pub(crate) const DESKTOP_SAFE_TOP_PX: u32 = 32;

pub(crate) fn fallback_offline_url(retry_url: &str) -> String {
    let base = if cfg!(windows) {
        format!("http://{FALLBACK_SCHEME}.localhost/offline")
    } else {
        format!("{FALLBACK_SCHEME}://offline")
    };
    if let Ok(mut parsed) = tauri::Url::parse(&base) {
        parsed.query_pairs_mut().append_pair("retry", retry_url);
        return parsed.to_string();
    }
    base
}

pub(crate) fn initialization_script() -> String {
    let platform = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    };
    let safe_top = DESKTOP_SAFE_TOP_PX;

    format!(
        r#"(function () {{
  var safeTop = {safe_top};
  try {{
    Object.defineProperty(window, '__SNACK_DESKTOP_CHROME__', {{
      value: Object.freeze({{ mode: 'integrated', platform: '{platform}', safeTop: safeTop }}),
      configurable: true
    }});
  }} catch (_) {{}}

  function applyChromeRootAttrs() {{
    var root = document.documentElement;
    if (!root) return false;
    root.setAttribute('data-desktop-chrome', 'integrated');
    root.setAttribute('data-desktop-platform', '{platform}');
    if (!root.style.getPropertyValue('--desktop-safe-top')) {{
      root.style.setProperty('--desktop-safe-top', safeTop + 'px');
    }}
    return true;
  }}
  if (!applyChromeRootAttrs()) {{
    document.addEventListener('DOMContentLoaded', applyChromeRootAttrs, {{ once: true }});
  }}

  if ('{platform}' !== 'windows') return;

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
    #[cfg(any(target_os = "macos", windows))]
    {
        crate::app_menu::popup_quick_menu(&app, &window, x, y)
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
    html[data-desktop-platform="macos"] .topbar { padding-left: 84px; }
    body.platform-macos .win-only,
    html[data-desktop-platform="macos"] .win-only { display: none; }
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
    <span class="brand">Snack</span>
    <div class="controls">
      <button class="ctrl-btn" id="btn-menu" title="快捷菜单（切换站点 / 清除缓存 / 后退）">☰</button>
      <button class="ctrl-btn win-only" id="btn-min" title="最小化">—</button>
      <button class="ctrl-btn win-only" id="btn-max" title="最大化/还原">□</button>
      <button class="ctrl-btn close win-only" id="btn-close" title="关闭">×</button>
    </div>
  </div>
  <div class="main">
    <div class="card">
      <h1>页面加载失败</h1>
      <p>当前无法连接到 Snack 服务，请检查网络或尝试切换站点、清除缓存。</p>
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
    document.getElementById('action-retry').onclick = retryNavigation;
    window.addEventListener('online', function () {
      var status = document.getElementById('online-status');
      if (status) status.textContent = '网络已恢复，正在重新连接…';
      setTimeout(retryNavigation, 800);
    });
  </script>
</body>
</html>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialization_script_injects_compact_safe_top_metadata_and_root_attributes() {
        let script = initialization_script();
        assert!(script.contains("safeTop: safeTop"));
        assert!(script.contains("var safeTop = 32;"));
        assert!(script.contains("data-desktop-chrome"));
        assert!(script.contains("data-desktop-platform"));
        assert!(script.contains("--desktop-safe-top"));
    }

    #[test]
    fn fallback_offline_page_uses_compact_32px_topbar_and_macos_inset() {
        assert!(FALLBACK_HTML.contains("height: 32px;"));
        assert!(FALLBACK_HTML.contains("html[data-desktop-platform=\"macos\"] .topbar"));
        assert!(FALLBACK_HTML.contains("data-tauri-drag-region=\"deep\""));
    }
}
