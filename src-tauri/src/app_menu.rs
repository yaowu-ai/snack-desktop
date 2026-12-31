#[cfg(windows)]
use std::sync::atomic::AtomicBool;
#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use std::time::Duration;

use crate::i18n::{self, t, Locale};
use tauri::{AppHandle, Manager, WebviewWindow};

#[cfg(any(target_os = "macos", windows))]
struct LocalizedMenuState(std::sync::Mutex<Option<Locale>>);

#[cfg(windows)]
use crate::attention::DesktopAttentionState;
#[cfg(windows)]
use crate::constants::TRAY_ATTENTION_ICON;
#[cfg(target_os = "macos")]
use crate::constants::NAVIGATION_MENU_ID;
#[cfg(any(target_os = "macos", windows))]
use crate::constants::{
    ABOUT_ICON, HELP_MENU_CLEAR_CACHE_ID, NAVIGATION_MENU_BACK_ID,
    TRAY_DEFAULT_ICON, TRAY_ID, TRAY_MENU_MEETING_ID, TRAY_MENU_QUIT_ID, TRAY_MENU_SHOW_ID,
};
#[cfg(any(target_os = "macos", windows))]
use crate::navigation::navigate_back;

#[cfg(any(target_os = "macos", windows))]
fn navigation_back_accelerator() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd+["
    } else {
        "Alt+Left"
    }
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn setup_navigation_menu(app: &mut tauri::App) -> tauri::Result<()> {
    app.manage(LocalizedMenuState(std::sync::Mutex::new(None)));
    #[cfg(target_os = "macos")]
    install_application_menu(app.handle()).map(|_| ())?;
    Ok(())
}

