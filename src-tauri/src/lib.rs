mod app_menu;
mod attention;
mod autostart;
mod bridge;
mod chat_video;
mod commands;
mod constants;
mod custom_emoji;
mod desktop_chrome;
mod devtools;
mod download;
mod file_preview;
mod i18n;
mod logging;
mod media_preview;
mod meeting;
mod msgdb;
mod navigation;
mod network_monitor;
#[cfg(target_os = "macos")]
mod macos_notification;
#[cfg(target_os = "windows")]
mod windows_notification;
mod notification_permission;
mod platform;
mod process;
mod record_import;
mod screenshot;
mod site;
mod startup_recovery;
mod system_idle;
mod task_queue;
mod ui_watchdog;
mod web;
mod web_cache;
mod web_runtime_recovery;
mod webview_hardening;
mod window_state;

use app_menu::install_close_to_status_menu;
#[cfg(target_os = "macos")]
use app_menu::setup_macos_status_menu;
#[cfg(any(target_os = "macos", windows))]
use app_menu::setup_navigation_menu;
#[cfg(windows)]
use app_menu::setup_windows_tray;
use navigation::handle_new_window_request;
use tauri::Manager;
use tauri::{webview::PageLoadEvent, WebviewWindowBuilder};
use tauri_plugin_deep_link::DeepLinkExt;
use web::desktop_user_agent;

