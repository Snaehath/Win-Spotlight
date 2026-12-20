use super::*;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

static NEXT_ID: AtomicU32 = AtomicU32::new(0);

/// A small index over real temporary files, with opening stubbed out.
struct Fixture {
    root: PathBuf,
    cache: AppCache,
    engine: IndexEngine,
    history: HistoryManager,
}

impl Fixture {
    fn new(items: impl FnOnce(&Path) -> Vec<SearchItem>) -> Self {
        let root = std::env::temp_dir().join(format!(
            "byte_link_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let items = items(&root);
        let engine = IndexEngine::open(&root.join("index")).unwrap();
        engine.replace_all(&items).unwrap();

        let mut lookup = HashMap::new();
        let mut apps = Vec::new();
        for (i, item) in items.iter().enumerate() {
            for path in std::iter::once(&item.path).chain(&item.alternate_paths) {
                lookup.insert(path.clone(), i);
            }
            if item.category == "APP" {
                apps.push(i);
            }
        }
        Fixture {
            history: HistoryManager::with_path(root.join("history.json")),
            cache: AppCache {
                apps: Arc::new(Mutex::new(items)),
                path_lookup: Arc::new(Mutex::new(lookup)),
                app_indices: Arc::new(Mutex::new(apps)),
            },
            engine,
            root,
        }
    }

    /// Apps, files and folders covering each filter.
    fn standard() -> Self {
        Self::new(|root| {
            vec![
                file(root, r"ComfyUI_windows_portable\output\ace_music_flash_00001.mp3", "AUDIO", 100),
                file(root, r"ComfyUI_windows_portable\output\ace_music_flash_00002.mp3", "AUDIO", 300),
                file(root, r"ComfyUI_windows_portable\output\ace_music_flash_cover.png", "IMG", 400),
                file(root, r"Music\ace_music_flash_00003.mp3", "AUDIO", 500),
                file(root, r"Docs\Resume.pdf", "DOC", 200),
                file(root, r"Docs\comfy ui notes.txt", "DOC", 200),
                folder(root, "resume drafts"),
                app(root, "Visual Studio Code.lnk"),
            ]
        })
    }

    fn call_raw(&self, line: &[u8], open: OpenFn) -> Value {
        let link = Link {
            cache: &self.cache,
            engine: &self.engine,
            history: &self.history,
            open,
            reveal: |_| Ok(()),
        };
        let response = dispatch(&link, line);
        assert!(!response.contains('\n'), "one response line per request");
        serde_json::from_str(&response).unwrap()
    }

    fn call(&self, request: Value) -> Value {
        self.call_raw(request.to_string().as_bytes(), |_| Ok(()))
    }

    fn names(&self, mut request: Value) -> Vec<String> {
        request["op"] = json!("search");
        let response = self.call(request);
        assert_eq!(response["ok"], true, "{response}");
        let results = response["data"]["results"].as_array().unwrap();
        results.iter().map(|r| r["name"].as_str().unwrap().to_string()).collect()
    }

    fn path(&self, relative: &str) -> String {
        self.root.join(relative).to_string_lossy().into_owned()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn item(path: PathBuf, item_type: ItemType, category: &str) -> SearchItem {
    let name = if item_type == ItemType::App { path.file_stem() } else { path.file_name() };
    let name = name.unwrap().to_string_lossy().into_owned();
    SearchItem::new(name, path.to_string_lossy().into_owned(), None, item_type, category.into())
}

fn file(root: &Path, relative: &str, category: &str, modified: u64) -> SearchItem {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let handle = std::fs::File::create(&path).unwrap();
    handle.set_modified(UNIX_EPOCH + Duration::from_secs(modified)).unwrap();
    item(path, ItemType::File, category)
}

fn folder(root: &Path, relative: &str) -> SearchItem {
    let path = root.join(relative);
    std::fs::create_dir_all(&path).unwrap();
    item(path, ItemType::Folder, "FOLDER")
}

fn app(root: &Path, relative: &str) -> SearchItem {
    let path = root.join(relative);
    std::fs::write(&path, b"").unwrap();
    item(path, ItemType::App, "APP")
}

fn error_code(response: &Value) -> &str {
    assert_eq!(response["ok"], false, "{response}");
    assert!(response["error"]["message"].is_string());
    response["error"]["code"].as_str().unwrap()
}

// ── Operations ───────────────────────────────────────────────────────────────

#[test]
fn hello_describes_the_app() {
    let f = Fixture::standard();
    assert_eq!(
        f.call(json!({"id": 1, "op": "hello", "future_field": true})),
        json!({"id": 1, "ok": true, "data": {
            "app": "spotlight-win",
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": 1,
            "pid": std::process::id(),
            "ops": ["hello", "search", "open", "reveal", "is_running"],
        }})
    );
}

#[test]
fn search_result_has_exactly_the_protocol_fields() {
    let f = Fixture::standard();
    let response = f.call(json!({"id": 2, "op": "search", "query": "ace music flash 00002"}));
    let result = &response["data"]["results"][0];
    let score = result["score"].as_f64().unwrap();
    assert!(score > 0.0);
    assert_eq!(
        result,
        &json!({
            "name": "ace_music_flash_00002.mp3",
            "path": f.path(r"ComfyUI_windows_portable\output\ace_music_flash_00002.mp3"),
            "kind": "file",
            "category": "AUDIO",
            "location": "ComfyUI_windows_portable > output",
            "match": "exact",
            "score": score,
            "modified": 300,
        })
    );
}

#[test]
fn open_reveal_and_is_running_answer_for_indexed_items() {
    let f = Fixture::standard();
    let path = f.path(r"Docs\Resume.pdf");
    assert_eq!(f.call(json!({"id": 3, "op": "open", "path": path}))["data"], json!({"opened": true}));
    assert_eq!(f.history.get_launch_stats(&path).0, 1);

    assert_eq!(f.call(json!({"id": 4, "op": "reveal", "path": path}))["data"], json!({"revealed": true}));
    assert_eq!(f.history.get_launch_stats(&path).0, 1, "revealing is not a launch");

    assert_eq!(
        f.call(json!({"id": 5, "op": "is_running", "path": path}))["data"],
        json!({"running": false, "app_name": null, "exe_name": null})
    );
}

#[test]
fn is_running_names_a_running_app() {
    // The test binary itself is certainly running.
    let exe = std::env::current_exe().unwrap();
    let f = Fixture::new(|_| vec![item(exe.clone(), ItemType::App, "APP")]);
    let data = &f.call(json!({"id": 5, "op": "is_running", "path": exe}))["data"];
    assert_eq!(data["running"], true);
    assert_eq!(data["app_name"], json!(exe.file_stem().unwrap().to_str()));
    assert_eq!(data["exe_name"], json!(exe.file_name().unwrap().to_str().unwrap().to_lowercase()));
}

#[test]
fn alternate_paths_can_be_opened() {
    let f = Fixture::new(|root| {
        let mut code = app(root, "Code.lnk");
        code.alternate_paths.push(app(root, "Code on Desktop.lnk").path);
        vec![code]
    });
    let response = f.call(json!({"id": 1, "op": "open", "path": f.path("Code on Desktop.lnk")}));
    assert_eq!(response["ok"], true);
}

#[test]
fn failed_and_missing_opens_are_not_recorded() {
    let f = Fixture::standard();
    let path = f.path(r"Docs\Resume.pdf");
    let request = json!({"id": 1, "op": "open", "path": path});
    let failed = f.call_raw(request.to_string().as_bytes(), |_| Err("no handler".into()));
    assert_eq!(error_code(&failed), "internal");

    std::fs::remove_file(&path).unwrap();
    for op in ["open", "reveal", "is_running"] {
        assert_eq!(error_code(&f.call(json!({"id": 1, "op": op, "path": path}))), "not_found");
    }
    assert_eq!(f.history.get_launch_stats(&path), (0, 0));
}

#[test]
fn commands_urls_and_unindexed_paths_are_refused() {
    let f = Fixture::standard();
    std::fs::write(f.root.join("secret.txt"), b"").unwrap();
    let secret = f.path("secret.txt");
    let refused = [
        "COMMAND:> sys shutdown",
        "COMMAND:sys shutdown",
        "command:> sys lock",
        "COMMAND:https://example.com",
        "CLEAR_SHORTCUTS",
        "http://example.com",
        "https://example.com",
        "ms-settings:display",
        r"C:\Windows\System32\shutdown.exe",
        &secret,
        "",
    ];
    for path in refused {
        for op in ["open", "reveal", "is_running"] {
            let request = json!({"id": 9, "op": op, "path": path}).to_string();
            let response = f.call_raw(request.as_bytes(), |_| panic!("must not open"));
            assert_eq!(error_code(&response), "not_indexed", "{op} {path}");
            assert_eq!(response["id"], 9);
        }
    }
    assert!(f.history.load().records.is_empty());
}

#[test]
fn refused_even_if_a_command_were_indexed() {
    let f = Fixture::new(|_| vec![SearchItem::synthetic("Shut Down", "COMMAND:> sys shutdown", "COMMAND")]);
    let response = f.call(json!({"id": 1, "op": "open", "path": "COMMAND:> sys shutdown"}));
    assert_eq!(error_code(&response), "not_indexed");
}

// ── Bad requests ─────────────────────────────────────────────────────────────

#[test]
fn malformed_requests_get_bad_request() {
    let f = Fixture::standard();
    for line in [&b"{\"id\":1,"[..], b"", b"\xff\xfe", b"[]", b"7", b"{}"] {
        let response = f.call_raw(line, |_| Ok(()));
        assert_eq!(error_code(&response), "bad_request");
        assert_eq!(response["id"], Value::Null);
    }
    for request in [
        json!({"id": 7}),
        json!({"id": 7, "op": 5}),
        json!({"id": 7, "op": "open"}),
        json!({"id": 7, "op": "open", "path": 1}),
        json!({"id": 7, "op": "search", "query": 1}),
        json!({"id": 7, "op": "search", "query": "a", "kind": "song"}),
        json!({"id": 7, "op": "search", "query": "a", "sort": "oldest"}),
        json!({"id": 7, "op": "search", "query": "a", "categories": "AUDIO"}),
        json!({"id": 7, "op": "search", "query": "a", "categories": [1]}),
        json!({"id": 7, "op": "search", "query": "a", "limit": "5"}),
    ] {
        let response = f.call(request);
        assert_eq!(error_code(&response), "bad_request", "{response}");
        assert_eq!(response["id"], 7);
    }
}

#[test]
fn unknown_op_and_unreadable_id() {
    let f = Fixture::standard();
    let response = f.call(json!({"id": 8, "op": "shutdown"}));
    assert_eq!((error_code(&response), &response["id"]), ("unknown_op", &json!(8)));
    for id in [json!(-1), json!("8"), json!(1.5), json!(null)] {
        let response = f.call(json!({"id": id, "op": "hello"}));
        assert_eq!((&response["ok"], &response["id"]), (&json!(true), &Value::Null));
    }
}

// ── Search ───────────────────────────────────────────────────────────────────

#[test]
fn limit_defaults_to_5_and_is_clamped() {
    let f = Fixture::new(|root| (0..20).map(|i| file(root, &format!("note {i}.txt"), "DOC", i)).collect());
    for (limit, expected) in [
        (json!(null), 5),
        (json!(0), 1),
        (json!(-3), 1),
        (json!(7), 7),
        (json!(11), 10),
        (json!(u64::MAX), 10),
    ] {
        assert_eq!(f.names(json!({"query": "note", "limit": limit})).len(), expected, "{limit}");
    }
}

#[test]
fn kind_filter() {
    let f = Fixture::standard();
    assert_eq!(f.names(json!({"query": "resume", "kind": "file"})), ["Resume.pdf"]);
    assert_eq!(f.names(json!({"query": "resume", "kind": "folder"})), ["resume drafts"]);
    assert_eq!(f.names(json!({"query": "resume", "kind": "any"})).len(), 2);
    assert_eq!(f.names(json!({"query": "visual", "kind": "app"})), ["Visual Studio Code"]);
    assert!(f.names(json!({"query": "visual", "kind": "file"})).is_empty());
    assert!(f.names(json!({"query": "visual", "kind": "app", "categories": ["DOC"]})).is_empty());
}

#[test]
fn categories_and_within_filters() {
    let f = Fixture::standard();
    let found = f.names(json!({
        "query": "ace music flash", "categories": ["AUDIO"], "within": "comfy ui", "sort": "modified",
    }));
    assert_eq!(found, ["ace_music_flash_00002.mp3", "ace_music_flash_00001.mp3"]);

    // "comfy ui notes.txt" matches by its own name, which must not count.
    assert!(f.names(json!({"query": "comfy", "within": "comfy ui"})).is_empty());
    assert_eq!(f.names(json!({"query": "ace", "categories": ["IMG", "VID"]})), ["ace_music_flash_cover.png"]);
    assert_eq!(f.names(json!({"query": "ace", "categories": [], "kind": "file"})).len(), 4);
    assert!(f.names(json!({"query": "ace", "within": "--"})).is_empty());
}

#[test]
fn newest_is_found_among_more_than_400_matches() {
    // The newest file is in the middle, far from either end of any arbitrary cut.
    let f = Fixture::new(|root| {
        (0..900u64)
            .map(|i| file(root, &format!("report {i}.txt"), "DOC", if i == 450 { 9_999 } else { i + 1 }))
            .collect()
    });
    let found = f.names(json!({"query": "report", "sort": "modified", "limit": 3}));
    assert_eq!(found, ["report 450.txt", "report 899.txt", "report 898.txt"]);
}

#[test]
fn filters_apply_before_any_cut() {
    let f = Fixture::new(|root| {
        let mut items: Vec<_> = (0..900).map(|i| file(root, &format!(r"a\track {i}.txt"), "DOC", 1)).collect();
        items.insert(450, file(root, r"ComfyUI\my track.mp3", "AUDIO", 1));
        items
    });
    assert_eq!(f.names(json!({"query": "track", "categories": ["AUDIO"]})), ["my track.mp3"]);
    assert_eq!(f.names(json!({"query": "track", "within": "comfy ui"})), ["my track.mp3"]);
}

#[test]
fn modified_sort_reads_current_times_and_skips_deleted_files() {
    let f = Fixture::standard();
    let query = json!({"query": "ace music flash", "categories": ["AUDIO"], "sort": "modified"});
    assert_eq!(f.names(query.clone())[0], "ace_music_flash_00003.mp3");

    let touched = std::fs::File::options()
        .write(true)
        .open(f.path(r"ComfyUI_windows_portable\output\ace_music_flash_00001.mp3"))
        .unwrap();
    touched.set_modified(UNIX_EPOCH + Duration::from_secs(900)).unwrap();
    std::fs::remove_file(f.path(r"Music\ace_music_flash_00003.mp3")).unwrap();
    assert_eq!(f.names(query), ["ace_music_flash_00001.mp3", "ace_music_flash_00002.mp3"]);
}

#[test]
fn empty_query_needs_categories_or_within() {
    let f = Fixture::standard();
    assert!(f.names(json!({})).is_empty());
    assert!(f.names(json!({"query": "  "})).is_empty());
    assert!(f.names(json!({"query": "", "kind": "file"})).is_empty());
    assert!(f.names(json!({"query": "", "categories": [], "within": " "})).is_empty());

    let response = f.call(json!({
        "id": 1, "op": "search", "query": "", "categories": ["AUDIO"], "sort": "modified", "limit": 1,
    }));
    let result = &response["data"]["results"][0];
    assert_eq!(result["name"], "ace_music_flash_00003.mp3");
    assert_eq!(result["match"], "filter");
    assert_eq!(f.names(json!({"query": "", "within": "comfyui", "categories": ["IMG"]})).len(), 1);
}

#[test]
fn queries_are_plain_text_and_return_only_indexed_items() {
    let f = Fixture::standard();
    for query in ["> sys shutdown", "shutdown", "45 * 12", "100 usd to eur", "github.com", "app: visual"] {
        assert!(f.names(json!({"query": query})).is_empty(), "{query}");
    }
    assert!(f.names(json!({"query": "a ".repeat(30_000)})).is_empty());
}

#[test]
fn match_reasons() {
    let f = Fixture::standard();
    for (query, expected) in [
        ("resume", "exact"),
        ("resume.pdf", "exact"),
        ("resu", "prefix"),
        ("ace music flash", "prefix"),
        ("music flash", "word"),
        ("visual studio code", "exact"),
        ("vsc", "acronym"),
        ("vslstdo", "fuzzy"),
    ] {
        let response = f.call(json!({"id": 1, "op": "search", "query": query}));
        assert_eq!(response["data"]["results"][0]["match"], expected, "{query}");
    }
}

#[test]
fn poisoned_locks_do_not_break_the_link() {
    let f = Fixture::standard();
    let apps = f.cache.apps.clone();
    let _ = std::thread::spawn(move || {
        let _guard = apps.lock().unwrap();
        panic!("poison the cache on purpose");
    })
    .join();
    assert_eq!(f.names(json!({"query": "resume", "kind": "file"})), ["Resume.pdf"]);
}

// ── Real pipe ────────────────────────────────────────────────────────────────

struct Client(BufReader<NamedPipeClient>);

impl Client {
    async fn connect(name: &str) -> Self {
        for _ in 0..200 {
            if let Ok(pipe) = ClientOptions::new().open(name) {
                return Client(BufReader::new(pipe));
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("could not connect to the test pipe");
    }

    async fn send(&mut self, bytes: &[u8]) {
        self.0.get_mut().write_all(bytes).await.unwrap();
    }

    /// The next response, or `None` once the server has closed the connection.
    async fn receive(&mut self) -> Option<Value> {
        let mut line = String::new();
        let read = timeout(Duration::from_secs(10), self.0.read_line(&mut line)).await.unwrap();
        match read {
            Ok(n) if n > 0 => Some(serde_json::from_str(&line).unwrap()),
            _ => None,
        }
    }
}

fn pipe_name() -> String {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!(r"\\.\pipe\spotlight-win.test.{}.{id}", std::process::id())
}

fn spawn_server(fixture: Arc<Fixture>) -> String {
    let name = pipe_name();
    let server = name.clone();
    let handler = move |line: &[u8]| fixture.call_raw(line, |_| Ok(())).to_string();
    tauri::async_runtime::spawn(async move { serve(&server, Arc::new(handler)).await });
    name
}

#[test]
fn pipe_serves_several_requests_then_a_reconnect() {
    let name = spawn_server(Arc::new(Fixture::standard()));
    tauri::async_runtime::block_on(async {
        let mut client = Client::connect(&name).await;
        client.send(b"{\"id\":1,\"op\":\"hello\"}\n").await;
        assert_eq!(client.receive().await.unwrap()["data"]["app"], "spotlight-win");

        // Two requests in one write, then one split across writes.
        client.send(b"{\"id\":2,\"op\":\"search\",\"query\":\"resume\"}\nnot json\n{\"id\":3,").await;
        assert_eq!(client.receive().await.unwrap()["id"], 2);
        assert_eq!(error_code(&client.receive().await.unwrap()), "bad_request");
        client.send(b"\"op\":\"nope\"}\r\n").await;
        let response = client.receive().await.unwrap();
        assert_eq!((error_code(&response), &response["id"]), ("unknown_op", &json!(3)));
        drop(client);

        let mut client = Client::connect(&name).await;
        client.send(b"{\"id\":4,\"op\":\"hello\"}\n").await;
        assert_eq!(client.receive().await.unwrap()["id"], 4);
    });
}

#[test]
fn pipe_rejects_an_oversized_line_and_closes() {
    let name = spawn_server(Arc::new(Fixture::standard()));
    tauri::async_runtime::block_on(async {
        // Exactly 64 KB is still allowed.
        let mut client = Client::connect(&name).await;
        let mut line = br#"{"id":1,"op":"hello"}"#.to_vec();
        line.resize(MAX_LINE, b' ');
        line.push(b'\n');
        client.send(&line).await;
        assert_eq!(client.receive().await.unwrap()["ok"], true);

        line.insert(MAX_LINE, b' ');
        client.send(&line).await;
        let response = client.receive().await.unwrap();
        assert_eq!((error_code(&response), &response["id"]), ("bad_request", &Value::Null));
        assert!(client.receive().await.is_none(), "connection must be closed");

        // Several times the limit, with no newline at all.
        let mut client = Client::connect(&name).await;
        client.send(&vec![b'x'; MAX_LINE * 4]).await;
        assert_eq!(error_code(&client.receive().await.unwrap()), "bad_request");
        assert!(client.receive().await.is_none());
    });
}

#[test]
fn pipe_serves_four_clients_and_queues_the_fifth() {
    let name = spawn_server(Arc::new(Fixture::standard()));
    tauri::async_runtime::block_on(async {
        let mut clients = Vec::new();
        for _ in 0..MAX_CLIENTS {
            let mut client = Client::connect(&name).await;
            client.send(b"{\"id\":1,\"op\":\"hello\"}\n").await;
            assert!(client.receive().await.is_some());
            clients.push(client);
        }
        let mut fifth = Client::connect(&name).await;
        fifth.send(b"{\"id\":5,\"op\":\"hello\"}\n").await;
        let early = timeout(Duration::from_millis(300), fifth.receive()).await;
        assert!(early.is_err(), "a fifth client must wait");
        clients.pop();
        assert_eq!(fifth.receive().await.unwrap()["id"], 5);
    });
}

#[test]
fn idle_connection_is_closed() {
    tauri::async_runtime::block_on(async {
        let name = pipe_name();
        let server = create_pipe(&name, true).unwrap();
        let mut client = Client::connect(&name).await;
        server.connect().await.unwrap();
        let handler = Arc::new(|_: &[u8]| String::from("{}"));
        tokio::spawn(serve_client(server, handler, Duration::from_millis(100)));
        assert!(client.receive().await.is_none());
    });
}

#[test]
fn second_server_on_the_same_name_fails_cleanly() {
    tauri::async_runtime::block_on(async {
        let name = pipe_name();
        let _owner = create_pipe(&name, true).unwrap();
        let handler = Arc::new(|_: &[u8]| String::new());
        assert!(serve(&name, handler).await.is_err());
    });
}
