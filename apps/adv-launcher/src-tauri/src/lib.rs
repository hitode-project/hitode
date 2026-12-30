//! The player frontend: a Tauri window whose webview draws the game library
//! and, while a game runs, a transparent in-game overlay above the native game
//! view that adv-shell presents into.
#[cfg(target_os = "android")]
pub mod android;
#[cfg(any(windows, target_os = "macos", target_os = "android"))]
mod anki;
#[cfg(any(target_os = "macos", test))]
mod close;
#[cfg(windows)]
mod companion_sync;
mod cover_upscale;
mod covers;
mod credentials;
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
mod ctrl_lock;
#[cfg(any(windows, target_os = "macos", target_os = "android", target_os = "ios"))]
mod dictionary;
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
mod distribution;
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
mod drive;
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
#[cfg_attr(target_os = "android", path = "game_android.rs")]
#[cfg_attr(target_os = "ios", path = "game_ios.rs")]
mod game;
mod game_storage;
#[cfg(windows)]
mod game_windows;
#[cfg(not(windows))]
mod gamepad;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod gamepad_apple;
#[cfg(any(desktop, mobile))]
mod haptics;
#[cfg(target_os = "ios")]
mod jit_ios;
mod library;
#[cfg(desktop)]
mod menu;
mod metadata;
#[cfg(mobile)]
mod mobile_view;
#[cfg(not(windows))]
mod network;
#[cfg(not(windows))]
pub mod overlay;
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
mod play;
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
mod radial;
#[cfg(not(windows))]
mod redist;
#[cfg(target_os = "ios")]
mod remote_pairing;
mod report;
mod save_archive;
mod save_sets;
mod save_sync;
mod saves;
mod screenshot;
#[cfg(any(desktop, mobile))]
mod settings;
mod sharing;
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
mod subtitle_menu;
mod sync_cloud;
mod sync_lan;
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
mod translation;
mod update;

use serde::Serialize;
#[cfg(target_os = "macos")]
mod chrome;
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
use game::{post_text, start_game, stop_game};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HostInfo {
    platform: &'static str,
    version: &'static str,
    /// A native game view is attached under the webview.
    game_view: bool,
    windows_native: bool,
    native_launch: bool,
    save_sets: bool,
    save_sync: bool,
    /// A Samsung device with an S Pen, which may send air actions.
    pen_air_actions: bool,
    /// An iPad, where Apple Pencil can double tap and squeeze.
    pencil_shortcuts: bool,
    signed_for_another_app: bool,
}

#[tauri::command]
fn host_info() -> HostInfo {
    HostInfo {
        platform: std::env::consts::OS,
        version: env!("CARGO_PKG_VERSION"),
        windows_native: cfg!(windows),
        native_launch: cfg!(windows),
        save_sets: true,
        save_sync: true,
        game_view: cfg!(any(
            target_os = "macos",
            target_os = "android",
            target_os = "ios"
        )),
        #[cfg(target_os = "android")]
        pen_air_actions: android::has_spen(),
        #[cfg(not(target_os = "android"))]
        pen_air_actions: false,
        #[cfg(target_os = "ios")]
        pencil_shortcuts: game::is_ipad(),
        #[cfg(not(target_os = "ios"))]
        pencil_shortcuts: false,
        #[cfg(target_os = "ios")]
        signed_for_another_app: jit_ios::signed_for_another_app(),
        #[cfg(not(target_os = "ios"))]
        signed_for_another_app: false,
    }
}

