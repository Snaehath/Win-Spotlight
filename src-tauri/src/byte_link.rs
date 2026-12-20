//! Byte link: a local named pipe that lets the Byte voice assistant search the
//! index and open results.
//!
//! Requests and responses are JSON objects, one per line. Only indexed items can
//! be opened; commands and URLs are refused. Queries and paths are never logged.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};

use crate::history::HistoryManager;
use crate::index_engine::IndexEngine;
use crate::indexer::{ItemType, SearchItem};
use crate::launcher::{check_app_running, check_indexed, open_indexed, reveal_in_explorer, OpenError};
use crate::search::{
    compact_name, compute_semantic_subtitle, file_stem_lower, search_index, AppCache, Hit,
    IndexFilter, IndexState, MatchKind, SearchLimits,
};

const PIPE_NAME: &str = r"\\.\pipe\spotlight-win.v1";
const PROTOCOL: u32 = 1;
const OPS: [&str; 5] = ["hello", "search", "open", "reveal", "is_running"];

const MAX_LINE: usize = 64 * 1024;
const MAX_CLIENTS: usize = 4;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

const DEFAULT_LIMIT: usize = 5;
const MAX_LIMIT: usize = 10;
/// Windows file names stop at 255 characters, so a longer query can't name one.
/// Without a cap, a 64 KB query would build thousands of index sub-queries.
const MAX_QUERY_CHARS: usize = 255;

type OpenFn = fn(&str) -> Result<(), String>;

// ── Requests ─────────────────────────────────────────────────────────────────

/// What a request needs from the app. Opening is injected so tests launch nothing.
struct Link<'a> {
    cache: &'a AppCache,
    engine: &'a IndexEngine,
    history: &'a HistoryManager,
    open: OpenFn,
    reveal: OpenFn,
}

#[derive(Debug)]
struct LinkError {
    code: &'static str,
    message: String,
}

impl LinkError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        LinkError { code, message: message.into() }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new("bad_request", message)
    }
}

impl From<OpenError> for LinkError {
    fn from(e: OpenError) -> Self {
        match e {
            OpenError::NotIndexed => Self::new("not_indexed", "That path is not in the search index"),
            OpenError::NotFound => Self::new("not_found", "That item no longer exists on disk"),
            OpenError::Failed(message) => Self::new("internal", message),
        }
    }
}

/// Answers one request line with one response line, without the newline.
fn dispatch(link: &Link, line: &[u8]) -> String {
    let Ok(request) = serde_json::from_slice::<Value>(line) else {
        return respond(None, Err(LinkError::bad_request("Request is not valid JSON")));
    };
    respond(request_id(&request), run(link, &request))
}

fn request_id(request: &Value) -> Option<u64> {
    request.get("id").and_then(Value::as_u64)
}

fn respond(id: Option<u64>, result: Result<Value, LinkError>) -> String {
    match result {
        Ok(data) => json!({ "id": id, "ok": true, "data": data }),
        Err(e) => json!({ "id": id, "ok": false, "error": { "code": e.code, "message": e.message } }),
    }
    .to_string()
}

fn run(link: &Link, request: &Value) -> Result<Value, LinkError> {
    if !request.is_object() {
        return Err(LinkError::bad_request("Request must be a JSON object"));
    }
    let op = str_field(request, "op")?.ok_or_else(|| LinkError::bad_request("Missing \"op\""))?;
    match op {
        "hello" => Ok(json!({
            "app": "spotlight-win",
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": PROTOCOL,
            "pid": std::process::id(),
            "ops": OPS,
        })),
        "search" => {
            let results = search(link, &SearchRequest::parse(request)?);
            Ok(json!({ "results": results }))
        }
        "open" => {
            open_indexed(link.cache, link.history, path_field(request)?, link.open)?;
            Ok(json!({ "opened": true }))
        }
        "reveal" => {
            let path = path_field(request)?;
            check_indexed(link.cache, path)?;
            (link.reveal)(path).map_err(OpenError::Failed)?;
            Ok(json!({ "revealed": true }))
        }
        "is_running" => {
            let path = path_field(request)?;
            check_indexed(link.cache, path)?;
            let info = check_app_running(path.to_string()).map_err(OpenError::Failed)?;
            Ok(json!({
                "running": info.is_some(),
                "app_name": info.as_ref().map(|i| &i.app_name),
                "exe_name": info.as_ref().map(|i| &i.exe_name),
            }))
        }
        _ => Err(LinkError::new("unknown_op", "Unknown \"op\"")),
    }
}

