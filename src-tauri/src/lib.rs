mod antigravity_sessions;
#[cfg(feature = "desktop")]
pub mod app_update;
pub mod archive_ledger;
pub mod atomic_file;
pub mod backup;
pub mod bundle;
pub mod claude_memory;
pub mod claude_sessions;
pub mod claude_transfer;
mod cline_sessions;
pub(crate) mod codex_app_server;
pub mod codex_delete_snapshot;
pub mod codex_projects;
pub mod codex_rollout_cwd;
pub(crate) mod codex_writer_guard;
#[cfg(feature = "desktop")]
pub mod commands;
pub mod content_search;
pub mod convert;
mod copilot_sessions;
pub mod cursor_agent_store;
pub mod cursor_blobs;
pub mod cursor_mutate;
pub mod cursor_sessions;
pub mod cursor_transfer;
mod dsh_sessions;
pub mod edit;
pub mod error;
pub mod family;
pub mod fs_ops;
mod grok_sessions;
mod hermes_sessions;
pub mod history;
pub mod logs_db;
pub mod markdown_export;
pub mod models;
pub(crate) mod mutation_journal;
pub mod opencode_edit;
pub mod opencode_sessions;
pub mod opencode_transfer;
pub mod path_safety;
pub mod paths;
mod pi_sessions;
pub mod preview_revision;
pub mod price_config;
pub mod provenance;
pub mod provider_sync;
mod qoder_sessions;
mod qwen_sessions;
mod readonly_source;
pub(crate) mod release_channel;
pub mod repair;
pub mod rollout;
pub mod search_diagnostics;
pub mod session_usage;
pub mod sessions;
pub mod settings;
pub mod state_db;
pub mod stats;
pub mod usage_export;
pub mod webui;
pub mod workbench_index;
pub mod workbench_scan;
mod workbuddy_sessions;
mod zcode_sessions;

#[cfg(feature = "desktop")]
use tauri::Manager;

#[cfg(feature = "desktop")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_fs::init())
        .manage(std::sync::Arc::new(family::FamilyLock::default()))
        .setup(|_app| {
            session_usage::configure_cache_path(
                _app.path().app_config_dir()?.join("usage-cache-v1.json"),
            );
            workbench_index::configure_index_path(
                _app.path()
                    .app_config_dir()?
                    .join("search-index")
                    .join("registry.sqlite3"),
            )?;
            app_update::cleanup_stale_update_dirs();
            #[cfg(debug_assertions)]
            {
                if let Some(win) = _app.get_webview_window("main") {
                    win.open_devtools();
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            settings::get_settings,
            settings::save_settings,
            settings::app_version,
            app_update::check_app_update,
            app_update::install_app_update,
            settings::default_codex_dir,
            settings::default_claude_dir,
            settings::default_qoder_dir,
            settings::default_workbuddy_dir,
            settings::default_grok_dir,
            settings::default_dsh_dir,
            settings::default_hermes_dir,
            settings::default_zcode_dir,
            settings::default_qwen_dir,
            settings::default_cline_dir,
            settings::default_copilot_dir,
            settings::default_antigravity_dir,
            settings::default_pi_dir,
            settings::default_opencode_dir,
            settings::default_cursor_dir,
            settings::validate_codex_dir,
            settings::validate_claude_dir,
            settings::validate_opencode_dir,
            settings::validate_cursor_dir,
            fs_ops::reveal_cwd,
            fs_ops::open_latest_release_page,
            fs_ops::copy_resume_command,
            commands::list_sessions,
            commands::start_session_usage,
            commands::session_usage_status,
            commands::session_usage_cache_status,
            commands::rebuild_session_usage_cache,
            commands::cancel_session_usage,
            commands::save_usage_csv,
            commands::save_usage_prices,
            commands::read_usage_prices,
            commands::start_workbench_scan,
            commands::workbench_scan_status,
            commands::cancel_workbench_scan,
            commands::group_sessions_by_project,
            commands::search_sessions,
            commands::start_content_search,
            commands::start_workbench_content_search,
            commands::cached_workbench_sessions,
            commands::content_search_status,
            commands::active_content_search,
            commands::cancel_content_search,
            commands::set_archived,
            commands::rename_session,
            commands::move_session_cwd,
            commands::delete_session,
            commands::delete_sessions,
            commands::compact_cursor_database,
            commands::diagnose_cursor_residue,
            commands::prune_cursor_residue,
            commands::preview_session_head,
            commands::preview_session_range,
            commands::preview_session_range_guarded,
            commands::preview_session_user_prompts,
            commands::preview_session_user_prompts_guarded,
            commands::preview_session_meta,
            commands::list_claude_memory_projects,
            commands::list_claude_memory_files,
            commands::read_claude_memory_file,
            commands::save_claude_memory_file,
            commands::rename_claude_memory_file,
            commands::delete_claude_memory_file,
            commands::plan_session_event_deletion,
            commands::edit_session_event_text,
            commands::delete_session_events,
            commands::undo_last_session_edit,
            commands::restore_session_edit_snapshot,
            commands::session_edit_history,
            commands::export_session_markdown,
            commands::create_backup,
            commands::list_backups,
            commands::list_delete_snapshots,
            commands::inspect_delete_snapshot,
            commands::verify_delete_snapshot,
            commands::restore_delete_snapshot,
            commands::open_backup,
            commands::restore_session,
            commands::restore_all,
            commands::delete_backup,
            commands::verify_backup,
            commands::stats_snapshot,
            commands::read_preview_image,
            commands::get_provider_info,
            commands::diagnose_project_configs,
            commands::repair_project_configs,
            commands::diagnose_codex_state,
            commands::repair_session_index,
            commands::rebuild_threads_table,
            commands::prune_orphan_entries,
            commands::backfill_archive_origins,
            commands::get_archive_ledger,
            commands::set_archive_origin,
            commands::diagnose_claude_history_orphans,
            commands::prune_claude_history_orphans,
            commands::diagnose_claude_gui_visibility,
            commands::repair_claude_gui_visibility,
            commands::clone_session_for_provider,
            commands::convert_session_provider,
            commands::fork_session_at_event,
            commands::duplicate_session,
            commands::get_provider_sync_plan,
            commands::batch_clone_for_current_provider,
            commands::start_provider_sync,
            commands::provider_sync_status,
            commands::active_provider_sync,
            commands::rollback_family_active,
            commands::delete_family_branch,
            commands::get_family_branch_sync_states,
            commands::sync_branch_into_active,
            commands::sync_active_into_branch,
            commands::get_family_store,
            commands::verify_family_integrity,
            commands::get_session_family_overlay,
            commands::export_session_bundles,
            commands::export_all_bundles,
            commands::list_bundles,
            commands::verify_bundles,
            commands::import_session_bundles,
            commands::pack_bundles_zip,
            commands::unpack_zip,
            commands::unpack_zip_to_temp,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod source_batch_tests;