/// Sends text to the running guest as IME characters (Runtime::post_text).
#[cfg(not(any(target_os = "macos", target_os = "android", target_os = "ios")))]
#[tauri::command]
fn post_text(text: String) -> Result<usize, String> {
    let _ = text;
    Err("no game is running".into())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(windows)]
    if saves::windows::journal::service::enter() {
        return;
    }
    #[cfg(mobile)]
    adv_shell::init_system_log();
    #[cfg(target_os = "ios")]
    {
        // Before the webview, which would take the only range it fits.
        let reserved = adv_shell::reserve_guest_window();
        if let Some(space) = adv_shell::guest_address_space() {
            log::info!("address space at launch: {space}");
        }
        if let Err(error) = reserved {
            log::error!("guest window: {error}");
        }
        game::prepare_jit();
    }
    let builder = tauri::Builder::default();
    #[cfg(windows)]
    let builder = builder.manage(game_windows::Sessions::default()).plugin(
        tauri_plugin_single_instance::init(|app, argv, _| {
            game_windows::shortcut::reopen(app, argv)
        }),
    );
    let builder = builder
        .manage(game_storage::Activity::default())
        .manage(sync_lan::LanRuntime::default())
        .manage(metadata::accounts::Accounts::default())
        .plugin(tauri_plugin_opener::init())
        .register_asynchronous_uri_scheme_protocol("cover", |ctx, request, responder| {
            // File reads can block the webview thread when a refresh replaces
            // several visible covers. Only the owned handle crosses threads.
            let app = ctx.app_handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                use tauri::Manager;
                let response = app
                    .path()
                    .app_data_dir()
                    .ok()
                    .and_then(|dir| covers::read_for_protocol(&dir, request.uri().path()))
                    .map(|(mime, bytes)| {
                        tauri::http::Response::builder()
                            .status(200)
                            .header(tauri::http::header::CONTENT_TYPE, mime)
                            .header(
                                tauri::http::header::CACHE_CONTROL,
                                "public, max-age=31536000, immutable",
                            )
                            .body(bytes)
                    });
                responder.respond(match response {
                    Some(Ok(reply)) => reply,
                    _ => tauri::http::Response::builder()
                        .status(404)
                        .body(Vec::new())
                        .unwrap(),
                });
            });
        });
    #[cfg(not(windows))]
    let builder = builder.manage(overlay::OverlayState::default());
    #[cfg(mobile)]
    let builder = builder.plugin(tauri_plugin_storage::init());
    let builder = builder.setup(|app| {
        use tauri::Manager;
        #[cfg(target_os = "android")]
        android::setup(app.handle().clone());
        let data_dir = app.path().app_data_dir()?;
        #[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
        drive::apply_pending_reset(app.handle());
        #[cfg(not(windows))]
        gamepad::init(app.handle().clone(), &data_dir);
        #[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
        app.manage(translation::Translations::new(&data_dir));
        #[cfg(any(windows, target_os = "macos", target_os = "android", target_os = "ios"))]
        app.manage(dictionary::Dictionaries::new(&data_dir));
        let library = library::Library::load(data_dir.clone())?;
        save_sync::history::set_tracking(library.track_play_time);
        app.manage(std::sync::Mutex::new(library));
        sync_lan::init_runtime(app.handle());
        #[cfg(windows)]
        {
            game_windows::shortcut::setup(app.handle());
            companion_sync::setup(app.handle());
            game_windows::tray::setup(app.handle())?;
        }
        #[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
        app.manage(adv_shell::Execution::new(distribution::path(
            &app.path().app_data_dir()?,
        ))?);
        game_storage::startup_maintenance(app.handle());
        #[cfg(desktop)]
        if cfg!(target_os = "macos") {
            app.set_menu(menu::build(app.handle())?)?;
        }
        #[cfg(target_os = "macos")]
        chrome::setup(app)?;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        game::setup(app)?;
        #[cfg(target_os = "ios")]
        jit_ios::request_at_launch(app.handle());
        Ok(())
    });
    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_dialog::init())
        .on_menu_event(|app, event| menu::on_event(app, event.id().as_ref()));
    #[cfg(target_os = "macos")]
    let builder =
        builder
            .on_window_event(game::window_event)
            .invoke_handler(tauri::generate_handler![
                host_info,
                settings::glossary_file,
                settings::pick_game_file,
                settings::font_families,
                settings::game_fonts,
                settings::read_font_file,
                settings::drive_fonts,
                game::set_game_playback,
                game::game_fps,
                post_text,
                start_game,
                game::pause_game,
                game::change_disc,
                game::game_screenshot,
                game::game_set_subtitles,
                game::game_set_subtitle_delay,
                game::game_set_text_hook,
                subtitle_menu::set_subtitle_menu,
                translation::profiles::translation_config,
                translation::profiles::recovery::access_translation_credentials,
                translation::profiles::recovery::import_translation_profiles,
                translation::profiles::save_translation_config,
                translation::profiles::switch_translation_profile,
                translation::profiles::delete_translation_profile,
                translation::profiles::list_translation_models,
                translation::profiles::test_translation_config,
                translation::clear_translation_context,
                translation::game_translate,
                anki::anki_connect,
                anki::anki_add,
                dictionary::dictionary_list,
                dictionary::dictionary_import,
                dictionary::dictionary_delete,
                dictionary::dictionary_lookup,
                play::script_input,
                game::set_game_filter,
                stop_game,
                overlay::set_overlay_input,
                report::report_base,
                report::save_report,
                report::report_json,
                report::open_feedback_email,
                report::delivery::submit_report,
                report::delivery::report_history,
                report::delivery::withdraw_report,
                game::live_report_summary,
                menu::set_pause_available,
                menu::set_menu_language,
                chrome::set_title_bar,
                library::library_pick_folder,
                library::library_list,
                metadata::vndb::vndb_search,
                metadata::vndb::vndb_apply,
                metadata::vndb::vndb_covers,
                metadata::vndb::vndb_screenshots,
                metadata::vndb::vndb_cover_source,
                metadata::vndb::cover_set,
                metadata::vndb::cover_current,
                cover_upscale::cover_upscale,
                metadata::vndb::vndb_refresh_cover,
                metadata::metadata_search,
                metadata::metadata_characters,
                metadata::metadata_apply,
                metadata::metadata_artworks,
                metadata::metadata_cover_source,
                metadata::metadata_enrich,
                metadata::metadata_fill,
                metadata::metadata_unlink,
                metadata::accounts::play_account,
                metadata::accounts::play_connect,
                metadata::accounts::play_cancel_login,
                metadata::accounts::play_disconnect,
                metadata::accounts::play_read,
                metadata::accounts::play_send,
                metadata::accounts::play_minutes,
                update::check_update,
                update::install_update,
                library::set_tracking,
                library::library_inspect,
                library::library_scan,
                library::unlinked::library_match_unlinked,
                library::unlinked::library_apply_unlinked_matches,
                library::library_add,
                library::library_add_install,
                library::library_inspect_disc,
                library::library_update,
                library::library_remove,
                library::library_restore,
                library::library_records,
                library::library_reimport,
                library::library_delete_record,
                library::library_reorder,
                haptics::haptic_tick,
                game::game_key,
                game::game_lock_ctrl,
                game::game_mouse_button,
                game::game_wheel,
                sharing::library_catalog,
                network::hitode::network_add_shared,
                network::hitode::network_accept_shared,
                network::hitode::network_update_shared,
                network::network_servers,
                network::network_save_server,
                network::network_remove_server,
                network::network_browse,
                network::network_add,
                network::network_cancel,
                network::network_games,
                network::network_free,
                network::network_download,
                network::network_set_limit,
                network::saves::network_send_saves,
                network::saves::network_sync_saves,
                network::saves::network_unsent,
                network::saves::network_saves_conflict,
                network::saves::network_resolve_saves,
                game_storage::list_game_copies,
                game_storage::storage_summary,
                game_storage::cover_storage,
                game_storage::clear_game_cache,
                game_storage::clear_single_game_cache,
                game_storage::list_imported_files,
                game_storage::delete_imported_file,
                game_storage::game_file_location,
                game_storage::reveal_game_files,
                screenshot::list_screenshots,
                screenshot::list_game_screenshots,
                screenshot::read_game_screenshot,
                screenshot::reveal_screenshots,
                screenshot::delete_screenshots,
                game_storage::delete_game_copy,
                game_storage::export_game_copy,
                game_storage::use_game_copy,
                drive::reveal_drive,
                drive::reveal_fonts_folder,
                drive::import_registry,
                drive::library_installed,
                drive::wine_environment_status,
                drive::clean_wine_environment,
                drive::cancel_wine_reset,
                drive::restart_launcher,
                redist::install_runtime_component,
                redist::import_runtime_component,
                library::reveal_path,
                gamepad::gamepad_get_state,
                gamepad::gamepad_low_battery,
                gamepad::gamepad_radial_tick,
                gamepad::gamepad_save_config,
                saves::game_save_profile,
                saves::save_profile_ignore,
                saves::save_profile_unignore,
                saves::save_profile_adopt_candidate,
                saves::save_profile_add_manual,
                saves::save_profile_remove_location,
                saves::save_profile_toggle_registry,
                saves::reveal_save_location,
                save_sets::save_sets_list,
                save_sets::save_sets_brief,
                save_sets::save_set_create,
                save_sets::save_set_rename,
                save_sets::save_set_delete,
                save_sets::save_set_switch,
                save_sets::save_set_bind_launch_key,
                save_sets::game_launch_save_check,
                save_sets::save_backup_create,
                save_sets::save_backup_list,
                save_sets::save_backup_pin,
                save_sets::save_backup_restore,
                save_sets::save_backup_delete,
                save_sets::save_backup_prune,
                save_sets::save_sets_overview,
                save_sets::save_orphan_delete,
                save_sets::save_export_interactive,
                save_sets::save_export_batch,
                save_sets::save_pick_import_sources,
                save_sets::save_pick_location,
                save_sets::save_export_package,
                save_sets::save_import_preview,
                save_sets::save_import_execute,
                save_sets::save_tx_status,
                save_sets::save_tx_recover,
                sync_lan::save_sync_lan_status,
                sync_lan::cloud_offer::save_sync_lan_offer_cloud_keys,
                sync_lan::cloud_offer::save_sync_lan_cloud_offer_status,
                sync_lan::cloud_offer::save_sync_lan_cancel_cloud_offer,
                sync_lan::cloud_offer::save_sync_lan_preview_cloud_offer,
                sync_lan::cloud_offer::save_sync_lan_accept_cloud_offer,
                sync_lan::cloud_offer::save_sync_lan_decline_cloud_offer,
                sync_lan::save_sync_rename_device,
                sync_lan::save_sync_lan_set_enabled,
                sync_lan::save_sync_lan_start_pairing,
                sync_lan::save_sync_lan_stop_pairing,
                sync_lan::save_sync_scan_pairing_qr,
                sync_lan::save_sync_take_pairing_link,
                sync_lan::save_sync_lan_pair_peer,
                sync_lan::save_sync_lan_remove_peer,
                sync_lan::save_sync_lan_discover,
                save_sync::set_subtitle_sync,
                save_sync::portable::save_sync_portable_state,
                save_sync::portable::save_sync_portable_publish,
                save_sync::portable::save_sync_pull_portable,
                save_sync::portable::save_sync_set_library_sync_enabled,
                save_sync::history::play_history,
                sync_lan::save_sync_lan_probe,
                sync_lan::save_sync_game_info,
                sync_lan::save_sync_set_work_key,
                sync_lan::save_sync_game_lan,
                sync_lan::save_sync_resolve_conflict,
                sync_lan::save_sync_resolve_compat,
                sync_lan::save_sync_set_hub_access,
                sync_cloud::profiles::save_sync_repositories,
                sync_cloud::profiles::save_sync_repository_configure,
                sync_cloud::profiles::save_sync_repository_set_paused,
                sync_cloud::profiles::save_sync_repository_remove,
                sync_cloud::profiles::save_sync_repository_test,
                sync_cloud::browse::save_sync_cloud_browse,
                sync_cloud::browse::save_sync_cloud_export_interactive,
                sync_cloud::browse::save_sync_cloud_export_all_interactive,
                sync_cloud::save_sync_cloud_status,
                sync_cloud::save_sync_cloud_configure,
                sync_cloud::save_sync_cloud_clear,
                sync_cloud::save_sync_cloud_test,
                sync_cloud::prefetch::save_sync_cloud_prefetch,
                sync_cloud::save_sync_cloud_probe,
                sync_cloud::save_sync_cloud_pending,
                sync_cloud::save_sync_cloud_retry_pending,
                sync_cloud::save_sync_cloud_generate_passphrase,
                sync_cloud::save_sync_cloud_export_passphrase,
                sync_cloud::save_sync_cloud_export_bundle,
                sync_cloud::save_sync_cloud_import_bundle,
                sync_cloud::save_sync_game_cloud,
                sync_cloud::save_sync_resolve_conflict_cloud,
                sync_cloud::save_sync_resolve_compat_cloud
            ]);
    #[cfg(windows)]
    let builder = builder.invoke_handler(tauri::generate_handler![
        host_info,
        anki::anki_connect,
        anki::anki_add,
        dictionary::dictionary_list,
        dictionary::dictionary_import,
        dictionary::dictionary_delete,
        dictionary::dictionary_lookup,
        game_windows::start_game,
        game_windows::running_game,
        game_windows::shortcut::windows_take_launch,
        game_windows::shortcut::windows_create_shortcut,
        game_windows::tools::windows_locale_profiles,
        game_windows::shortcut::windows_launch_command,
        game_windows::tray::windows_companion,
        game_windows::tools::windows_tools,
        saves::windows::journal::check::windows_check_observer,
        game_windows::tray::windows_take_sync_target,
        saves::game_save_profile,
        saves::save_profile_ignore,
        saves::save_profile_unignore,
        saves::save_profile_adopt_candidate,
        saves::save_profile_add_manual,
        saves::save_profile_remove_location,
        saves::save_profile_toggle_registry,
        saves::reveal_save_location,
        save_sets::save_sets_list,
        save_sets::save_sets_brief,
        saves::save_profile_add_registry,
        settings::export_vocabulary,
        sharing::host::library_readiness,
        sharing::host::library_grants,
        sharing::host::library_share,
        sync_lan::save_sync_lan_status,
        sync_lan::cloud_offer::save_sync_lan_offer_cloud_keys,
        sync_lan::cloud_offer::save_sync_lan_cloud_offer_status,
        sync_lan::cloud_offer::save_sync_lan_cancel_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_preview_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_accept_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_decline_cloud_offer,
        sync_lan::save_sync_rename_device,
        sync_lan::save_sync_lan_set_enabled,
        sync_lan::save_sync_lan_start_pairing,
        sync_lan::save_sync_lan_stop_pairing,
        sync_lan::save_sync_scan_pairing_qr,
        sync_lan::save_sync_take_pairing_link,
        sync_lan::save_sync_lan_pair_peer,
        sync_lan::save_sync_lan_remove_peer,
        sync_lan::save_sync_lan_discover,
        save_sync::set_subtitle_sync,
        save_sync::portable::save_sync_portable_state,
        save_sync::portable::save_sync_portable_publish,
        save_sync::portable::save_sync_pull_portable,
        save_sync::portable::save_sync_set_library_sync_enabled,
        save_sync::history::play_history,
        sync_lan::save_sync_lan_probe,
        sync_lan::save_sync_game_info,
        sync_lan::save_sync_set_work_key,
        sync_lan::save_sync_game_lan,
        sync_lan::save_sync_resolve_conflict,
        sync_lan::save_sync_resolve_compat,
        sync_lan::save_sync_set_hub_access,
        sync_cloud::profiles::save_sync_repositories,
        sync_cloud::profiles::save_sync_repository_configure,
        sync_cloud::profiles::save_sync_repository_set_paused,
        sync_cloud::profiles::save_sync_repository_remove,
        sync_cloud::profiles::save_sync_repository_test,
        sync_cloud::browse::save_sync_cloud_browse,
        sync_cloud::browse::save_sync_cloud_export_interactive,
        sync_cloud::browse::save_sync_cloud_export_all_interactive,
        sync_cloud::save_sync_cloud_status,
        sync_cloud::save_sync_cloud_configure,
        sync_cloud::save_sync_cloud_clear,
        sync_cloud::save_sync_cloud_test,
        sync_cloud::prefetch::save_sync_cloud_prefetch,
        sync_cloud::save_sync_cloud_probe,
        sync_cloud::save_sync_cloud_pending,
        sync_cloud::save_sync_cloud_retry_pending,
        sync_cloud::save_sync_cloud_generate_passphrase,
        sync_cloud::save_sync_cloud_export_passphrase,
        sync_cloud::save_sync_cloud_export_bundle,
        sync_cloud::save_sync_cloud_import_bundle,
        sync_cloud::save_sync_game_cloud,
        sync_cloud::save_sync_resolve_conflict_cloud,
        sync_cloud::save_sync_resolve_compat_cloud,
        save_sets::save_set_create,
        save_sets::save_set_rename,
        save_sets::save_set_delete,
        save_sets::save_set_switch,
        save_sets::save_set_bind_launch_key,
        save_sets::game_launch_save_check,
        save_sets::save_backup_create,
        save_sets::save_backup_list,
        save_sets::save_backup_pin,
        save_sets::save_backup_restore,
        save_sets::save_backup_delete,
        save_sets::save_backup_prune,
        save_sets::save_sets_overview,
        save_sets::save_orphan_delete,
        save_sets::save_export_interactive,
        save_sets::save_export_batch,
        save_sets::save_pick_import_sources,
        save_sets::save_export_package,
        save_sets::save_import_preview,
        save_sets::save_import_execute,
        save_sets::save_tx_status,
        save_sets::save_tx_recover,
        save_sets::save_pick_location,
        post_text,
        settings::glossary_file,
        settings::pick_game_file,
        settings::font_families,
        settings::read_font_file,
        haptics::haptic_tick,
        report::report_base,
        report::save_report,
        report::report_json,
        report::open_feedback_email,
        report::delivery::submit_report,
        report::delivery::report_history,
        report::delivery::withdraw_report,
        menu::set_pause_available,
        menu::set_menu_language,
        library::library_pick_folder,
        library::library_list,
        metadata::vndb::vndb_search,
        metadata::vndb::vndb_apply,
        metadata::vndb::vndb_covers,
        metadata::vndb::vndb_screenshots,
        metadata::vndb::vndb_cover_source,
        metadata::vndb::cover_set,
        metadata::vndb::cover_current,
        cover_upscale::cover_upscale,
        metadata::vndb::vndb_refresh_cover,
        metadata::metadata_search,
        metadata::metadata_characters,
        metadata::metadata_apply,
        metadata::metadata_artworks,
        metadata::metadata_cover_source,
        metadata::metadata_enrich,
        metadata::metadata_fill,
        metadata::metadata_unlink,
        metadata::accounts::play_account,
        metadata::accounts::play_connect,
        metadata::accounts::play_cancel_login,
        metadata::accounts::play_disconnect,
        metadata::accounts::play_read,
        metadata::accounts::play_send,
        metadata::accounts::play_minutes,
        update::check_update,
        update::install_update,
        library::set_tracking,
        library::library_inspect,
        library::library_scan,
        library::unlinked::library_match_unlinked,
        library::unlinked::library_apply_unlinked_matches,
        library::library_add,
        library::library_add_install,
        library::library_update,
        library::library_remove,
        library::library_restore,
        library::library_records,
        library::library_reimport,
        library::library_delete_record,
        library::library_reorder,
        game_storage::list_game_copies,
        game_storage::storage_summary,
        game_storage::cover_storage,
        game_storage::clear_game_cache,
        game_storage::clear_single_game_cache,
        game_storage::list_imported_files,
        game_storage::delete_imported_file,
        game_storage::game_file_location,
        game_storage::reveal_game_files,
        screenshot::list_screenshots,
        screenshot::list_game_screenshots,
        screenshot::read_game_screenshot,
        screenshot::reveal_screenshots,
        screenshot::delete_screenshots,
        game_storage::delete_game_copy,
        game_storage::export_game_copy,
        game_storage::use_game_copy,
        library::reveal_path,
    ]);
    #[cfg(all(desktop, not(windows), not(target_os = "macos")))]
    let builder = builder.invoke_handler(tauri::generate_handler![
        host_info,
        post_text,
        overlay::set_overlay_input,
        report::report_base,
        report::save_report,
        report::report_json,
        report::open_feedback_email,
        report::delivery::submit_report,
        report::delivery::report_history,
        report::delivery::withdraw_report,
        menu::set_pause_available,
        menu::set_menu_language,
        library::library_pick_folder,
        library::library_list,
        metadata::vndb::vndb_search,
        metadata::vndb::vndb_apply,
        metadata::vndb::vndb_covers,
        metadata::vndb::vndb_screenshots,
        metadata::vndb::vndb_cover_source,
        metadata::vndb::cover_set,
        metadata::vndb::cover_current,
        cover_upscale::cover_upscale,
        metadata::vndb::vndb_refresh_cover,
        metadata::metadata_search,
        metadata::metadata_characters,
        metadata::metadata_apply,
        metadata::metadata_artworks,
        metadata::metadata_cover_source,
        metadata::metadata_enrich,
        metadata::metadata_fill,
        metadata::metadata_unlink,
        metadata::accounts::play_account,
        metadata::accounts::play_connect,
        metadata::accounts::play_cancel_login,
        metadata::accounts::play_disconnect,
        metadata::accounts::play_read,
        metadata::accounts::play_send,
        metadata::accounts::play_minutes,
        update::check_update,
        update::install_update,
        library::set_tracking,
        library::library_inspect,
        library::library_scan,
        library::unlinked::library_match_unlinked,
        library::unlinked::library_apply_unlinked_matches,
        library::library_add,
        library::library_add_install,
        library::library_inspect_disc,
        library::library_update,
        library::library_remove,
        library::library_restore,
        library::library_records,
        library::library_reimport,
        library::library_delete_record,
        library::library_reorder,
        sharing::library_catalog,
        network::hitode::network_add_shared,
        network::hitode::network_accept_shared,
        network::hitode::network_update_shared,
        network::network_servers,
        network::network_save_server,
        network::network_remove_server,
        network::network_browse,
        network::network_add,
        network::network_cancel,
        network::network_games,
        network::network_free,
        network::network_download,
        network::network_set_limit,
        network::saves::network_send_saves,
        network::saves::network_sync_saves,
        network::saves::network_unsent,
        network::saves::network_saves_conflict,
        network::saves::network_resolve_saves,
        game_storage::list_game_copies,
        game_storage::storage_summary,
        game_storage::cover_storage,
        game_storage::clear_game_cache,
        game_storage::clear_single_game_cache,
        game_storage::list_imported_files,
        game_storage::delete_imported_file,
        game_storage::game_file_location,
        game_storage::reveal_game_files,
        screenshot::list_screenshots,
        screenshot::list_game_screenshots,
        screenshot::read_game_screenshot,
        screenshot::reveal_screenshots,
        screenshot::delete_screenshots,
        game_storage::delete_game_copy,
        game_storage::export_game_copy,
        game_storage::use_game_copy,
        library::reveal_path,
        gamepad::gamepad_get_state,
        gamepad::gamepad_low_battery,
        gamepad::gamepad_radial_tick,
        gamepad::gamepad_save_config,
        saves::game_save_profile,
        saves::save_profile_ignore,
        saves::save_profile_unignore,
        saves::save_profile_adopt_candidate,
        saves::save_profile_add_manual,
        saves::save_profile_remove_location,
        saves::save_profile_toggle_registry,
        saves::reveal_save_location,
        save_sets::save_sets_list,
        save_sets::save_sets_brief,
        save_sets::save_set_create,
        save_sets::save_set_rename,
        save_sets::save_set_delete,
        save_sets::save_set_switch,
        save_sets::save_set_bind_launch_key,
        save_sets::game_launch_save_check,
        save_sets::save_backup_create,
        save_sets::save_backup_list,
        save_sets::save_backup_pin,
        save_sets::save_backup_restore,
        save_sets::save_backup_delete,
        save_sets::save_backup_prune,
        save_sets::save_sets_overview,
        save_sets::save_orphan_delete,
        save_sets::save_export_interactive,
        save_sets::save_export_batch,
        save_sets::save_pick_import_sources,
        save_sets::save_pick_location,
        save_sets::save_export_package,
        save_sets::save_import_preview,
        save_sets::save_import_execute,
        save_sets::save_tx_status,
        save_sets::save_tx_recover,
        sync_lan::save_sync_lan_status,
        sync_lan::cloud_offer::save_sync_lan_offer_cloud_keys,
        sync_lan::cloud_offer::save_sync_lan_cloud_offer_status,
        sync_lan::cloud_offer::save_sync_lan_cancel_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_preview_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_accept_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_decline_cloud_offer,
        sync_lan::save_sync_rename_device,
        sync_lan::save_sync_lan_set_enabled,
        sync_lan::save_sync_lan_start_pairing,
        sync_lan::save_sync_lan_stop_pairing,
        sync_lan::save_sync_scan_pairing_qr,
        sync_lan::save_sync_take_pairing_link,
        sync_lan::save_sync_lan_pair_peer,
        sync_lan::save_sync_lan_remove_peer,
        sync_lan::save_sync_lan_discover,
        save_sync::set_subtitle_sync,
        save_sync::portable::save_sync_portable_state,
        save_sync::portable::save_sync_portable_publish,
        save_sync::portable::save_sync_pull_portable,
        save_sync::portable::save_sync_set_library_sync_enabled,
        save_sync::history::play_history,
        sync_lan::save_sync_lan_probe,
        sync_lan::save_sync_game_info,
        sync_lan::save_sync_set_work_key,
        sync_lan::save_sync_game_lan,
        sync_lan::save_sync_resolve_conflict,
        sync_lan::save_sync_resolve_compat,
        sync_lan::save_sync_set_hub_access,
        sync_cloud::profiles::save_sync_repositories,
        sync_cloud::profiles::save_sync_repository_configure,
        sync_cloud::profiles::save_sync_repository_set_paused,
        sync_cloud::profiles::save_sync_repository_remove,
        sync_cloud::profiles::save_sync_repository_test,
        sync_cloud::browse::save_sync_cloud_browse,
        sync_cloud::browse::save_sync_cloud_export_interactive,
        sync_cloud::browse::save_sync_cloud_export_all_interactive,
        sync_cloud::save_sync_cloud_status,
        sync_cloud::save_sync_cloud_configure,
        sync_cloud::save_sync_cloud_clear,
        sync_cloud::save_sync_cloud_test,
        sync_cloud::prefetch::save_sync_cloud_prefetch,
        sync_cloud::save_sync_cloud_probe,
        sync_cloud::save_sync_cloud_pending,
        sync_cloud::save_sync_cloud_retry_pending,
        sync_cloud::save_sync_cloud_generate_passphrase,
        sync_cloud::save_sync_cloud_export_passphrase,
        sync_cloud::save_sync_cloud_export_bundle,
        sync_cloud::save_sync_cloud_import_bundle,
        sync_cloud::save_sync_game_cloud,
        sync_cloud::save_sync_resolve_conflict_cloud,
        sync_cloud::save_sync_resolve_compat_cloud
    ]);
    #[cfg(target_os = "android")]
    let builder = builder.invoke_handler(tauri::generate_handler![
        host_info,
        android::open_issue_in_browser,
        android::set_launcher_back,
        android::set_subtitle_menu,
        report::share_report,
        post_text,
        start_game,
        stop_game,
        game::pause_game,
        game::change_disc,
        game::game_screenshot,
        game::game_set_subtitles,
        game::game_set_subtitle_delay,
        game::game_set_text_hook,
        translation::profiles::translation_config,
        translation::profiles::recovery::access_translation_credentials,
        translation::profiles::recovery::import_translation_profiles,
        translation::profiles::save_translation_config,
        translation::profiles::switch_translation_profile,
        translation::profiles::delete_translation_profile,
        translation::profiles::list_translation_models,
        translation::profiles::test_translation_config,
        translation::clear_translation_context,
        translation::game_translate,
        anki::anki_connect,
        anki::anki_add,
        dictionary::dictionary_list,
        dictionary::dictionary_import,
        dictionary::dictionary_delete,
        dictionary::dictionary_lookup,
        play::script_input,
        game::set_game_filter,
        game::set_game_playback,
        game::game_fps,
        game::set_touch_mode,
        game::game_mouse_button,
        game::game_key,
        game::game_lock_ctrl,
        game::game_radial_closed,
        game::pen_feedback,
        game::game_frames,
        game::game_presented,
        game::game_dialog,
        game::game_menu,
        game::game_wheel,
        overlay::set_overlay_input,
        report::report_base,
        report::save_report,
        report::report_json,
        report::open_feedback_email,
        report::delivery::submit_report,
        report::delivery::report_history,
        report::delivery::withdraw_report,
        game::live_report_summary,
        settings::glossary_file,
        settings::pick_game_file,
        settings::font_families,
        settings::game_fonts,
        settings::read_font_file,
        settings::drive_fonts,
        library::library_pick_folder,
        library::library_list,
        metadata::vndb::vndb_search,
        metadata::vndb::vndb_apply,
        metadata::vndb::vndb_covers,
        metadata::vndb::vndb_screenshots,
        metadata::vndb::vndb_cover_source,
        metadata::vndb::cover_set,
        metadata::vndb::cover_current,
        cover_upscale::cover_upscale,
        metadata::vndb::vndb_refresh_cover,
        metadata::metadata_search,
        metadata::metadata_characters,
        metadata::metadata_apply,
        metadata::metadata_artworks,
        metadata::metadata_cover_source,
        metadata::metadata_enrich,
        metadata::metadata_fill,
        metadata::metadata_unlink,
        metadata::accounts::play_account,
        metadata::accounts::play_connect,
        metadata::accounts::play_cancel_login,
        metadata::accounts::play_disconnect,
        metadata::accounts::play_read,
        metadata::accounts::play_send,
        metadata::accounts::play_minutes,
        update::check_update,
        update::install_update,
        library::set_tracking,
        library::library_inspect,
        library::library_scan,
        library::unlinked::library_match_unlinked,
        library::unlinked::library_apply_unlinked_matches,
        library::library_add,
        library::library_add_install,
        library::library_inspect_disc,
        library::library_update,
        library::library_remove,
        library::library_restore,
        library::library_records,
        library::library_reimport,
        library::library_delete_record,
        haptics::haptic_tick,
        library::library_reorder,
        sharing::library_catalog,
        network::hitode::network_add_shared,
        network::hitode::network_accept_shared,
        network::hitode::network_update_shared,
        network::network_servers,
        network::network_save_server,
        network::network_remove_server,
        network::network_browse,
        network::network_add,
        network::network_cancel,
        network::network_games,
        network::network_free,
        network::network_download,
        network::network_set_limit,
        network::saves::network_send_saves,
        network::saves::network_sync_saves,
        network::saves::network_unsent,
        network::saves::network_saves_conflict,
        network::saves::network_resolve_saves,
        game_storage::list_game_copies,
        game_storage::storage_summary,
        game_storage::cover_storage,
        game_storage::clear_game_cache,
        game_storage::clear_single_game_cache,
        game_storage::list_imported_files,
        game_storage::delete_imported_file,
        game_storage::game_file_location,
        game_storage::reveal_game_files,
        screenshot::list_screenshots,
        screenshot::list_game_screenshots,
        screenshot::read_game_screenshot,
        screenshot::reveal_screenshots,
        screenshot::delete_screenshots,
        game_storage::delete_game_copy,
        game_storage::export_game_copy,
        game_storage::use_game_copy,
        drive::reveal_drive,
        drive::reveal_fonts_folder,
        drive::import_registry,
        drive::library_installed,
        drive::wine_environment_status,
        drive::clean_wine_environment,
        drive::cancel_wine_reset,
        redist::install_runtime_component,
        redist::import_runtime_component,
        library::reveal_path,
        gamepad::gamepad_get_state,
        gamepad::gamepad_low_battery,
        gamepad::gamepad_radial_tick,
        gamepad::gamepad_save_config,
        saves::game_save_profile,
        saves::save_profile_ignore,
        saves::save_profile_unignore,
        saves::save_profile_adopt_candidate,
        saves::save_profile_add_manual,
        saves::save_profile_remove_location,
        saves::save_profile_toggle_registry,
        saves::reveal_save_location,
        save_sets::save_sets_list,
        save_sets::save_sets_brief,
        save_sets::save_set_create,
        save_sets::save_set_rename,
        save_sets::save_set_delete,
        save_sets::save_set_switch,
        save_sets::save_set_bind_launch_key,
        save_sets::game_launch_save_check,
        save_sets::save_backup_create,
        save_sets::save_backup_list,
        save_sets::save_backup_pin,
        save_sets::save_backup_restore,
        save_sets::save_backup_delete,
        save_sets::save_backup_prune,
        save_sets::save_sets_overview,
        save_sets::save_orphan_delete,
        save_sets::save_export_interactive,
        save_sets::save_export_batch,
        save_sets::save_pick_import_sources,
        save_sets::save_pick_location,
        save_sets::save_export_package,
        save_sets::save_import_preview,
        save_sets::save_import_execute,
        save_sets::save_tx_status,
        save_sets::save_tx_recover,
        sync_lan::save_sync_lan_status,
        sync_lan::cloud_offer::save_sync_lan_offer_cloud_keys,
        sync_lan::cloud_offer::save_sync_lan_cloud_offer_status,
        sync_lan::cloud_offer::save_sync_lan_cancel_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_preview_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_accept_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_decline_cloud_offer,
        sync_lan::save_sync_rename_device,
        sync_lan::save_sync_lan_set_enabled,
        sync_lan::save_sync_lan_start_pairing,
        sync_lan::save_sync_lan_stop_pairing,
        sync_lan::save_sync_scan_pairing_qr,
        sync_lan::save_sync_take_pairing_link,
        sync_lan::save_sync_lan_pair_peer,
        sync_lan::save_sync_lan_remove_peer,
        sync_lan::save_sync_lan_discover,
        save_sync::set_subtitle_sync,
        save_sync::portable::save_sync_portable_state,
        save_sync::portable::save_sync_portable_publish,
        save_sync::portable::save_sync_pull_portable,
        save_sync::portable::save_sync_set_library_sync_enabled,
        save_sync::history::play_history,
        sync_lan::save_sync_lan_probe,
        sync_lan::save_sync_game_info,
        sync_lan::save_sync_set_work_key,
        sync_lan::save_sync_game_lan,
        sync_lan::save_sync_resolve_conflict,
        sync_lan::save_sync_resolve_compat,
        sync_lan::save_sync_set_hub_access,
        sync_cloud::profiles::save_sync_repositories,
        sync_cloud::profiles::save_sync_repository_configure,
        sync_cloud::profiles::save_sync_repository_set_paused,
        sync_cloud::profiles::save_sync_repository_remove,
        sync_cloud::profiles::save_sync_repository_test,
        sync_cloud::browse::save_sync_cloud_browse,
        sync_cloud::browse::save_sync_cloud_export_interactive,
        sync_cloud::browse::save_sync_cloud_export_all_interactive,
        sync_cloud::save_sync_cloud_status,
        sync_cloud::save_sync_cloud_configure,
        sync_cloud::save_sync_cloud_clear,
        sync_cloud::save_sync_cloud_test,
        sync_cloud::prefetch::save_sync_cloud_prefetch,
        sync_cloud::save_sync_cloud_probe,
        sync_cloud::save_sync_cloud_pending,
        sync_cloud::save_sync_cloud_retry_pending,
        sync_cloud::save_sync_cloud_generate_passphrase,
        sync_cloud::save_sync_cloud_export_passphrase,
        sync_cloud::save_sync_cloud_export_bundle,
        sync_cloud::save_sync_cloud_import_bundle,
        sync_cloud::save_sync_game_cloud,
        sync_cloud::save_sync_resolve_conflict_cloud,
        sync_cloud::save_sync_resolve_compat_cloud
    ]);
    #[cfg(target_os = "ios")]
    let builder = builder.invoke_handler(tauri::generate_handler![
        host_info,
        post_text,
        start_game,
        stop_game,
        game::pause_game,
        game::change_disc,
        game::game_screenshot,
        game::game_set_subtitles,
        game::game_set_subtitle_delay,
        game::game_set_text_hook,
        subtitle_menu::set_subtitle_menu,
        translation::profiles::translation_config,
        translation::profiles::recovery::access_translation_credentials,
        translation::profiles::recovery::import_translation_profiles,
        translation::profiles::save_translation_config,
        translation::profiles::switch_translation_profile,
        translation::profiles::delete_translation_profile,
        translation::profiles::list_translation_models,
        translation::profiles::test_translation_config,
        translation::clear_translation_context,
        translation::game_translate,
        dictionary::dictionary_list,
        dictionary::dictionary_import,
        dictionary::dictionary_delete,
        dictionary::dictionary_lookup,
        play::script_input,
        game::set_game_filter,
        game::set_game_playback,
        game::game_fps,
        game::set_touch_mode,
        game::game_mouse_button,
        game::game_key,
        game::game_lock_ctrl,
        game::game_radial_closed,
        game::pen_feedback,
        game::game_frames,
        game::game_presented,
        game::game_dialog,
        game::game_menu,
        game::game_wheel,
        jit_ios::jit_status,
        jit_ios::request_jit,
        jit_ios::import_pairing_file,
        jit_ios::check_ddi,
        jit_ios::download_ddi,
        game::set_launcher_back,
        report::share_report,
        overlay::set_overlay_input,
        report::report_base,
        report::save_report,
        report::report_json,
        report::open_feedback_email,
        report::delivery::submit_report,
        report::delivery::report_history,
        report::delivery::withdraw_report,
        game::live_report_summary,
        settings::glossary_file,
        settings::pick_game_file,
        settings::font_families,
        settings::game_fonts,
        settings::read_font_file,
        settings::drive_fonts,
        library::library_pick_folder,
        library::library_list,
        metadata::vndb::vndb_search,
        metadata::vndb::vndb_apply,
        metadata::vndb::vndb_covers,
        metadata::vndb::vndb_screenshots,
        metadata::vndb::vndb_cover_source,
        metadata::vndb::cover_set,
        metadata::vndb::cover_current,
        cover_upscale::cover_upscale,
        metadata::vndb::vndb_refresh_cover,
        metadata::metadata_search,
        metadata::metadata_characters,
        metadata::metadata_apply,
        metadata::metadata_artworks,
        metadata::metadata_cover_source,
        metadata::metadata_enrich,
        metadata::metadata_fill,
        metadata::metadata_unlink,
        metadata::accounts::play_account,
        metadata::accounts::play_connect,
        metadata::accounts::play_cancel_login,
        metadata::accounts::play_disconnect,
        metadata::accounts::play_read,
        metadata::accounts::play_send,
        metadata::accounts::play_minutes,
        update::check_update,
        update::install_update,
        library::set_tracking,
        library::library_inspect,
        library::library_scan,
        library::unlinked::library_match_unlinked,
        library::unlinked::library_apply_unlinked_matches,
        library::library_add,
        library::library_add_install,
        library::library_inspect_disc,
        library::library_update,
        library::library_remove,
        haptics::haptic_tick,
        library::library_restore,
        library::library_records,
        library::library_reimport,
        library::library_delete_record,
        library::library_reorder,
        sharing::library_catalog,
        network::hitode::network_add_shared,
        network::hitode::network_accept_shared,
        network::hitode::network_update_shared,
        network::network_servers,
        network::network_save_server,
        network::network_remove_server,
        network::network_browse,
        network::network_add,
        network::network_cancel,
        network::network_games,
        network::network_free,
        network::network_download,
        network::network_set_limit,
        network::saves::network_send_saves,
        network::saves::network_sync_saves,
        network::saves::network_unsent,
        network::saves::network_saves_conflict,
        network::saves::network_resolve_saves,
        game_storage::list_game_copies,
        game_storage::storage_summary,
        game_storage::cover_storage,
        game_storage::clear_game_cache,
        game_storage::clear_single_game_cache,
        game_storage::list_imported_files,
        game_storage::delete_imported_file,
        game_storage::game_file_location,
        game_storage::reveal_game_files,
        screenshot::list_screenshots,
        screenshot::list_game_screenshots,
        screenshot::read_game_screenshot,
        screenshot::reveal_screenshots,
        screenshot::delete_screenshots,
        game_storage::delete_game_copy,
        game_storage::export_game_copy,
        game_storage::use_game_copy,
        drive::reveal_drive,
        drive::reveal_fonts_folder,
        drive::import_registry,
        drive::library_installed,
        drive::wine_environment_status,
        drive::clean_wine_environment,
        drive::cancel_wine_reset,
        redist::install_runtime_component,
        redist::import_runtime_component,
        library::reveal_path,
        gamepad::gamepad_get_state,
        gamepad::gamepad_low_battery,
        gamepad::gamepad_radial_tick,
        gamepad::gamepad_save_config,
        saves::game_save_profile,
        saves::save_profile_ignore,
        saves::save_profile_unignore,
        saves::save_profile_adopt_candidate,
        saves::save_profile_add_manual,
        saves::save_profile_remove_location,
        saves::save_profile_toggle_registry,
        saves::reveal_save_location,
        save_sets::save_sets_list,
        save_sets::save_sets_brief,
        save_sets::save_set_create,
        save_sets::save_set_rename,
        save_sets::save_set_delete,
        save_sets::save_set_switch,
        save_sets::save_set_bind_launch_key,
        save_sets::game_launch_save_check,
        save_sets::save_backup_create,
        save_sets::save_backup_list,
        save_sets::save_backup_pin,
        save_sets::save_backup_restore,
        save_sets::save_backup_delete,
        save_sets::save_backup_prune,
        save_sets::save_sets_overview,
        save_sets::save_orphan_delete,
        save_sets::save_export_interactive,
        save_sets::save_export_batch,
        save_sets::save_pick_import_sources,
        save_sets::save_pick_location,
        save_sets::save_export_package,
        save_sets::save_import_preview,
        save_sets::save_import_execute,
        save_sets::save_tx_status,
        save_sets::save_tx_recover,
        sync_lan::save_sync_lan_status,
        sync_lan::cloud_offer::save_sync_lan_offer_cloud_keys,
        sync_lan::cloud_offer::save_sync_lan_cloud_offer_status,
        sync_lan::cloud_offer::save_sync_lan_cancel_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_preview_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_accept_cloud_offer,
        sync_lan::cloud_offer::save_sync_lan_decline_cloud_offer,
        sync_lan::save_sync_rename_device,
        sync_lan::save_sync_lan_set_enabled,
        sync_lan::save_sync_lan_start_pairing,
        sync_lan::save_sync_lan_stop_pairing,
        sync_lan::save_sync_scan_pairing_qr,
        sync_lan::save_sync_take_pairing_link,
        sync_lan::save_sync_lan_pair_peer,
        sync_lan::save_sync_lan_remove_peer,
        sync_lan::save_sync_lan_discover,
        save_sync::set_subtitle_sync,
        save_sync::portable::save_sync_portable_state,
        save_sync::portable::save_sync_portable_publish,
        save_sync::portable::save_sync_pull_portable,
        save_sync::portable::save_sync_set_library_sync_enabled,
        save_sync::history::play_history,
        sync_lan::save_sync_lan_probe,
        sync_lan::save_sync_game_info,
        sync_lan::save_sync_set_work_key,
        sync_lan::save_sync_game_lan,
        sync_lan::save_sync_resolve_conflict,
        sync_lan::save_sync_resolve_compat,
        sync_lan::save_sync_set_hub_access,
        sync_cloud::profiles::save_sync_repositories,
        sync_cloud::profiles::save_sync_repository_configure,
        sync_cloud::profiles::save_sync_repository_set_paused,
        sync_cloud::profiles::save_sync_repository_remove,
        sync_cloud::profiles::save_sync_repository_test,
        sync_cloud::browse::save_sync_cloud_browse,
        sync_cloud::browse::save_sync_cloud_export_interactive,
        sync_cloud::browse::save_sync_cloud_export_all_interactive,
        sync_cloud::save_sync_cloud_status,
        sync_cloud::save_sync_cloud_configure,
        sync_cloud::save_sync_cloud_clear,
        sync_cloud::save_sync_cloud_test,
        sync_cloud::prefetch::save_sync_cloud_prefetch,
        sync_cloud::save_sync_cloud_probe,
        sync_cloud::save_sync_cloud_pending,
        sync_cloud::save_sync_cloud_retry_pending,
        sync_cloud::save_sync_cloud_generate_passphrase,
        sync_cloud::save_sync_cloud_export_passphrase,
        sync_cloud::save_sync_cloud_export_bundle,
        sync_cloud::save_sync_cloud_import_bundle,
        sync_cloud::save_sync_game_cloud,
        sync_cloud::save_sync_resolve_conflict_cloud,
        sync_cloud::save_sync_resolve_compat_cloud
    ]);
    let context = tauri::generate_context!();
    #[cfg(windows)]
    let context = {
        let mut context = context;
        #[cfg(debug_assertions)]
        {
            use tauri::utils::config::AppDirectoriesOverride;
            context.config_mut().identifier.push_str(".dev");
            context.config_mut().app.app_directories_override =
                Some(AppDirectoriesOverride::Root("./hitode-dev".into()));
        }
        if game_windows::tray::background_start()
            && let Some(main) = context
                .config_mut()
                .app
                .windows
                .iter_mut()
                .find(|w| w.label == "main")
        {
            main.create = false;
        }
        context
    };
    let app = builder
        .build(context)
        .expect("the launcher failed to start");
    #[cfg(target_os = "macos")]
    app.run(game::run_event);
    #[cfg(windows)]
    app.run(game_windows::tray::run_event);
    #[cfg(target_os = "ios")]
    app.run(|app, event| {
        if let tauri::RunEvent::Opened { urls } = event {
            for url in urls {
                sync_lan::receive_pairing_link(Some(app), url.as_str());
            }
        }
    });
    #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
    app.run(|_, _| {});
}
