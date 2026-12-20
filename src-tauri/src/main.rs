// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod shell;

// core modules
mod shortcuts;
mod indexer;
mod launcher;
mod search;
mod history;
mod ranking;
mod commands;
mod index_engine;
mod watcher;
mod currency;
mod system_info;
mod process;
mod byte_link;

use std::sync::{Arc, Mutex};
use indexer::{scan_items, get_base_scan_paths};
use search::{search_items, AppCache, IndexState, CommandState};
use launcher::{launch_app, reveal_in_explorer, check_app_running};
use history::HistoryManager;
use commands::CommandRegistry;
use index_engine::IndexEngine;
use shortcuts::{ShortcutManager, save_shortcut, clear_shortcuts};

// types
struct ShortcutEnabled(Arc<Mutex<bool>>);

use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, Modifiers, Code, ShortcutState};
use tauri_plugin_autostart::ManagerExt;
use tauri::{AppHandle, Manager, Emitter};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{TrayIconBuilder, TrayIconEvent, MouseButton};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
use windows::core::PCWSTR;

fn show_error_and_exit(title: &str, message: &str) -> ! {
    let title_u16: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    let message_u16: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();

    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(message_u16.as_ptr()),
            PCWSTR(title_u16.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
    std::process::exit(1);
}

// tauri commands
#[tauri::command]
fn toggle_window(app_handle: AppHandle) {
    // Window ops can fail transiently (e.g. during display changes). With
    // `panic = "abort"` in release an unwrap here would kill the launcher.
    if let Some(window) = app_handle.get_webview_window("main") {
        if window.is_visible().unwrap_or(false) {
            let _ = window.hide();
        } else {
            let _ = window.emit("window-shown", ());
            let _ = window.show();
            let _ = window.set_focus();
        }
    }
}

#[tauri::command]
fn hide_window(app_handle: AppHandle) {
    if let Some(window) = app_handle.get_webview_window("main") {
        let _ = window.hide();
    }
}


#[tauri::command]
fn remove_from_history(
    path: String,
    history_manager: tauri::State<'_, HistoryManager>,
    cache: tauri::State<'_, AppCache>,
) {
    let mut paths_to_remove = vec![path.clone()];
    {
        let items = cache.apps.lock().unwrap();
        let path_lookup = cache.path_lookup.lock().unwrap();

        let target_idx = path_lookup.get(&path).copied().or_else(|| {
            items.iter().position(|i| i.path == path || i.alternate_paths.contains(&path))
        });

        if let Some(idx) = target_idx {
            if let Some(item) = items.get(idx) {
                paths_to_remove.push(item.path.clone());
                paths_to_remove.extend(item.alternate_paths.clone());
            }
        }
    }

    for p in paths_to_remove {
        history_manager.remove_entry(&p);
    }
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            // ── Auto-launch ──────────────────────────────────────────────────
            let _ = app.handle().autolaunch().enable();

            // ── Global shortcut: Ctrl + Space ────────────────────────────────
            let ctrl_space = Shortcut::new(Some(Modifiers::CONTROL), Code::Space);
            if let Err(_e) = app.global_shortcut().register(ctrl_space) {
               show_error_and_exit(
                "Shortcut Conflict",
                "The Ctrl+Space shortcut is already in use. Please close any other instances of Spotlight-Win"
               ) 
            }

            // ── History ──────────────────────────────────────────────────────
            let history_manager = HistoryManager::new(app);
            app.manage(history_manager);

            // ── Shortcuts ────────────────────────────────────────────────────
            let shortcut_manager = ShortcutManager::new(app.handle());
            app.manage(shortcut_manager);

            // ── Tantivy Index ──────────────────────────────────────────────
            let mut index_dir = app.path().app_data_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("."));
            index_dir.push("spotlight_index");
            let engine_result = IndexEngine::open(&index_dir);
            let engine = match engine_result {
                Ok(e) => Arc::new(e),
                Err(_e) => show_error_and_exit(
                    "Search Engine Error",
                    "Failed to open the search index,  This usually means another instance of the app is already running."
                )
            };

            // ── Icon Cache ──────────────────────────────────────────────────
            let icon_cache = Arc::new(indexer::IconCache::new(app.handle()));

            // ── In-memory cache for instant first-keystroke response ────────
            let items = scan_items(Some(&icon_cache));
            let mut lookup = std::collections::HashMap::with_capacity(items.len() * 2);
            let mut app_indices = Vec::new();
            for (idx, item) in items.iter().enumerate() {
                lookup.insert(item.path.clone(), idx);
                for alt_path in &item.alternate_paths {
                    lookup.insert(alt_path.clone(), idx);
                }
                if item.category == "APP" {
                    app_indices.push(idx);
                }
            }
            let cache_arc = Arc::new(Mutex::new(items));
            let path_lookup_arc = Arc::new(Mutex::new(lookup));
            let app_indices_arc = Arc::new(Mutex::new(app_indices));

            app.manage(AppCache {
                apps: cache_arc.clone(),
                path_lookup: path_lookup_arc.clone(),
                app_indices: app_indices_arc.clone(),
            });

            // ── Initial bulk index & Vacuum (background — non-blocking) ─────
            {
                let engine_clone = engine.clone();
                let initial_items = cache_arc.lock().unwrap().clone();
                std::thread::spawn(move || {
                    // Always rebuild from the fresh scan. Comparing document counts
                    // missed renames and left deleted files in the index forever.
                    let _ = engine_clone.replace_all(&initial_items);

                    // Run a disk vacuum on every boot to prune old tantivy cache
                    engine_clone.vacuum();
                });
            }

            // ── Global Shortcut Enabled State ──────────────────────────────
            app.manage(ShortcutEnabled(Arc::new(Mutex::new(true))));

            // ── Tantivy state ──────────────────────────────────────────────
            app.manage(IndexState(engine.clone()));

            // ── Command registry ───────────────────────────────────────────
            app.manage(CommandState(CommandRegistry::new()));

            // ── File watcher (background) ──────────────────────────────────
            {
                // Start Menu, shared desktop and the user's own folders (Desktop,
                // Downloads, Documents, …) so new files appear without a restart.
                // Drive roots are never watched recursively: that was the main
                // cause of high CPU. Drive roots have no parent component.
                let mut watch_paths: Vec<String> = get_base_scan_paths()
                    .into_iter()
                    .chain(indexer::user_scan_dirs())
                    .filter(|p: &std::path::PathBuf| p.parent().is_some())
                    .map(|p: std::path::PathBuf| p.to_string_lossy().to_string())
                    .collect();
                watch_paths.sort_by_key(|p| p.to_lowercase());
                watch_paths.dedup_by_key(|p| p.to_lowercase());

                watcher::start_watcher(
                    engine.clone(),
                    cache_arc.clone(),
                    path_lookup_arc.clone(),
                    app_indices_arc.clone(),
                    icon_cache.clone(),
                    watch_paths,
                );
            }

            // ── System Tray ──────────────────────────────────────────────────
            let show_i = MenuItem::with_id(app, "show", "Show Spotlight", true, None::<&str>)?;
            let pause_i = MenuItem::with_id(app, "pause", "Pause Global Shortcut", true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "Quit Spotlight", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &pause_i, &quit_i])?;
            let pause_item = pause_i.clone();

            let mut tray = TrayIconBuilder::new()
                .tooltip(concat!("Spotlight ", env!("CARGO_PKG_VERSION"), " — Ctrl+Space"))
                .menu(&menu);
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            let _tray = tray
                .on_menu_event(move |app, event| {
                    match event.id.as_ref() {
                        "show" => {
                            toggle_window(app.clone());
                        }
                        "pause" => {
                            let state = app.state::<ShortcutEnabled>();
                            let mut enabled = state.0.lock().unwrap();
                            *enabled = !*enabled;
                            
                            let new_text = if *enabled { "Pause Global Shortcut" } else { "Resume Global Shortcut" };
                            // The item lives in the tray menu, not `app.menu()`.
                            let _ = pause_item.set_text(new_text);
                        }
                        "quit" => {
                            app.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|app, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, .. } = event {
                        toggle_window(app.app_handle().clone());
                    }
                })
                .build(app)?;

            // ── Byte link (local named pipe) ─────────────────────────────────
            byte_link::start(app.handle().clone());

            Ok(())
        })
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        // shortcuts
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    let state = app.state::<ShortcutEnabled>();
                    let is_manual_enabled = *state.0.lock().unwrap();

                    if is_manual_enabled 
                        && shortcut.matches(Modifiers::CONTROL, Code::Space)
                        && event.state() == ShortcutState::Pressed
                    {
                        toggle_window(app.clone());
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            search_items,
            launch_app,
            check_app_running,
            toggle_window,
            hide_window,
            save_shortcut,
            clear_shortcuts,
            remove_from_history,
            reveal_in_explorer,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