#[cfg(any(target_os = "macos", windows))]
fn install_application_menu(app: &AppHandle) -> tauri::Result<bool> {
    let locale = i18n::snapshot(app).locale;
    let state = app.state::<LocalizedMenuState>();
    let mut installed_locale = state.0.lock().unwrap_or_else(|error| error.into_inner());
    if *installed_locale == Some(locale) {
        return Ok(false);
    }

    // On Windows, the main window is borderless (decorations: false) with an integrated
    // quick-menu button next to the minimize button, so we do NOT attach a native menu bar.
    #[cfg(target_os = "macos")]
    {
        let menu = default_app_menu(app)?;
        crate::logging::write_app_log(
            app,
            "info",
            "app-menu",
            "Installing simplified macOS application menu",
            Some(&serde_json::json!({ "previousLocale": *installed_locale, "locale": locale })),
        );
        app.set_menu(menu)?;
    }

    *installed_locale = Some(locale);
    Ok(true)
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn popup_quick_menu(
    app: &AppHandle,
    window: &WebviewWindow,
    x: Option<f64>,
    y: Option<f64>,
) -> Result<(), String> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};

    let selected_site = current_effective_site(app);
    let site_menu = build_site_menu(app, Some(selected_site)).map_err(|e| e.to_string())?;
    let clear_cache = MenuItem::with_id(
        app,
        HELP_MENU_CLEAR_CACHE_ID,
        t(app, "desktop.clearCache"),
        true,
        None::<&str>,
    )
    .map_err(|e| e.to_string())?;
    let back = MenuItem::with_id(
        app,
        NAVIGATION_MENU_BACK_ID,
        t(app, "desktop.back"),
        true,
        Some(navigation_back_accelerator()),
    )
    .map_err(|e| e.to_string())?;
    let sep = PredefinedMenuItem::separator(app).map_err(|e| e.to_string())?;

    let menu = Menu::with_items(app, &[&site_menu, &sep, &clear_cache, &back])
        .map_err(|e| e.to_string())?;

    if let (Some(px), Some(py)) = (x, y) {
        window
            .popup_menu_at(&menu, tauri::LogicalPosition::new(px, py))
            .map_err(|e| e.to_string())
    } else {
        window.popup_menu(&menu).map_err(|e| e.to_string())
    }
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn list_site_options(app: &AppHandle) -> serde_json::Value {
    let locale = i18n::snapshot(app).locale;
    let current = current_effective_site(app);
    let can_switch = site_switch_block_reason(app).is_none();
    let sites: Vec<serde_json::Value> = crate::site::SiteKey::ALL
        .into_iter()
        .map(|site| {
            let key = match site {
                crate::site::SiteKey::Yaowu => "yaowu",
                crate::site::SiteKey::Jifuwu => "jifuwu",
                crate::site::SiteKey::Mechlink => "mechlink",
            };
            serde_json::json!({
                "key": key,
                "label": site_display_name(locale, site),
                "url": site.homepage_url().as_str(),
                "current": site == current,
            })
        })
        .collect();
    let current_key = match current {
        crate::site::SiteKey::Yaowu => "yaowu",
        crate::site::SiteKey::Jifuwu => "jifuwu",
        crate::site::SiteKey::Mechlink => "mechlink",
    };
    serde_json::json!({
        "sites": sites,
        "currentKey": current_key,
        "canSwitch": can_switch,
    })
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn trigger_site_selection(app: &AppHandle, site: crate::site::SiteKey) {
    handle_site_selection(app, site);
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn trigger_clear_cache(app: &AppHandle) {
    handle_clear_cache(app);
}

#[cfg(any(target_os = "macos", windows))]
fn current_effective_site(app: &AppHandle) -> crate::site::SiteKey {
    app.get_webview_window("main")
        .and_then(|window| window.url().ok())
        .and_then(|url| crate::site::SiteKey::from_url(&url))
        .unwrap_or_else(|| {
            app.config()
                .app
                .windows
                .first()
                .map(|config| crate::site::selected_site(app, &config.url))
                .unwrap_or_default()
        })
}

#[cfg(any(target_os = "macos", windows))]
fn build_site_menu(
    app: &AppHandle,
    selected: Option<crate::site::SiteKey>,
) -> tauri::Result<tauri::menu::Submenu<tauri::Wry>> {
    use tauri::menu::{CheckMenuItem, Submenu};

    let items = crate::site::SiteKey::ALL
        .into_iter()
        .map(|site| {
            let is_selected = Some(site) == selected;
            CheckMenuItem::with_id(
                app,
                site.menu_id(),
                site_display_name(i18n::snapshot(app).locale, site),
                true,
                is_selected,
                None::<&str>,
            )
        })
        .collect::<tauri::Result<Vec<_>>>()?;
    let item_refs = items
        .iter()
        .map(|item| item as &dyn tauri::menu::IsMenuItem<tauri::Wry>)
        .collect::<Vec<_>>();
    Submenu::with_id_and_items(
        app,
        crate::site::SITE_MENU_ID,
        t(app, "desktop.site"),
        true,
        &item_refs,
    )
}

#[cfg(target_os = "macos")]
fn default_app_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};

    let package_name = app.package_info().name.clone();
    let selected_site = current_effective_site(app);
    let site_menu = build_site_menu(app, Some(selected_site))?;
    let clear_cache = MenuItem::with_id(
        app,
        HELP_MENU_CLEAR_CACHE_ID,
        t(app, "desktop.clearCache"),
        true,
        None::<&str>,
    )?;
    let back = MenuItem::with_id(
        app,
        NAVIGATION_MENU_BACK_ID,
        t(app, "desktop.back"),
        true,
        Some(navigation_back_accelerator()),
    )?;

    // Simplified macOS menu bar: App (includes Cmd+W close_window) + Edit (required for Cmd+C/V/X/A) + consolidated actions
    Menu::with_items(
        app,
        &[
            &Submenu::with_items(
                app,
                package_name,
                true,
                &[
                    &PredefinedMenuItem::about(
                        app,
                        Some(&t(app, "desktop.about")),
                        Some(about_metadata(app)),
                    )?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::hide(app, Some(&t(app, "desktop.hide")))?,
                    &PredefinedMenuItem::hide_others(app, Some(&t(app, "desktop.hideOthers")))?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::close_window(app, Some(&t(app, "desktop.closeWindow")))?,
                    &PredefinedMenuItem::quit(app, Some(&t(app, "desktop.quit")))?,
                ],
            )?,
            &Submenu::with_items(
                app,
                t(app, "desktop.edit"),
                true,
                &[
                    &PredefinedMenuItem::undo(app, Some(&t(app, "desktop.undo")))?,
                    &PredefinedMenuItem::redo(app, Some(&t(app, "desktop.redo")))?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::cut(app, Some(&t(app, "desktop.cut")))?,
                    &PredefinedMenuItem::copy(app, Some(&t(app, "desktop.copy")))?,
                    &PredefinedMenuItem::paste(app, Some(&t(app, "desktop.paste")))?,
                    &PredefinedMenuItem::select_all(app, Some(&t(app, "desktop.selectAll")))?,
                ],
            )?,
            &Submenu::with_id_and_items(
                app,
                NAVIGATION_MENU_ID,
                t(app, "desktop.navigation"),
                true,
                &[
                    &site_menu,
                    &PredefinedMenuItem::separator(app)?,
                    &clear_cache,
                    &back,
                ],
            )?,
        ],
    )
}