/// Reads an optional string field. Missing and `null` mean the same thing.
fn str_field<'a>(request: &'a Value, name: &str) -> Result<Option<&'a str>, LinkError> {
    match request.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(LinkError::bad_request(format!("\"{name}\" must be a string"))),
    }
}

fn path_field(request: &Value) -> Result<&str, LinkError> {
    let path = str_field(request, "path")?.ok_or_else(|| LinkError::bad_request("Missing \"path\""))?;
    // None of these are ever indexed. Refusing them here as well keeps system
    // commands out of reach whatever the index holds.
    let lower = path.trim_start().to_lowercase();
    if lower.starts_with("command:") || lower == "clear_shortcuts" || lower.contains("://") {
        return Err(OpenError::NotIndexed.into());
    }
    Ok(path)
}

// ── Search ───────────────────────────────────────────────────────────────────

struct SearchRequest {
    query: String,
    filter: IndexFilter,
    newest_first: bool,
    limit: usize,
}

impl SearchRequest {
    fn parse(request: &Value) -> Result<Self, LinkError> {
        let mut categories = match request.get("categories") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(list)) => list
                .iter()
                .map(|c| c.as_str().map(str::to_uppercase))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| LinkError::bad_request("\"categories\" must be a list of strings"))?,
            Some(_) => return Err(LinkError::bad_request("\"categories\" must be a list of strings")),
        };

        let mut nothing_allowed = false;
        let item_type = match str_field(request, "kind")?.unwrap_or("any") {
            "any" => None,
            "app" => {
                // "app" is itself a category, so both filters must allow it.
                nothing_allowed = !categories.is_empty() && !categories.iter().any(|c| c == "APP");
                categories = vec!["APP".to_string()];
                None
            }
            "file" => Some(ItemType::File),
            "folder" => Some(ItemType::Folder),
            _ => return Err(LinkError::bad_request("\"kind\" must be any, app, file or folder")),
        };

        let newest_first = match str_field(request, "sort")?.unwrap_or("relevance") {
            "relevance" => false,
            "modified" => true,
            _ => return Err(LinkError::bad_request("\"sort\" must be relevance or modified")),
        };

        let limit = match request.get("limit") {
            None | Some(Value::Null) => DEFAULT_LIMIT,
            Some(v) => match (v.as_u64(), v.as_i64()) {
                (Some(n), _) => n.clamp(1, MAX_LIMIT as u64) as usize,
                (None, Some(_)) => 1, // negative
                _ => return Err(LinkError::bad_request("\"limit\" must be a whole number")),
            },
        };

        let within = str_field(request, "within")?.map(str::trim).filter(|w| !w.is_empty());
        let query = str_field(request, "query")?.unwrap_or_default().trim().to_string();

        // An empty query needs `categories` or `within`; `kind` alone is too broad.
        let has_filter = within.is_some()
            || matches!(request.get("categories"), Some(Value::Array(list)) if !list.is_empty());
        if (query.is_empty() && !has_filter) || query.chars().count() > MAX_QUERY_CHARS {
            nothing_allowed = true;
        }

        Ok(SearchRequest {
            query,
            filter: IndexFilter { categories, item_type, within: within.map(compact_name) },
            newest_first,
            limit: if nothing_allowed { 0 } else { limit },
        })
    }
}

#[derive(Serialize)]
struct LinkResult {
    name: String,
    path: String,
    kind: &'static str,
    category: String,
    location: Option<String>,
    #[serde(rename = "match")]
    matched: &'static str,
    score: f64,
    modified: Option<i64>,
}

/// An index hit copied out of the cache, without its icon.
struct Found {
    name: String,
    path: String,
    item_type: ItemType,
    category: String,
    hit: Hit,
    modified: Option<i64>,
}