pub fn run() {
    logging::install_panic_hook();

    #[cfg(target_os = "macos")]
    let notification_plugin = macos_notification::plugin();
    #[cfg(target_os = "windows")]
    let notification_plugin = windows_notification::plugin();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let notification_plugin = tauri_plugin_notification::init();

    tauri::Builder::default()
        // Must be registered first so Windows forwards a deep-link CLI launch to the active app.
        .plugin(tauri_plugin_single_instance::init(|_, _, _| {}))
        .register_uri_scheme_protocol(meeting::overlay::OVERLAY_SCHEME, |ctx, request| {
            meeting::overlay::handle_overlay_request(ctx.app_handle(), ctx.webview_label(), request)
        })
        .register_uri_scheme_protocol(desktop_chrome::FALLBACK_SCHEME, |ctx, request| {
            desktop_chrome::handle_fallback_request(ctx.app_handle(), request)
        })
        .register_uri_scheme_protocol(screenshot::SCREENSHOT_OVERLAY_SCHEME, |ctx, request| {
            screenshot::handle_protocol_request(ctx.app_handle(), ctx.webview_label(), request)
        })
        .register_asynchronous_uri_scheme_protocol(
            media_preview::MEDIA_PREVIEW_SCHEME,
            |ctx, request, responder| {
                let app = ctx.app_handle().clone();
                let webview_label = ctx.webview_label().to_owned();
                tauri::async_runtime::spawn_blocking(move || {
                    let response =
                        media_preview::handle_protocol_request(&app, &webview_label, request);
                    responder.respond(response);
                });
            },
        )
        .register_asynchronous_uri_scheme_protocol(
            msgdb::media::MEDIA_CACHE_SCHEME,
            |ctx, request, responder| {
                let app = ctx.app_handle().clone();
                let webview_label = ctx.webview_label().to_owned();
                tauri::async_runtime::spawn_blocking(move || {
                    let response =
                        msgdb::media::handle_protocol_request(&app, &webview_label, request);
                    responder.respond(response);
                });
            },
        )
        .plugin(notification_plugin)
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    meeting::quick_access::handle_shortcut(app, event.state());
                })
                .build(),
        )
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            bridge::bridge_call,
            bridge::bridge_info,
            bridge::bridge_probe,
            bridge::bridge_update,
            desktop_chrome::open_desktop_quick_menu,
            devtools::open_desktop_devtools,
            commands::delete_downloaded_file,
            navigation::close_image_preview_window,
            media_preview::media_preview_get_state,
            media_preview::media_preview_navigate,
            media_preview::media_preview_download,
            media_preview::media_preview_open_external,
            media_preview::media_preview_close,
            media_preview::media_preview_report_dimensions,
            media_preview::media_preview_add_custom_emoji,
            screenshot::screenshot_get_state,
            screenshot::screenshot_confirm,
            screenshot::screenshot_cancel,
            commands::download_snack_file,
            commands::exit_after_force_update_cancel,
            commands::open_downloaded_file,
            commands::reveal_desktop_log_dir,
            commands::reveal_downloaded_file,
            commands::save_generated_share_image,
            commands::set_desktop_attention,
            commands::write_desktop_log,
            meeting::meeting_cancel_install,
            meeting::meeting_audio_input_active,
            meeting::meeting_sync_calendar_reminder_state,
            meeting::meeting_show_calendar_reminder,
            meeting::meeting_hide_calendar_reminder,
            meeting::meeting_mark_calendar_reminder_handled,
            meeting::meeting_reveal_main_window,
            meeting::meeting_check_permissions,
            meeting::meeting_claim_transcript_asset_upload,
            meeting::meeting_clear_task_records,
            meeting::meeting_prune_recording_audio,
            meeting::meeting_set_record_audio_in_use,
            meeting::meeting_bind_record_note,
            meeting::meeting_read_record_note,
            meeting::meeting_complete_transcript_asset_upload,
            meeting::meeting_delete_transcription_task,
            meeting::meeting_fail_transcript_asset_upload,
            meeting::meeting_get_recording_status,
            meeting::meeting_get_recording_overlay_state,
            meeting::note_overlay::meeting_get_note_overlay_state,
            meeting::note_overlay::meeting_note_overlay_action,
            meeting::note_overlay::meeting_note_overlay_control,
            meeting::meeting_get_snapshot,
            meeting::meeting_choose_storage_directory,
            meeting::meeting_generate_notes,
            meeting::meeting_open_local_file,
            meeting::meeting_open_notes_in_chat,
            meeting::meeting_notify_notes_completed,
            meeting::meeting_notify_note_result,
            meeting::meeting_set_note_notification_handler,
            meeting::meeting_rename_task_record,
            meeting::meeting_mark_transcript_asset_file_uploaded,
            meeting::meeting_install_model,
            meeting::meeting_import_audio,
            meeting::meeting_open_permission_settings,
            meeting::meeting_request_recording_project,
            meeting::meeting_pause_install,
            meeting::meeting_resume_install,
            meeting::meeting_request_permissions,
            meeting::meeting_request_quick_recording,
            meeting::meeting_retry_pipeline,
            meeting::meeting_retry_submit,
            meeting::meeting_retranscribe,
            meeting::meeting_start_recording,
            meeting::meeting_set_inline_recording,
            meeting::meeting_set_notes_activity,
            meeting::meeting_set_recording_auto_notes,
            meeting::meeting_set_recording_file_name,
            meeting::meeting_set_transcript_file_title,
            meeting::meeting_set_recording_paused,
            meeting::meeting_set_recording_project,
            meeting::meeting_set_recording_projects,
            meeting::meeting_set_transcript_project,
            meeting::meeting_set_transcription_paused,
            meeting::meeting_stop_transcription,
            meeting::meeting_stop_recording,
            meeting::meeting_update_settings,
            meeting::meeting_uninstall_model,
            meeting::overlay::dismiss_recording_reminder,
            meeting::overlay::dismiss_overlay,
            meeting::overlay::minimize_overlay,
            meeting::overlay::set_overlay_expanded,
            meeting::overlay::start_recording_from_reminder,
            record_import::claim_pending_record_import,
            record_import::acknowledge_record_import_prefilled
        ])
        .setup(|app| {
            logging::set_panic_log_dir(logging::log_dir(app.handle()));
            i18n::initialize(app.handle()).map_err(std::io::Error::other)?;
            autostart::initialize(app.handle());
            web_cache::apply_pending_reset(app.handle());
            task_queue::initialize(app.handle());
            bridge::initialize(app.handle());
            system_idle::initialize(app.handle());
            msgdb::initialize(app.handle());
            media_preview::initialize(app.handle());
            screenshot::initialize(app.handle());
            record_import::initialize(app.handle()).map_err(std::io::Error::other)?;
            meeting::initialize(app.handle()).map_err(std::io::Error::other)?;
            logging::write_app_log(
                app.handle(),
                "info",
                "tauri",
                "Snack desktop starting",
                Some(&serde_json::json!({
                    "pid": std::process::id(),
                    "version": env!("SNACK_DESKTOP_VERSION"),
                    "platform": env!("SNACK_DESKTOP_PLATFORM"),
                    "arch": env!("SNACK_DESKTOP_ARCH"),
                    "logPath": logging::log_path(app.handle()).to_string_lossy(),
                })),
            );

            #[cfg(target_os = "macos")]
            setup_macos_status_menu(app)?;

            #[cfg(windows)]
            setup_windows_tray(app)?;

            #[cfg(target_os = "macos")]
            setup_navigation_menu(app)?;

            let window_config = app
                .config()
                .app
                .windows
                .first()
                .expect("missing main window config");
            let selected_site = site::selected_site(app.handle(), &window_config.url);
            let mut window_config = window_config.clone();
            window_config.url = site::initial_webview_url(app.handle(), &window_config.url);
            let window_title = if site::site_from_webview_url(&window_config.url).is_some() {
                selected_site.window_title().to_owned()
            } else {
                app.package_info().name.clone()
            };

            let user_agent = desktop_user_agent();
            let devtools_enabled = devtools::is_enabled(app.handle());
            let app_handle = app.handle().clone();
            let page_load_app_handle = app.handle().clone();
            let startup_recovery = startup_recovery::StartupRecovery::for_config(
                &window_config.url,
                &app.config().build,
            );
            let page_load_recovery = startup_recovery.clone();

            let mut window_builder = WebviewWindowBuilder::from_config(app, &window_config)?
                .visible(false)
                .user_agent(&user_agent)
                .devtools(devtools_enabled)
                .zoom_hotkeys_enabled(false)
                .accept_first_mouse(true)
                .initialization_script(web_runtime_recovery::initialization_script())
                .initialization_script(desktop_chrome::initialization_script())
                .initialization_script(devtools::initialization_script(devtools_enabled))
                .initialization_script(
                    "Object.defineProperty(window, 'snackImageWindowV1', { value: true });",
                )
                .on_new_window(move |url, features| {
                    handle_new_window_request(&app_handle, url, features)
                })
                .on_page_load(move |window, payload| {
                    if let Some(recovery) = &page_load_recovery {
                        recovery.log_navigation(&page_load_app_handle, &payload);
                    }
                    if payload.event() == PageLoadEvent::Started {
                        download::clear_inline_downloads(window.label());
                        task_queue::set_inline_download_active(
                            &page_load_app_handle,
                            download::has_active_inline_transfers(),
                        );
                        bridge::notify_update_queue(&page_load_app_handle);
                        navigation::close_image_previews(&page_load_app_handle);
                        media_preview::close_all(&page_load_app_handle);
                        meeting::reset_note_notification_handler();
                        meeting::shortcut_policy::clear_account_binding();
                    }
                    if payload.event() == PageLoadEvent::Finished {
                        #[cfg(target_os = "macos")]
                        desktop_chrome::sync_macos_traffic_lights(&window);
                        #[cfg(any(target_os = "macos", windows))]
                        app_menu::sync_site_after_load(
                            &page_load_app_handle,
                            &window,
                            payload.url(),
                        );
                        record_import::handle_page_load(&page_load_app_handle, &window);
                    }
                });

            #[cfg(target_os = "macos")]
            {
                window_builder = window_builder
                    .title_bar_style(tauri::TitleBarStyle::Overlay)
                    .hidden_title(true);
            }
            #[cfg(windows)]
            {
                window_builder = window_builder.decorations(false);
            }

            let window = window_builder.build()?;
            webview_hardening::apply_main_webview_hardening(&window, devtools_enabled);
            if let Some(recovery) = &startup_recovery {
                recovery.install_native_hooks(app.handle(), &window);
            }
            #[cfg(windows)]
            setup_navigation_menu(app)?;
            window.set_title(&window_title)?;
            #[cfg(target_os = "macos")]
            desktop_chrome::sync_macos_traffic_lights(&window);

            logging::write_app_log(
                app.handle(),
                "info",
                "tauri",
                "Main webview created",
                Some(&serde_json::json!({
                    "userAgent": user_agent,
                    "devtoolsEnabled": devtools_enabled,
                    "url": window.url().map(|url| url.to_string()).unwrap_or_default(),
                })),
            );

            install_close_to_status_menu(&window);

            let app_handle = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                for url in event.urls() {
                    record_import::handle_open_url(&app_handle, &url);
                }
            });

            if let Ok(Some(urls)) = app.deep_link().get_current() {
                for url in urls {
                    record_import::handle_open_url(app.handle(), &url);
                }
            }

            // Start one shared OS network monitor for both startup recovery and runtime webview events.
            let network_monitor = network_monitor::NetworkMonitor::start();
            let startup_net_rx = network_monitor.subscribe();
            let runtime_net_rx = network_monitor.subscribe();
            app.manage(network_monitor);
            network_monitor::start_runtime_bridge(
                app.handle().clone(),
                window.clone(),
                runtime_net_rx,
            );

            // The hidden webview loads while display detection runs, then becomes visible once.
            window_state::restore_track_and_show(app.handle(), &window);
            ui_watchdog::start(app.handle().clone());
            if let Some(recovery) = startup_recovery {
                recovery.start(app.handle().clone(), window, startup_net_rx);
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Snack desktop client")
        .run(|app, event| {
            match &event {
                tauri::RunEvent::ExitRequested { code, .. } => {
                    logging::write_app_log(
                        app,
                        "info",
                        "tauri",
                        "Snack desktop exit requested",
                        Some(&serde_json::json!({
                            "pid": std::process::id(),
                            "code": code,
                        })),
                    );
                    logging::flush();
                }
                tauri::RunEvent::Exit => {
                    logging::write_app_log(
                        app,
                        "info",
                        "tauri",
                        "Snack desktop exiting",
                        Some(&serde_json::json!({
                            "pid": std::process::id(),
                        })),
                    );
                    logging::flush();
                }
                _ => {}
            }
            #[cfg(target_os = "macos")]
            match event {
                tauri::RunEvent::Reopen {
                    has_visible_windows,
                    ..
                } => {
                    logging::write_app_log(
                        app,
                        "info",
                        "tauri",
                        "Snack desktop reopened",
                        Some(&serde_json::json!({
                            "pid": std::process::id(),
                            "hasVisibleWindows": has_visible_windows,
                        })),
                    );
                    notification_permission::invalidate_cache();
                    // A visible recording overlay must never prevent a Dock click from restoring
                    // the main window. Restoring keeps the user's current route unchanged.
                    app_menu::show_main_window(app);
                }
                tauri::RunEvent::WindowEvent {
                    label,
                    event: tauri::WindowEvent::Resized(_),
                    ..
                } if label == "main" => {
                    if let Some(main_window) = app.get_webview_window("main") {
                        desktop_chrome::sync_macos_traffic_lights(&main_window);
                    }
                }
                tauri::RunEvent::WindowEvent {
                    label,
                    event: tauri::WindowEvent::Focused(focused),
                    ..
                } => {
                    if focused {
                        notification_permission::invalidate_cache();
                    }
                    if label == "main" {
                        if let Some(main_window) = app.get_webview_window("main") {
                            desktop_chrome::sync_macos_traffic_lights(&main_window);
                        }
                    }
                }
                _ => {}
            }
        });
}