#[cfg(windows)]
pub(crate) fn setup_windows_tray(app: &mut tauri::App) -> tauri::Result<()> {
    use tauri::tray::TrayIconBuilder;

    let attention_state = Arc::new(DesktopAttentionState {
        active: AtomicBool::new(false),
    });
    app.manage(attention_state.clone());

    let menu = build_status_menu(app.handle())?;

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(TRAY_DEFAULT_ICON)
        .tooltip("Snack")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if should_show_main_window_on_tray_event(&event) {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;

    register_status_menu_events(app);

    let handle = app.handle().clone();
    std::thread::spawn(move || {
        let mut attention_frame = false;
        loop {
            std::thread::sleep(Duration::from_millis(400));
            let active = attention_state
                .active
                .load(std::sync::atomic::Ordering::Relaxed);
            let Some(tray) = handle.tray_by_id(TRAY_ID) else {
                continue;
            };
            if active {
                attention_frame = !attention_frame;
                let icon = if attention_frame {
                    TRAY_ATTENTION_ICON
                } else {
                    TRAY_DEFAULT_ICON
                };
                let _ = tray.set_icon(Some(icon));
            } else if attention_frame {
                attention_frame = false;
                let _ = tray.set_icon(Some(TRAY_DEFAULT_ICON));
            }
        }
    });

    Ok(())
}

#[cfg(any(target_os = "macos", windows))]
fn should_show_main_window_on_tray_event(event: &tauri::tray::TrayIconEvent) -> bool {
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};

    matches!(
        event,
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        }
    )
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn show_main_window(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    let _ = app.show();
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        crate::window_state::recover_if_unreachable(&window);
        let _ = window.set_focus();
    }
}

#[cfg(any(target_os = "macos", windows))]
fn register_status_menu_events(app: &mut tauri::App) {
    app.on_menu_event(|app, event| {
        log_menu_event(app, event.id().as_ref());
        match event.id().as_ref() {
            NAVIGATION_MENU_BACK_ID => {
                if let Some(window) = app.get_webview_window("main") {
                    navigate_back(&window);
                }
            }
            HELP_MENU_CLEAR_CACHE_ID => handle_clear_cache(app),
            TRAY_MENU_SHOW_ID => show_main_window(app),
            TRAY_MENU_MEETING_ID => crate::meeting::quick_access::request_quick_recording(app),
            TRAY_MENU_QUIT_ID => app.exit(0),
            id => {
                if let Some(site) = crate::site::SiteKey::from_menu_id(id) {
                    handle_site_selection(app, site);
                }
            }
        }
    });
}

#[cfg(any(target_os = "macos", windows))]
fn log_menu_event(app: &AppHandle, id: &str) {
    let Some(window) = app.get_webview_window("main") else {
        crate::logging::write_app_log(
            app,
            "info",
            "app-menu",
            "Native menu event without main window",
            Some(&serde_json::json!({ "id": id })),
        );
        return;
    };

    crate::logging::write_app_log(
        app,
        "info",
        "app-menu",
        "Native menu event",
        Some(&window_geometry(&window, id)),
    );
}

#[cfg(any(target_os = "macos", windows))]
fn window_geometry(window: &WebviewWindow, source: &str) -> serde_json::Value {
    serde_json::json!({
        "source": source,
        "label": window.label(),
        "focused": window.is_focused().ok(),
        "minimized": window.is_minimized().ok(),
        "maximized": window.is_maximized().ok(),
        "fullscreen": window.is_fullscreen().ok(),
        "outerPosition": window.outer_position().ok().map(|position| serde_json::json!({ "x": position.x, "y": position.y })),
        "outerSize": window.outer_size().ok().map(|size| serde_json::json!({ "width": size.width, "height": size.height })),
        "innerSize": window.inner_size().ok().map(|size| serde_json::json!({ "width": size.width, "height": size.height })),
        "scaleFactor": window.scale_factor().ok(),
    })
}