fn search(link: &Link, request: &SearchRequest) -> Vec<LinkResult> {
    if request.limit == 0 {
        return Vec::new();
    }

    // Filters and dates apply to every match, so nothing is cut until the end.
    // The cache locks are released before any file time is read.
    let limits = SearchLimits {
        results: if request.newest_first { usize::MAX } else { request.limit },
        ..SearchLimits::ALL
    };
    let mut found = search_index(
        link.cache,
        link.engine,
        link.history,
        &request.query,
        &request.filter,
        &limits,
        |item, hit| Found {
            name: item.name.clone(),
            path: item.path.clone(),
            item_type: item.item_type.clone(),
            category: item.category.clone(),
            hit,
            modified: None,
        },
    );

    found.retain_mut(|f| match modified_secs(&f.path) {
        Ok(modified) => {
            f.modified = modified;
            true
        }
        Err(Gone) => !request.newest_first,
    });
    if request.newest_first {
        // Stable, so equal times stay in relevance order. `None` sorts last.
        found.sort_by_key(|f| std::cmp::Reverse(f.modified));
        found.truncate(request.limit);
    }

    found.into_iter().map(|f| f.into_result(&request.query)).collect()
}

impl Found {
    fn into_result(self, query: &str) -> LinkResult {
        let matched = match_label(self.hit.kind, &self.name, &self.item_type, query);
        let item = SearchItem::new(self.name, self.path, None, self.item_type, self.category);
        LinkResult {
            location: compute_semantic_subtitle(&item),
            kind: match item.item_type {
                _ if item.category == "APP" => "app",
                ItemType::App => "app",
                ItemType::File => "file",
                ItemType::Folder => "folder",
            },
            matched,
            score: (f64::from(self.hit.score) * 10_000.0).round() / 10_000.0,
            modified: self.modified,
            name: item.name,
            path: item.path,
            category: item.category,
        }
    }
}

/// The match reason sent to Byte. Spoken queries have no underscores or dashes,
/// so "ace music flash" counts as a prefix of "ace_music_flash_00012.mp3". This
/// changes only the label; the score is the search window's own.
fn match_label(kind: MatchKind, name: &str, item_type: &ItemType, query: &str) -> &'static str {
    fn spaced(text: &str) -> String {
        let words = text.split(|c: char| c.is_whitespace() || matches!(c, '_' | '-' | '.'));
        words.filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
    }

    if !matches!(kind, MatchKind::Exact | MatchKind::Filter) {
        let name = name.to_lowercase();
        let stem = if *item_type == ItemType::File { file_stem_lower(&name) } else { &name };
        let query = spaced(&query.to_lowercase());
        if !query.is_empty() {
            let full = spaced(&name);
            if full == query || spaced(stem) == query {
                return "exact";
            }
            if full.starts_with(&query) {
                return "prefix";
            }
        }
    }
    match kind {
        MatchKind::Exact => "exact",
        MatchKind::Prefix => "prefix",
        MatchKind::Acronym => "acronym",
        MatchKind::Word => "word",
        MatchKind::Fuzzy => "fuzzy",
        MatchKind::Filter => "filter",
    }
}

/// The file no longer exists.
struct Gone;

/// Last modified time in Unix seconds, or `None` if it can't be read.
fn modified_secs(path: &str) -> Result<Option<i64>, Gone> {
    match std::fs::metadata(Path::new(path)) {
        Ok(meta) => Ok(meta.modified().ok().and_then(unix_secs)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Gone),
        Err(_) => Ok(None),
    }
}

fn unix_secs(time: SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).ok(),
        Err(before) => i64::try_from(before.duration().as_secs()).ok().map(|s| -s),
    }
}

// ── Pipe server ──────────────────────────────────────────────────────────────

/// Starts the link. If the pipe can't be created the app carries on without it.
pub fn start(app: AppHandle) {
    let handler = move |line: &[u8]| {
        let cache = app.state::<AppCache>();
        let engine = app.state::<IndexState>();
        let history = app.state::<HistoryManager>();
        let link = Link {
            cache: &cache,
            engine: &engine.0,
            history: &history,
            open: open_from_worker,
            reveal: |path| reveal_in_explorer(path.to_string()),
        };
        dispatch(&link, line)
    };
    tauri::async_runtime::spawn(async move {
        if let Err(e) = serve(PIPE_NAME, Arc::new(handler)).await {
            log(&format!("pipe unavailable, continuing without it: {e}"));
        }
    });
}

/// Opens a path from a worker thread. Some file handlers are COM objects, and
/// unlike the UI thread a worker has no COM apartment until it makes one.
fn open_from_worker(path: &str) -> Result<(), String> {
    use windows::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    // SAFETY: a successful CoInitializeEx is paired with CoUninitialize on this thread.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let result = crate::shell::open_path_or_url(path);
    if com.is_ok() {
        unsafe { CoUninitialize() };
    }
    result
}

