pub mod modules;

use modules::{
    acp, agent, archive, attachments, clipboard, fs, git, history, net, opener, pdf, pty, secrets,
    shell, tf_command, tf_operations, workspace,
};
use std::sync::Mutex;
use tauri::{Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
#[cfg(target_os = "macos")]
use tauri::{PhysicalPosition, WindowEvent};
use tauri_plugin_window_state::StateFlags;

/// Drained on first read so HMR / re-mounts can't replay the launch dir.
#[derive(Default)]
struct LaunchDir(Mutex<Option<String>>);

#[tauri::command]
fn get_launch_dir(state: State<'_, LaunchDir>) -> Option<String> {
    state.0.lock().expect("LaunchDir mutex poisoned").take()
}

fn parse_launch_dir() -> Option<String> {
    for arg in std::env::args().skip(1) {
        if arg.starts_with('-') {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(&arg) else {
            continue;
        };
        if !canon.is_dir() {
            continue;
        }
        return Some(crate::modules::fs::to_canon(&canon));
    }
    None
}

#[tauri::command]
async fn open_settings_window(app: tauri::AppHandle, tab: Option<String>) -> Result<(), String> {
    let url_path = match tab.as_deref() {
        Some(t) if !t.is_empty() => format!("settings.html?tab={}", t),
        _ => "settings.html".to_string(),
    };

    if let Some(window) = app.get_webview_window("settings") {
        let _ = window.set_always_on_top(true);
        let _ = window.show();
        let _ = window.set_focus();
        if let Some(t) = tab.as_deref().filter(|s| !s.is_empty()) {
            // emit() serializes via JSON — no string-escape footgun, unlike
            // eval() with format!(). Frontend listens via Tauri event API.
            let _ = window.emit("terax:settings-tab", t);
        }
        return Ok(());
    }

    let builder = WebviewWindowBuilder::new(&app, "settings", WebviewUrl::App(url_path.into()))
        .title("Settings")
        .inner_size(900.0, 700.0)
        .min_inner_size(820.0, 620.0)
        .resizable(true)
        .visible(false)
        // Keep settings above the main app window so it doesn't get hidden
        // when the user clicks back into the editor or terminal (#33).
        .always_on_top(true);

    // Tie lifecycle to the main window so settings minimizes/closes with it.
    // macOS: skip parent() — child + always_on_top leaves the settings webview
    // behind the main window except while the parent is being dragged (#33).
    #[cfg(not(target_os = "macos"))]
    let builder = if let Some(main) = app.get_webview_window("main") {
        builder.parent(&main).map_err(|e| e.to_string())?
    } else {
        builder
    };

    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true);

    // On Linux/Windows we render our own titlebar, so drop native chrome
    // and make the window transparent.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    let builder = builder.decorations(false).transparent(true);

    let _window = builder.build().map_err(|e| e.to_string())?;

    // Some Linux compositors (GNOME/Mutter with CSD-by-default) ignore the
    // builder-time decorations flag — re-assert it after realize.
    #[cfg(target_os = "linux")]
    {
        let _ = _window.set_decorations(false);
    }

    #[cfg(target_os = "macos")]
    if let Some(main) = app.get_webview_window("main") {
        if let (Ok(main_pos), Ok(main_size), Ok(settings_size)) = (
            main.outer_position(),
            main.outer_size(),
            _window.outer_size(),
        ) {
            let x = main_pos.x
                + ((main_size.width as i32).saturating_sub(settings_size.width as i32)) / 2;
            let y = main_pos.y
                + ((main_size.height as i32).saturating_sub(settings_size.height as i32)) / 2;
            let _ = _window.set_position(PhysicalPosition::new(x, y));
        } else {
            let _ = _window.center();
        }
    }

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let cli_dir = parse_launch_dir();
    workspace::init_launch_cwd(cli_dir.as_deref());

    tauri::Builder::default()
        .plugin(tauri_plugin_process::init())
        // Skip restoring VISIBLE — frontend calls window.show() after first
        // paint so the user never sees a transparent window-shadow flash on
        // Windows/Linux.
        .plugin(
            tauri_plugin_window_state::Builder::new()
                .with_state_flags(StateFlags::all() & !StateFlags::VISIBLE)
                .build(),
        )
        .plugin(tauri_plugin_autostart::Builder::new().build())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(tauri_plugin_log::log::LevelFilter::Info)
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .setup(|_app| {
            modules::conversation_memory::session_startup(_app.handle())
                .map_err(std::io::Error::other)?;
            // The authoritative terax-settings.json is owned solely by the
            // native atomic settings/CAS layer. NEVER load a second
            // tauri-plugin-store cache for that same filename: Store's app
            // Exit hook saves even a disable_auto_save cache and can
            // overwrite a newer CAS commit or corruption/recovery artifact.
            // The plugin remains installed for OTHER Store-owned files;
            // frontend settings use the existing native IPC read/write.
            modules::self_hosted_profiles::self_hosted_profiles_startup_storage_check(
                _app.handle()
            ).map_err(std::io::Error::other)?;
            // Trusted-process opt-in only. No IPC command to enable a recorder,
            // no model, network, or timeout changes. The bounded nonblocking
            // queue prevents slow diagnostic consumers from blocking reqwest.
            let diagnostic_run = if std::env::var_os(net::inference::delivery::ONE_MUSE_RUN_ENV).is_some() {
                let run_id = std::env::var(net::inference::delivery::ONE_MUSE_RUN_ENV)
                    .map_err(|_| std::io::Error::other("Invalid diagnostic run ID"))?;
                if !net::inference::delivery::valid_run_id(&run_id) {
                    return Err(std::io::Error::other("Invalid diagnostic run ID").into());
                }
                Some(run_id)
            } else {
                None
            };
            if diagnostic_run.is_some() || std::env::var("CLACK_LOCAL_DELIVERY_DIAGNOSTIC").as_deref() == Ok("1") {
                let handle = _app.handle().clone();
                let (sender, mut receiver) = tokio::sync::mpsc::channel(2048);
                let dropped = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                let loss_reader = dropped.clone();
                let loss_run = diagnostic_run.clone();
                tauri::async_runtime::spawn(async move {
                    let started = std::time::Instant::now();
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
                    loop {
                        tokio::select! {
                            Some(event) = receiver.recv() => {
                                let _ = handle.emit("clack-local-delivery", event);
                            }
                            _ = tick.tick() => {
                                use std::sync::atomic::Ordering;
                                let lost = loss_reader.swap(0, Ordering::Relaxed);
                                if lost > 0 {
                                    let receipt = net::inference::delivery::loss_receipt(lost,
                                        started.elapsed().as_micros().min(u64::MAX as u128) as u64,
                                        loss_run.as_deref());
                                    let _ = handle.emit("clack-local-delivery", receipt);
                                }
                            }
                            else => break,
                        }
                    }
                });
                let sink = move |row| {
                    if sender.try_send(row).is_err() {
                        use std::sync::atomic::Ordering;
                        dropped.fetch_add(1, Ordering::Relaxed);
                    }
                };
                let capture = match diagnostic_run {
                    Some(run_id) => net::inference::delivery::DeliveryCapture::for_run(run_id, sink)
                        .ok_or_else(|| std::io::Error::other("Invalid diagnostic capture"))?,
                    None => net::inference::delivery::DeliveryCapture::new(sink),
                };
                if !_app.manage(capture) {
                    return Err(std::io::Error::other("Diagnostic capture already registered").into());
                }
            }
            // macOS skips parent() for the settings window, so tie its lifecycle
            // to the main window here instead. Other platforms keep parent().
            #[cfg(target_os = "macos")]
            if let Some(main) = _app.get_webview_window("main") {
                let handle = _app.handle().clone();
                main.on_window_event(move |event| {
                    if matches!(
                        event,
                        WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed
                    ) {
                        if let Some(settings) = handle.get_webview_window("settings") {
                            let _ = settings.close();
                        }
                    }
                });
            }
            Ok(())
        })
        .manage(pty::PtyState::default())
        .manage(shell::ShellState::default())
        .manage(secrets::SecretsState::default())
        .manage(modules::inference_probe::ProbeState::default())
        .manage(net::inference::InferenceState::default())
        .manage(modules::conversation_memory::MemoryState::default())
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::Destroyed) {
                window
                    .state::<net::inference::InferenceState>()
                    .close_owner(window.label());
            }
        })
        .manage(fs::watch::FsWatchState::default())
        .manage(tf_command::TfCommandState::default())
        .manage(tf_operations::TfOperationState::default())
        .manage(net::tf_web::TfWebState::default())
        .manage(net::tf_browser::TfBrowserState::default())
        .manage(modules::conversation_memory::project::freshness::FreshnessState::default())
        .manage(history::HistoryState::default())
        .manage(fs::grep::ContentSearchState::default())
        .manage({
            let registry = workspace::WorkspaceRegistry::default();
            workspace::bootstrap_registry(&registry);
            if let Some(ref launch_dir) = cli_dir {
                let _ = registry.authorize(launch_dir);
            }
            registry
        })
        .manage(LaunchDir(Mutex::new(cli_dir)))
        .invoke_handler({
            let handler: Box<dyn Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync> =
                Box::new(tauri::generate_handler![
            pty::pty_open,
            pty::pty_write,
            pty::pty_resize,
            pty::pty_close,
            pty::pty_close_all,
            pty::pty_has_foreground_process,
            pty::pty_has_foreground_job,
            pty::pty_shell_name,
            attachments::attachment_store_put,
            attachments::attachment_store_get,
            attachments::attachment_store_inspect,
            attachments::attachment_store_reconcile,
            modules::conversation_memory::conversation_memory_load,
            modules::conversation_memory::checkpoint::conversation_checkpoint_observe,
            modules::conversation_memory::checkpoint::conversation_checkpoint_prepare,
            modules::conversation_memory::checkpoint::conversation_checkpoint_validate,
            modules::conversation_memory::checkpoint::conversation_checkpoint_restore,
            modules::conversation_memory::conversation_memory_rebase,
            modules::conversation_memory::target_context::target_context_begin,
            modules::conversation_memory::target_context::target_context_cancel,
            modules::conversation_memory::target_context::target_context_preview,
            modules::conversation_memory::target_context::target_context_commit,
            modules::conversation_memory::target_context::target_context_load,
            modules::conversation_memory::reasoning_effort::conversation_effort_set,
            modules::conversation_memory::fallback::conversation_fallback_describe,
            modules::conversation_memory::fallback::conversation_fallback_set,
            modules::conversation_memory::fallback::conversation_fallback_begin,
            modules::conversation_memory::fallback::conversation_fallback_boundary,
            modules::conversation_memory::custom_tools::custom_tools_load,
            modules::conversation_memory::custom_tools::custom_tools_validate,
            modules::conversation_memory::custom_tools::custom_tools_change,
            modules::conversation_memory::custom_tools::custom_tools_propose,
            modules::conversation_memory::custom_tools::functions::custom_tools_import_wasi,
            modules::conversation_memory::custom_tools::mcp::mcp_connections_load,
            modules::conversation_memory::custom_tools::mcp::mcp_connection_change,
            modules::conversation_memory::custom_tools::mcp::mcp_connection_connect,
            modules::conversation_memory::custom_tools::mcp::mcp_connection_disconnect,
            modules::conversation_memory::custom_tools::mcp::mcp_connection_credential,
            modules::conversation_memory::custom_tools::execution::custom_tool_prepare,
            modules::conversation_memory::custom_tools::execution::custom_tool_execute,
            modules::conversation_memory::custom_tools::execution::custom_tool_cancel,
            modules::conversation_memory::custom_tools::execution::custom_tool_history,
            modules::conversation_memory::conversation_memory_sources,
            modules::conversation_memory::conversation_memory_extract_sources,
            modules::conversation_memory::retrieval::conversation_memory_retrieve,
            modules::conversation_memory::project::project_memory_load,
            modules::conversation_memory::project::project_memory_propose,
            modules::conversation_memory::project::project_memory_decide,
            modules::conversation_memory::mission_decisions::conversation_mission_confirm_decision,
            modules::conversation_memory::project::project_memory_inspect,
            modules::conversation_memory::project::freshness::project_memory_verify,
            modules::conversation_memory::project::freshness::project_memory_revalidate,
            modules::conversation_memory::project::freshness::retrieval::scoped_evidence_retrieve,
            modules::conversation_memory::conversation_memory_evidence,
            modules::conversation_memory::conversation_memory_commit,
            modules::conversation_memory::conversation_memory_cancel,
            modules::conversation_memory::conversation_source_set,
            modules::conversation_memory::conversation_source_delete,
            modules::conversation_memory::conversation_session_entries,
            modules::conversation_memory::peer_ledger::peer_ledger_read,
            modules::conversation_memory::peer_ledger::peer_ledger_commit,
            modules::conversation_memory::conversation_session_get,
            modules::conversation_memory::conversation_session_active,
            archive::attachment_archive_inspect,
            archive::attachment_archive_read_entry,
            pdf::attachment_pdf_extract,
            fs::tree::list_subdirs,
            fs::tree::fs_read_dir,
            fs::file::fs_read_file,
            fs::file::fs_read_attachment,
            fs::file::fs_write_file,
            fs::file::fs_stat,
            fs::file::fs_canonicalize,
            fs::mutate::fs_create_file,
            fs::mutate::fs_create_dir,
            fs::mutate::fs_rename,
            fs::mutate::fs_delete,
            fs::mutate::fs_copy,
            fs::watch::fs_watch_add,
            fs::watch::fs_watch_remove,
            fs::search::fs_search,
            fs::search::fs_list_files,
            fs::grep::fs_grep,
            fs::grep::fs_grep_interactive,
            fs::grep::fs_glob,
            git::commands::git_resolve_repo,
            git::commands::git_panel_snapshot,
            git::commands::git_status,
            git::commands::git_diff,
            git::commands::git_diff_content,
            git::commands::git_stage,
            git::commands::git_unstage,
            git::commands::git_discard,
            git::commands::git_commit,
            git::commands::git_fetch,
            git::commands::git_pull_ff_only,
            git::commands::git_push,
            git::commands::git_log,
            git::commands::git_show_commit,
            git::commands::git_commit_files,
            git::commands::git_commit_file_diff,
            git::commands::git_remote_url,
            git::commands::git_agent_worktree_create,
            git::commands::git_agent_worktree_capture,
            git::commands::git_agent_worktree_inspect,
            git::commands::git_agent_worktree_cleanup,
            git::commands::git_agent_worktree_remove,
            git::commands::git_agent_patch_apply,
            shell::shell_run_command,
            tf_command::tf_command_prepare,
            tf_command::tf_command_approve,
            tf_command::tf_command_execute,
            tf_command::tf_command_cancel,
            tf_operations::tf_operation_prepare,
            tf_operations::tf_operation_approve,
            tf_operations::tf_operation_execute,
            tf_operations::tf_operation_cancel,
            net::tf_web::tf_web_prepare,
            net::tf_web::tf_web_approve,
            net::tf_web::tf_web_execute,
            net::tf_web::tf_web_cancel,
            net::tf_web::tf_web_provider_status,
            net::tf_browser::tf_browser_prepare,
            net::tf_browser::tf_browser_approve,
            net::tf_browser::tf_browser_execute,
            net::tf_browser::tf_browser_cancel,
            net::tf_browser::tf_browser_status,
            shell::shell_identity,
            shell::shell_session_open,
            shell::shell_session_run,
            shell::verification::agent_workspace_fingerprint,
            shell::shell_session_close,
            shell::shell_bg_spawn,
            shell::shell_bg_logs,
            shell::shell_bg_kill,
            shell::shell_bg_list,
            workspace::wsl_list_distros,
            workspace::wsl_default_distro,
            workspace::wsl_home,
            workspace::workspace_authorize,
            workspace::workspace_current_dir,
            clipboard::clipboard_write_text,
            clipboard::clipboard_read_text,
            opener::open_path_externally_checked,
            opener::reveal_path_in_system_file_explorer_checked,
            get_launch_dir,
            open_settings_window,
            acp::acp_detect_providers,
            agent::agent_enable_claude_hooks,
            agent::agent_claude_hooks_status,
            secrets::secrets_get,
            secrets::secrets_set,
            secrets::secrets_delete,
            secrets::secrets_get_all,
            net::lm_ping,
            modules::remote_ssh::remote_ssh_connect,
            modules::remote_ssh::lifecycle::remote_ssh_acquire,
            modules::remote_ssh::lifecycle::remote_ssh_release,
            modules::remote_ssh::lifecycle::remote_ssh_heartbeat,
            modules::remote_ssh::remote_ssh_disconnect,
            modules::remote_ssh::remote_ssh_status,
            modules::self_hosted_profiles::self_hosted_profiles_compare_and_swap,
            modules::self_hosted_profiles::self_hosted_profiles_snapshot,
            modules::self_hosted_profiles::self_hosted_settings_entries,
            modules::self_hosted_profiles::self_hosted_settings_set,
            modules::self_hosted_profiles::self_hosted_settings_set_many,
            modules::self_hosted_profiles::self_hosted_profiles_qualification_begin,
            modules::self_hosted_profiles::self_hosted_profiles_qualification_prepare,
            modules::self_hosted_profiles::self_hosted_profiles_qualification_acknowledge,
            modules::self_hosted_profiles::self_hosted_profiles_qualification_cancel,
            modules::self_hosted_profiles::self_hosted_profiles_qualification_reconcile,
            modules::managed_local_runtime::managed_local_runtime_status,
            modules::hardware_profile::local_hardware_observation,
            modules::managed_local_runtime::managed_local_runtime_model_metadata,
            modules::managed_local_runtime::managed_local_runtime_inspect,
            modules::managed_local_runtime::managed_local_runtime_model_present,
            modules::managed_local_runtime::managed_local_runtime_import,
            modules::managed_local_runtime::managed_local_runtime_install_bundle,
            modules::managed_local_runtime::managed_local_runtime_install_cuda_bundles,
            modules::managed_local_runtime::managed_local_runtime_cuda_variant_status,
            modules::managed_local_runtime::managed_local_runtime_start,
            modules::managed_local_runtime::managed_local_runtime_stop,
            modules::managed_local_runtime::managed_local_runtime_route,
            modules::inference_probe::self_hosted_probe,
            modules::inference_probe::self_hosted_probe_cache,
            modules::inference_probe::self_hosted_probe_cancel,
            modules::inference_probe::context::self_hosted_context_lease,
            modules::inference_probe::context::self_hosted_context_runtime,
            modules::inference_probe::discovery::self_hosted_discover,
            net::ai_http_request,
            net::research::research_fetch_page,
            net::inference::ai_http_open,
            net::inference::ai_http_request_quiescent,
            net::inference::ai_http_cancel,
            net::inference::ai_http_preflight,
            net::inference::ai_http_stream,
            net::inference::ai_http_diagnostic_ready,
            history::history_suggest,
            history::history_commands,
            history::history_record,
            history::history_list,
        ]);
            move |invoke: tauri::ipc::Invoke<tauri::Wry>| {
                // The one-Muse run may issue only its one native streaming call.
                // Legacy HTTP and metadata probes use independent transports.
                if std::env::var_os(net::inference::delivery::ONE_MUSE_RUN_ENV).is_some()
                    && matches!(invoke.message.command(),
                        "ai_http_request" | "self_hosted_probe" | "self_hosted_discover")
                {
                    invoke.resolver.reject("diagnostic-other-route-denied");
                    return true;
                }
                handler(invoke)
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // An application-owned TF4 security presentation must be revoked
            // before the desktop event loop tears down. A pending native
            // dialog can never outlive its central one-use authority.
            if matches!(event, tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit) {
                app.state::<net::tf_browser::TfBrowserState>()
                    .shutdown_approvals();
            }
            if matches!(event, tauri::RunEvent::Exit) {
                modules::managed_local_runtime::shutdown();
                modules::remote_ssh::shutdown();
                app.state::<net::inference::InferenceState>().shutdown();
            }
        });
}