#[cfg(any(target_os = "macos", windows))]
fn handle_site_selection(app: &AppHandle, site: crate::site::SiteKey) {
    let Some(window) = app.get_webview_window("main") else {
        restore_site_menu_selection(app, Some(crate::site::load_site(app)));
        return;
    };
    let current = window
        .url()
        .ok()
        .and_then(|url| crate::site::SiteKey::from_url(&url));
    let selected = current.or_else(|| Some(crate::site::load_site(app)));
    if current == Some(site) {
        restore_site_menu_selection(app, selected);
        show_main_window(app);
        return;
    }
    if let Some(reason) = site_switch_block_reason(app) {
        restore_site_menu_selection(app, selected);
        show_site_switch_message(app, &t(app, "desktop.switchUnavailable"), &reason);
        return;
    }

    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        if !confirm_site_switch(&app_handle, site).await {
            restore_site_menu_selection(&app_handle, selected);
            return;
        }
        if let Some(reason) = site_switch_block_reason(&app_handle) {
            restore_site_menu_selection(&app_handle, selected);
            show_site_switch_message_async(
                &app_handle,
                &t(&app_handle, "desktop.switchUnavailable"),
                &reason,
            )
            .await;
            return;
        }
        if let Err(error) = switch_site(&window, site) {
            restore_site_menu_selection(&app_handle, selected);
            log_site_switch_failure(&app_handle, site, &error);
            show_site_switch_message_async(
                &app_handle,
                &t(&app_handle, "desktop.switchFailed"),
                &t(&app_handle, "desktop.retry"),
            )
            .await;
            return;
        }
        restore_site_menu_selection(&app_handle, selected);
        show_main_window(&app_handle);
    });
}

#[cfg(any(target_os = "macos", windows))]
fn site_switch_block_reason(app: &AppHandle) -> Option<String> {
    crate::meeting::site_switch_block_reason(app).or_else(|| {
        crate::record_import::has_pending_automatic_notes(app)
            .then(|| t(app, "desktop.notesPending"))
    })
}

#[cfg(any(target_os = "macos", windows))]
async fn confirm_site_switch(app: &AppHandle, site: crate::site::SiteKey) -> bool {
    use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult, MessageLevel};

    crate::logging::write_app_log(
        app,
        "info",
        "app-menu",
        "Native modal dialog opened",
        Some(&serde_json::json!({ "dialog": "confirm_site_switch", "site": site.menu_id() })),
    );
    let result = AsyncMessageDialog::new()
        .set_level(MessageLevel::Info)
        .set_title(site_switch_confirmation_title(
            site,
            i18n::snapshot(app).locale,
        ))
        .set_description(site_switch_confirmation_description(
            i18n::snapshot(app).locale,
        ))
        .set_buttons(MessageButtons::OkCancelCustom(
            t(app, "desktop.switchAction"),
            t(app, "desktop.cancel"),
        ))
        .show()
        .await;
    let confirmed = matches!(result, MessageDialogResult::Ok)
        || matches!(result, MessageDialogResult::Custom(ref label) if label == &t(app, "desktop.switchAction"));
    crate::logging::write_app_log(
        app,
        "info",
        "app-menu",
        "Native modal dialog closed",
        Some(&serde_json::json!({ "dialog": "confirm_site_switch", "confirmed": confirmed })),
    );
    confirmed
}

#[cfg(any(target_os = "macos", windows))]
fn site_switch_confirmation_title(site: crate::site::SiteKey, locale: Locale) -> String {
    let values =
        std::collections::HashMap::from([("site".to_string(), site_display_name(locale, site))]);
    strfmt::strfmt(&i18n::text(locale, locale, "desktop.switchTitle"), &values)
        .unwrap_or_else(|_| i18n::text(locale, locale, "common.unavailable"))
}

#[cfg(any(target_os = "macos", windows))]
fn site_switch_confirmation_description(locale: Locale) -> String {
    i18n::text(locale, locale, "desktop.switchDescription")
}

