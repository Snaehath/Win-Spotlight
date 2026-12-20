use std::os::windows::process::CommandExt;
use tauri::{State, AppHandle};
use crate::history::HistoryManager;
use crate::search::{lock, AppCache, CommandState};
use crate::commands::execute_command_result;

// launcher
#[tauri::command]
pub fn launch_app(
    path: String,
    _app_handle: AppHandle,
    history_manager: State<'_, HistoryManager>,
    _index_state: State<'_, crate::search::IndexState>,
    cache: State<'_, AppCache>,
    cmd_state: State<'_, CommandState>,
) -> Result<bool, String> {
    if let Some(query) = path.strip_prefix("COMMAND:") {
        // Handle raw URLs from shortcuts or intent detection
        if query.starts_with("http") {
            use crate::commands::CommandResult;
            let _ = execute_command_result(CommandResult::Launch("https".to_string(), vec![query.to_string()]))?;
            return Ok(true);
        }

        if let Some(result) = cmd_state.0.handle(query) {
            let _ = execute_command_result(result)?;
            return Ok(true);
        }
    }

    if path.starts_with("http://") || path.starts_with("https://") {
        // Persist to adaptive JSON history (for Recents UI + Time Ranking)
        history_manager.record_launch(path.clone());
        crate::shell::open_path_or_url(&path)?;
        return Ok(true); // Hide window
    }

    if let Err(e) = open_indexed(&cache, &history_manager, &path, crate::shell::open_path_or_url) {
        // The window has always counted failed attempts as launches too.
        history_manager.record_launch(path);
        return Err(match e {
            OpenError::NotIndexed => "Path validation failed: Path not present in search index. Launch aborted for security.".to_string(),
            OpenError::NotFound => "Path validation failed: File no longer exists on disk.".to_string(),
            OpenError::Failed(message) => message,
        });
    }

    Ok(true) // Hide window
}

#[derive(Debug, PartialEq)]
pub enum OpenError {
    NotIndexed,
    NotFound,
    Failed(String),
}

/// Checks that `path` is in the search index and still exists on disk.
pub fn check_indexed(cache: &AppCache, path: &str) -> Result<(), OpenError> {
    // Every indexed path and alternate path is a key in `path_lookup`.
    if !lock(&cache.path_lookup).contains_key(path) {
        return Err(OpenError::NotIndexed);
    }
    if !std::path::Path::new(path).exists() {
        return Err(OpenError::NotFound);
    }
    Ok(())
}

/// Opens an indexed item with `open` and records the launch once it succeeds.
/// Commands and URLs are never in the index, so they can't be opened here.
pub fn open_indexed(
    cache: &AppCache,
    history_manager: &HistoryManager,
    path: &str,
    open: impl Fn(&str) -> Result<(), String>,
) -> Result<(), OpenError> {
    check_indexed(cache, path)?;
    open(path).map_err(OpenError::Failed)?;
    history_manager.record_launch(path.to_string());
    Ok(())
}

#[tauri::command]
pub fn reveal_in_explorer(path: String) -> Result<(), String> {
    if !std::path::Path::new(&path).exists() {
        return Err("File does not exist".to_string());
    }

    // explorer.exe /select,"path" highlights the file in its folder
    std::process::Command::new("explorer.exe")
        .args(["/select,", &path])
        .creation_flags(0x08000000)
        .spawn()
        .map_err(|e| e.to_string())?;

    Ok(())
}

#[tauri::command]
pub fn check_app_running(path: String) -> Result<Option<crate::process::RunningAppInfo>, String> {
    let lower = path.to_lowercase();
    if !lower.ends_with(".exe") && !lower.ends_with(".lnk") {
        return Ok(None);
    }
    Ok(crate::process::check_app_is_running(&path))
}