/// `eprintln!` panics when stderr is closed, which would end the app.
fn log(message: &str) {
    let _ = writeln!(std::io::stderr(), "[Byte link] {message}");
}

trait Handler: Fn(&[u8]) -> String + Send + Sync + 'static {}
impl<F: Fn(&[u8]) -> String + Send + Sync + 'static> Handler for F {}

fn create_pipe(name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    ServerOptions::new()
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .create(name)
}

/// Accepts clients until the app exits. Returns only if the first pipe can't be
/// created, for example because another process already owns the name.
async fn serve(name: &str, handler: Arc<impl Handler>) -> std::io::Result<()> {
    let slots = Arc::new(Semaphore::new(MAX_CLIENTS));
    let mut pipe = create_pipe(name, true)?;

    loop {
        let connected = pipe.connect().await;

        // Replace the instance before serving this client, so the name always
        // exists and the next client can connect. A fifth client waits for a slot.
        let next = loop {
            match create_pipe(name, false) {
                Ok(next) => break next,
                Err(e) => {
                    log(&format!("could not create the next pipe: {e}"));
                    sleep(Duration::from_secs(1)).await;
                }
            }
        };
        let client = std::mem::replace(&mut pipe, next);
        if connected.is_err() {
            sleep(Duration::from_millis(100)).await; // never spin on a failing pipe
            continue;
        }

        let Ok(slot) = slots.clone().acquire_owned().await else { return Ok(()) };
        let handler = handler.clone();
        tokio::spawn(async move {
            // An error here only means the client went away.
            let _ = serve_client(client, handler, IDLE_TIMEOUT).await;
            drop(slot);
        });
    }
}

async fn serve_client(
    mut pipe: NamedPipeServer,
    handler: Arc<impl Handler>,
    idle: Duration,
) -> std::io::Result<()> {
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let line = match timeout(idle, read_line(&mut pipe, &mut buffer)).await {
            Ok(line) => line?,
            Err(_) => return Ok(()), // idle
        };
        match line {
            Line::Request(line) => {
                // Searching and launching block, so they run off the async threads.
                let line = Arc::new(line);
                let work = (handler.clone(), line.clone());
                let response = tokio::task::spawn_blocking(move || (work.0)(&work.1))
                    .await
                    .unwrap_or_else(|_| {
                        let id = serde_json::from_slice(&line).ok().and_then(|r| request_id(&r));
                        respond(id, Err(LinkError::new("internal", "The request failed")))
                    });
                write_line(&mut pipe, response, idle).await?;
            }
            Line::TooLong => {
                let error = LinkError::bad_request("Request line is longer than 64 KB");
                write_line(&mut pipe, respond(None, Err(error)), idle).await?;
                // Take in what is still being sent, so a client blocked on its
                // write gets to read the error.
                let mut rest = [0u8; 4096];
                let drain = async { while matches!(pipe.read(&mut rest).await, Ok(n) if n > 0) {} };
                let _ = timeout(Duration::from_secs(1), drain).await;
                return Ok(());
            }
            Line::Closed => return Ok(()),
        }
    }
}

enum Line {
    Request(Vec<u8>),
    TooLong,
    Closed,
}

/// Takes the next line out of `buffer`, reading more from the pipe as needed.
async fn read_line(pipe: &mut NamedPipeServer, buffer: &mut Vec<u8>) -> std::io::Result<Line> {
    let mut searched = 0;
    let mut chunk = [0u8; 4096];
    loop {
        let newline = buffer.iter().skip(searched).position(|&b| b == b'\n');
        if let Some(end) = newline.map(|offset| searched + offset) {
            if end > MAX_LINE {
                return Ok(Line::TooLong);
            }
            let rest = buffer.split_off(end + 1);
            let mut line = std::mem::replace(buffer, rest);
            line.pop(); // the newline
            return Ok(Line::Request(line));
        }
        if buffer.len() > MAX_LINE {
            return Ok(Line::TooLong);
        }
        searched = buffer.len();
        let read = pipe.read(&mut chunk).await?;
        if read == 0 {
            return Ok(Line::Closed);
        }
        buffer.extend(chunk.iter().take(read));
    }
}

async fn write_line(
    pipe: &mut NamedPipeServer,
    mut response: String,
    limit: Duration,
) -> std::io::Result<()> {
    response.push('\n');
    timeout(limit, pipe.write_all(response.as_bytes())).await?
}

#[cfg(test)]
#[path = "byte_link_tests.rs"]
mod tests;