#[cfg(any(target_os = "macos", windows))]
fn switch_site(window: &WebviewWindow, site: crate::site::SiteKey) -> Result<(), String> {
    window
        .navigate(site.homepage_url())
        .map_err(|error| error.to_string())
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn sync_site_after_load(
    app: &AppHandle,
    window: &WebviewWindow,
    loaded_url: &tauri::Url,
) {
    let Some(site) = crate::site::SiteKey::from_url(loaded_url) else {
        return;
    };
    if crate::site::load_site(app) != site {
        if let Err(error) = crate::site::save_site(app, site) {
            log_site_switch_failure(app, site, &error);
        }
    }
    restore_site_menu_selection(app, Some(site));
    if let Err(error) = window.set_title(site.window_title()) {
        log_site_switch_failure(app, site, &error.to_string());
    }
}

#[cfg(any(target_os = "macos", windows))]
fn about_metadata(app: &AppHandle) -> tauri::menu::AboutMetadata<'static> {
    let package_info = app.package_info();
    let config = app.config();

    tauri::menu::AboutMetadata {
        name: Some(package_info.name.clone()),
        version: Some(package_info.version.to_string()),
        copyright: config.bundle.copyright.clone(),
        authors: config
            .bundle
            .publisher
            .clone()
            .map(|publisher| vec![publisher]),
        icon: Some(ABOUT_ICON),
        ..Default::default()
    }
}

#[cfg(any(target_os = "macos", windows))]
fn restore_site_menu_selection(app: &AppHandle, selected: Option<crate::site::SiteKey>) {
    #[cfg(target_os = "macos")]
    {
        let Some(menu) = app.menu() else {
            return;
        };
        let site_menu = menu
            .get(crate::site::SITE_MENU_ID)
            .and_then(|item| item.as_submenu().cloned())
            .or_else(|| {
                menu.get(NAVIGATION_MENU_ID)
                    .and_then(|item| item.as_submenu().cloned())
                    .and_then(|nav| nav.get(crate::site::SITE_MENU_ID))
                    .and_then(|item| item.as_submenu().cloned())
            });
        let Some(site_menu) = site_menu else {
            return;
        };
        for site in crate::site::SiteKey::ALL {
            let Some(item) = site_menu.get(site.menu_id()) else {
                continue;
            };
            if let Some(item) = item.as_check_menuitem() {
                let is_selected = selected == Some(site);
                let _ = item.set_checked(is_selected);
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = selected;
        if let Some(tray) = app.tray_by_id(TRAY_ID) {
            if let Ok(menu) = build_status_menu(app) {
                let _ = tray.set_menu(Some(menu));
            }
        }
    }
}

#[cfg(any(target_os = "macos", windows))]
fn show_site_switch_message(app: &AppHandle, title: &str, description: &str) {
    let app_handle = app.clone();
    let title = title.to_string();
    let description = description.to_string();
    tauri::async_runtime::spawn(async move {
        show_site_switch_message_async(&app_handle, &title, &description).await;
    });
}

#[cfg(any(target_os = "macos", windows))]
async fn show_site_switch_message_async(app: &AppHandle, title: &str, description: &str) {
    crate::logging::write_app_log(
        app,
        "info",
        "app-menu",
        "Native modal dialog opened",
        Some(&serde_json::json!({ "dialog": "site_switch_message" })),
    );
    let _ = rfd::AsyncMessageDialog::new()
        .set_level(rfd::MessageLevel::Info)
        .set_title(title)
        .set_description(description)
        .set_buttons(rfd::MessageButtons::OkCustom(t(app, "desktop.acknowledge")))
        .show()
        .await;
    crate::logging::write_app_log(
        app,
        "info",
        "app-menu",
        "Native modal dialog closed",
        Some(&serde_json::json!({ "dialog": "site_switch_message" })),
    );
}

#[cfg(any(target_os = "macos", windows))]
fn handle_clear_cache(app: &AppHandle) {
    if let Some(reason) = cache_reset_block_reason(app) {
        show_site_switch_message(app, &t(app, "desktop.clearCacheUnavailable"), &reason);
        return;
    }
    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(mode) = confirm_clear_cache(&app_handle).await else {
            return;
        };
        if let Some(reason) = cache_reset_block_reason(&app_handle) {
            show_site_switch_message_async(
                &app_handle,
                &t(&app_handle, "desktop.clearCacheUnavailable"),
                &reason,
            )
            .await;
            return;
        }
        if let Err(error) = crate::web_cache::schedule_reset(&app_handle, "help-menu", mode) {
            crate::logging::write_app_log(
                &app_handle,
                "warn",
                "web-cache",
                "Failed to schedule web cache reset",
                Some(&serde_json::json!({ "reason": error, "mode": mode })),
            );
            show_site_switch_message_async(
                &app_handle,
                &t(&app_handle, "desktop.clearCacheFailed"),
                &t(&app_handle, "desktop.retry"),
            )
            .await;
            return;
        }
        crate::download::clear_inline_downloads("main");
        crate::navigation::close_image_previews(&app_handle);
        crate::media_preview::close_all(&app_handle);
        if mode == crate::web_cache::ClearCacheMode::All {
            if let Some(window) = app_handle.get_webview_window("main") {
                if let Err(error) = window.clear_all_browsing_data() {
                    crate::logging::write_app_log(
                        &app_handle,
                        "warn",
                        "web-cache",
                        "Could not clear live webview browsing data before restart",
                        Some(&serde_json::json!({ "reason": error.to_string() })),
                    );
                }
            }
        }
        app_handle.request_restart();
    });
}

#[cfg(any(target_os = "macos", windows))]
fn cache_reset_block_reason(app: &AppHandle) -> Option<String> {
    crate::meeting::cache_reset_block_reason(app).or_else(|| {
        crate::record_import::has_pending_automatic_notes(app)
            .then(|| t(app, "desktop.clearCacheNotesBlocked"))
    })
}

#[cfg(any(target_os = "macos", windows))]
async fn confirm_clear_cache(app: &AppHandle) -> Option<crate::web_cache::ClearCacheMode> {
    use rfd::{AsyncMessageDialog, MessageButtons, MessageLevel};

    crate::logging::write_app_log(
        app,
        "info",
        "app-menu",
        "Native modal dialog opened",
        Some(&serde_json::json!({ "dialog": "confirm_clear_cache" })),
    );
    let locale = i18n::snapshot(app).locale;
    let preserve_action = clear_cache_preserve_login_action(locale);
    let all_action = clear_cache_all_action(locale);
    let cancel_action = t(app, "desktop.cancel");
    let result = AsyncMessageDialog::new()
        .set_level(MessageLevel::Warning)
        .set_title(clear_cache_confirmation_title(locale))
        .set_description(clear_cache_confirmation_description(locale))
        .set_buttons(MessageButtons::YesNoCancelCustom(
            preserve_action.clone(),
            all_action.clone(),
            cancel_action,
        ))
        .show()
        .await;
    let mode = map_clear_cache_dialog_result(&result, &preserve_action, &all_action);
    crate::logging::write_app_log(
        app,
        "info",
        "app-menu",
        "Native modal dialog closed",
        Some(&serde_json::json!({ "dialog": "confirm_clear_cache", "selected": mode.is_some() })),
    );
    mode
}

#[cfg(any(target_os = "macos", windows))]
fn map_clear_cache_dialog_result(
    result: &rfd::MessageDialogResult,
    preserve_action: &str,
    all_action: &str,
) -> Option<crate::web_cache::ClearCacheMode> {
    use rfd::MessageDialogResult;

    match result {
        MessageDialogResult::Yes => Some(crate::web_cache::ClearCacheMode::PreserveLogin),
        MessageDialogResult::No => Some(crate::web_cache::ClearCacheMode::All),
        MessageDialogResult::Custom(label) if label == preserve_action => {
            Some(crate::web_cache::ClearCacheMode::PreserveLogin)
        }
        MessageDialogResult::Custom(label) if label == all_action => {
            Some(crate::web_cache::ClearCacheMode::All)
        }
        _ => None,
    }
}

#[cfg(any(target_os = "macos", windows))]
fn clear_cache_confirmation_title(locale: Locale) -> String {
    i18n::text(locale, locale, "desktop.clearCacheTitle")
}

#[cfg(any(target_os = "macos", windows))]
fn clear_cache_confirmation_description(locale: Locale) -> String {
    i18n::text(locale, locale, "desktop.clearCacheDescription")
}

#[cfg(any(target_os = "macos", windows))]
fn clear_cache_preserve_login_action(locale: Locale) -> String {
    i18n::text(locale, locale, "desktop.clearCachePreserveLoginAction")
}

#[cfg(any(target_os = "macos", windows))]
fn clear_cache_all_action(locale: Locale) -> String {
    i18n::text(locale, locale, "desktop.clearCacheAllAction")
}

#[cfg(any(target_os = "macos", windows))]
fn log_site_switch_failure(app: &AppHandle, site: crate::site::SiteKey, error: &str) {
    crate::logging::write_app_log(
        app,
        "warn",
        "site-switch",
        "Snack site switch failed",
        Some(&serde_json::json!({ "site": site.menu_id(), "reason": error })),
    );
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn install_close_to_status_menu(window: &WebviewWindow) {
    let close_window = window.clone();
    window.on_window_event(move |event| {
        #[cfg(windows)]
        if matches!(
            event,
            tauri::WindowEvent::Focused(_)
                | tauri::WindowEvent::Moved(_)
                | tauri::WindowEvent::Resized(_)
                | tauri::WindowEvent::ScaleFactorChanged { .. }
                | tauri::WindowEvent::CloseRequested { .. }
        ) {
            let event_name = match event {
                tauri::WindowEvent::Focused(_) => "focused",
                tauri::WindowEvent::Moved(_) => "moved",
                tauri::WindowEvent::Resized(_) => "resized",
                tauri::WindowEvent::ScaleFactorChanged { .. } => "scale-factor-changed",
                tauri::WindowEvent::CloseRequested { .. } => "close-requested",
                _ => unreachable!(),
            };
            crate::logging::write_app_log(
                &close_window.app_handle(),
                "info",
                "window-diagnostics",
                "Main window event",
                Some(&window_geometry(&close_window, event_name)),
            );
        }
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = close_window.hide();
        }
    });
}

#[cfg(not(any(target_os = "macos", windows)))]
pub(crate) fn install_close_to_status_menu(_window: &WebviewWindow) {}

#[cfg(target_os = "macos")]
pub(crate) fn setup_macos_status_menu(app: &mut tauri::App) -> tauri::Result<()> {
    use tauri::tray::TrayIconBuilder;

    let menu = build_status_menu(app.handle())?;

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(TRAY_DEFAULT_ICON)
        .icon_as_template(true)
        .tooltip("Snack")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if should_show_main_window_on_tray_event(&event) {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;

    register_status_menu_events(app);

    Ok(())
}

#[cfg(test)]
#[cfg(any(target_os = "macos", windows))]
mod tests {
    use super::{
        clear_cache_all_action, clear_cache_confirmation_description,
        clear_cache_confirmation_title, clear_cache_preserve_login_action,
        map_clear_cache_dialog_result, should_show_main_window_on_tray_event,
        site_switch_confirmation_description, site_switch_confirmation_title,
    };
    use crate::site::SiteKey;
    use crate::web_cache::ClearCacheMode;
    use rfd::MessageDialogResult;
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent, TrayIconId};
    use tauri::{PhysicalPosition, PhysicalSize, Position, Rect, Size};

    #[test]
    fn tray_left_click_shows_main_window_and_right_click_does_not() {
        let id = TrayIconId::new("main-tray");
        let position = PhysicalPosition::new(0.0, 0.0);
        let rect = Rect {
            position: Position::Physical(PhysicalPosition::new(0, 0)),
            size: Size::Physical(PhysicalSize::new(22, 22)),
        };

        assert!(should_show_main_window_on_tray_event(&TrayIconEvent::Click {
            id: id.clone(),
            position,
            rect,
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
        }));
        assert!(should_show_main_window_on_tray_event(&TrayIconEvent::DoubleClick {
            id: id.clone(),
            position,
            rect,
            button: MouseButton::Left,
        }));
        assert!(!should_show_main_window_on_tray_event(&TrayIconEvent::Click {
            id: id.clone(),
            position,
            rect,
            button: MouseButton::Left,
            button_state: MouseButtonState::Down,
        }));
        assert!(!should_show_main_window_on_tray_event(&TrayIconEvent::Click {
            id,
            position,
            rect,
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
        }));
    }

    #[test]
    fn site_switch_confirmation_uses_the_target_site_name() {
        assert_eq!(
            site_switch_confirmation_title(SiteKey::Yaowu, crate::i18n::Locale::Zh),
            "是否切换到要务？"
        );
        assert_eq!(
            site_switch_confirmation_title(SiteKey::Jifuwu, crate::i18n::Locale::Zh),
            "是否切换到即服务？"
        );
        assert_eq!(
            site_switch_confirmation_description(crate::i18n::Locale::Zh),
            "目标站点未登录时需要登录，当前页面未保存的内容可能丢失。"
        );
    }

    #[test]
    fn clear_cache_confirmation_explains_both_modes_and_maps_results() {
        let locale = crate::i18n::Locale::Zh;
        assert_eq!(clear_cache_confirmation_title(locale), "选择清除缓存方式");
        let description = clear_cache_confirmation_description(locale);
        assert!(description.contains("清除缓存（保留登录）"));
        assert!(description.contains("清除全部缓存"));
        assert!(description.contains("本地会议录音与站点设置不受影响"));

        let preserve = clear_cache_preserve_login_action(locale);
        let all = clear_cache_all_action(locale);
        assert_eq!(preserve, "清除缓存（保留登录）");
        assert_eq!(all, "清除全部缓存");

        assert_eq!(
            map_clear_cache_dialog_result(&MessageDialogResult::Yes, &preserve, &all),
            Some(ClearCacheMode::PreserveLogin)
        );
        assert_eq!(
            map_clear_cache_dialog_result(&MessageDialogResult::No, &preserve, &all),
            Some(ClearCacheMode::All)
        );
        assert_eq!(
            map_clear_cache_dialog_result(
                &MessageDialogResult::Custom(preserve.clone()),
                &preserve,
                &all
            ),
            Some(ClearCacheMode::PreserveLogin)
        );
        assert_eq!(
            map_clear_cache_dialog_result(
                &MessageDialogResult::Custom(all.clone()),
                &preserve,
                &all
            ),
            Some(ClearCacheMode::All)
        );
        assert_eq!(
            map_clear_cache_dialog_result(&MessageDialogResult::Cancel, &preserve, &all),
            None
        );
    }
}

#[cfg(any(target_os = "macos", windows))]
fn build_status_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    let show = MenuItem::with_id(
        app,
        TRAY_MENU_SHOW_ID,
        t(app, "desktop.show"),
        true,
        None::<&str>,
    )?;
    let meeting = MenuItem::with_id(
        app,
        TRAY_MENU_MEETING_ID,
        t(app, "desktop.meeting"),
        true,
        None::<&str>,
    )?;
    let about = PredefinedMenuItem::about(
        app,
        Some(&t(app, "desktop.about")),
        Some(about_metadata(app)),
    )?;
    let quit = MenuItem::with_id(
        app,
        TRAY_MENU_QUIT_ID,
        t(app, "desktop.quit"),
        true,
        None::<&str>,
    )?;
    #[cfg(windows)]
    let menu = {
        let selected_site = current_effective_site(app);
        let site_menu = build_site_menu(app, Some(selected_site))?;
        let clear_cache = MenuItem::with_id(
            app,
            HELP_MENU_CLEAR_CACHE_ID,
            t(app, "desktop.clearCache"),
            true,
            None::<&str>,
        )?;
        let back = MenuItem::with_id(
            app,
            NAVIGATION_MENU_BACK_ID,
            t(app, "desktop.back"),
            true,
            None::<&str>,
        )?;
        Menu::with_items(
            app,
            &[
                &show,
                &meeting,
                &PredefinedMenuItem::separator(app)?,
                &site_menu,
                &clear_cache,
                &back,
                &PredefinedMenuItem::separator(app)?,
                &about,
                &PredefinedMenuItem::separator(app)?,
                &quit,
            ],
        )?
    };
    #[cfg(not(windows))]
    let menu = Menu::with_items(
        app,
        &[
            &show,
            &meeting,
            &PredefinedMenuItem::separator(app)?,
            &about,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;

    Ok(menu)
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn refresh_localized_menus(app: &AppHandle) -> tauri::Result<()> {
    if !install_application_menu(app)? {
        return Ok(());
    }
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        tray.set_menu(Some(build_status_menu(app)?))?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
pub(crate) fn refresh_localized_menus(_app: &AppHandle) -> tauri::Result<()> {
    Ok(())
}

fn site_display_name(locale: Locale, site: crate::site::SiteKey) -> String {
    let key = match site {
        crate::site::SiteKey::Yaowu => "desktop.siteYaowu",
        crate::site::SiteKey::Jifuwu => "desktop.siteJifuwu",
        crate::site::SiteKey::Mechlink => "desktop.siteMechlink",
    };
    i18n::text(locale, locale, key)
}
