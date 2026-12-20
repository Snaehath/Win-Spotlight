use crate::history::HistoryManager;
use crate::indexer::{ItemType, SearchItem};
use crate::ranking::compute_score;
use crate::commands::{CommandRegistry, CommandResult, eval_expression};
use crate::index_engine::IndexEngine;

use fuzzy_matcher::skim::SkimMatcherV2;
use fuzzy_matcher::FuzzyMatcher;
use tauri::State;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::collections::{HashMap, HashSet};

pub struct AppCache {
    pub apps: Arc<Mutex<Vec<SearchItem>>>,
    pub path_lookup: Arc<Mutex<HashMap<String, usize>>>,
    pub app_indices: Arc<Mutex<Vec<usize>>>,
}

pub struct IndexState(pub Arc<IndexEngine>);
pub struct CommandState(pub CommandRegistry);

/// Result row returned to the UI — extends SearchItem with an optional
/// inline display value (used by command plugins like calc).
#[derive(serde::Serialize, Clone, Debug)]
pub struct SearchResult {
    #[serde(flatten)]
    pub item: SearchItem,
    /// Semantic role or location context (breadcrumbs, "System utility", etc.)
    pub subtitle: Option<String>,
    /// If set, render this inline in the result row instead of the path.
    pub inline_display: Option<String>,
}

impl SearchResult {
    pub fn new(item: SearchItem) -> Self {
        let subtitle = compute_semantic_subtitle(&item);
        SearchResult {
            item,
            subtitle,
            inline_display: None,
        }
    }

    pub fn with_inline_display(item: SearchItem, display: String) -> Self {
        SearchResult {
            item,
            subtitle: None,
            inline_display: Some(display),
        }
    }
}

impl From<SearchItem> for SearchResult {
    fn from(item: SearchItem) -> Self {
        SearchResult::new(item)
    }
}

/// Extracts clean parent directory breadcrumbs for files and folders.
/// For files: "folder > subfolder" (e.g. "spotlight-win > docs" or "Downloads")
/// For folders: "in parent_folder" (e.g. "in AI-Studio")
pub fn clean_parent_breadcrumb(path_str: &str, is_folder: bool) -> Option<String> {
    let p = std::path::Path::new(path_str);
    let parent = p.parent()?;
    
    let mut components = Vec::new();
    let mut curr = Some(parent);
    
    while let Some(dir) = curr {
        if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
            if !name.is_empty() && name != "." && name != ".." {
                components.push(name);
                if components.len() >= 2 {
                    break;
                }
            }
        }
        curr = dir.parent();
    }
    
    if components.is_empty() {
        return None;
    }
    
    components.reverse();
    
    if is_folder {
        let parent_name = components.last()?;
        Some(format!("in {}", parent_name))
    } else {
        Some(components.join(" > "))
    }
}

/// Computes a user-meaningful semantic subtitle for a SearchItem.
/// Apps display NO raw filesystem paths; system utilities display roles;
/// files and folders display clean contextual breadcrumbs.
pub fn compute_semantic_subtitle(item: &SearchItem) -> Option<String> {
    // 1. Applications: regular apps display NO subtitle; system tools show role
    if item.item_type == crate::indexer::ItemType::App {
        let lower = item.name.to_lowercase();
        if lower.contains("disk cleanup")
            || lower.contains("device manager")
            || lower.contains("task manager")
            || lower.contains("registry editor")
            || lower.contains("system configuration")
            || lower.contains("event viewer")
        {
            return Some("System utility".to_string());
        } else if lower.contains("powershell") || lower.contains("command prompt") || lower == "cmd" {
            return Some("Terminal".to_string());
        } else {
            return None;
        }
    }

    // 2. Commands & System Actions
    if item.category == "COMMAND" {
        if item.path.contains("> sys") {
            return Some("System action".to_string());
        } else if item.path.contains("> health") {
            return Some("System diagnostic".to_string());
        } else {
            return Some("Command".to_string());
        }
    }

    // 3. Web Shortcuts & URLs
    if item.category == "WEB" || item.category == "WEB SHORTCUT" {
        if item.path.starts_with("COMMAND:http://") || item.path.starts_with("COMMAND:https://") {
            let url_str = item.path.strip_prefix("COMMAND:").unwrap_or(&item.path);
            if let Ok(url) = reqwest::Url::parse(url_str) {
                return Some(url.host_str().unwrap_or("Open in browser").to_string());
            } else {
                return Some("Open in browser".to_string());
            }
        } else {
            return Some("Web shortcut".to_string());
        }
    }

    // 4. Folders
    if item.item_type == crate::indexer::ItemType::Folder || item.category == "FOLDER" {
        return clean_parent_breadcrumb(&item.path, true);
    }

    // 5. Files (DOC, CODE, IMG, VID, AUDIO, ARCHIVE, XLS, PPT, FILE)
    clean_parent_breadcrumb(&item.path, false)
}

/// Locks a mutex even if another thread panicked while holding it. The caches
/// stay structurally valid, and the launcher must not go down with that thread.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why an item matched the query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    Exact,
    Prefix,
    Acronym,
    /// Every query word starts a word in the name.
    Word,
    Fuzzy,
    /// No query; the item only passed the filters.
    Filter,
}

/// Restricts which indexed items may be returned. Empty fields match everything.
#[derive(Debug, Default)]
pub struct IndexFilter {
    pub categories: Vec<String>,
    pub item_type: Option<ItemType>,
    /// Folder name to look for among an item's parents, as made by `compact_name`.
    pub within: Option<String>,
}

impl IndexFilter {
    fn accepts(&self, item: &SearchItem) -> bool {
        (self.categories.is_empty() || self.categories.contains(&item.category))
            && self.item_type.as_ref().is_none_or(|t| *t == item.item_type)
            && self.within.as_ref().is_none_or(|w| has_parent_folder(&item.path, w))
    }
}

/// Lowercase letters and digits only: "ComfyUI_windows" → "comfyuiwindows".
pub fn compact_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn has_parent_folder(path: &str, compact: &str) -> bool {
    if compact.is_empty() {
        return false;
    }
    std::path::Path::new(path).parent().is_some_and(|parent| {
        parent.components().any(|c| match c {
            std::path::Component::Normal(n) => compact_name(&n.to_string_lossy()).contains(compact),
            _ => false,
        })
    })
}

/// How many items survive each ranking stage.
pub struct SearchLimits {
    /// Hits requested from Tantivy.
    pub pool: usize,
    /// Best text matches kept for history-aware ranking.
    pub candidates: usize,
    /// Rows returned.
    pub results: usize,
}

impl SearchLimits {
    // Word-prefix regex queries are constant-score, so Tantivy's top-N is in
    // arbitrary order. Pull a generous pool and rank it ourselves below;
    // with only 64, a common word ("readme", "report") could drop the file
    // the user wanted before ranking ever saw it.
    pub const UI: SearchLimits = SearchLimits { pool: 400, candidates: 48, results: 10 };
    /// Keep every match, for callers that filter or sort the whole set.
    pub const ALL: SearchLimits = SearchLimits {
        pool: usize::MAX,
        candidates: usize::MAX,
        results: usize::MAX,
    };
}

/// A ranked hit: its composite score and the reason it matched.
#[derive(Debug, Clone, Copy)]
pub struct Hit {
    pub score: f32,
    pub kind: MatchKind,
}

/// Finds and ranks indexed items for `query`, best first. Shared by the search
/// window and the Byte link. `project` copies out what the caller needs, so
/// nothing is cloned that won't be used; it runs while the cache is locked.
/// An empty query returns every item that passes the filter.
pub fn search_index<T>(
    cache: &AppCache,
    engine: &IndexEngine,
    history_manager: &HistoryManager,
    query: &str,
    filter: &IndexFilter,
    limits: &SearchLimits,
    project: impl Fn(&SearchItem, Hit) -> T,
) -> Vec<T> {
    let query_lower = query.to_lowercase();
    let now = crate::ranking::current_timestamp_secs();

    // ── Stage 1: Candidate Retrieval (Tantivy Inverted Index + In-Memory Guarantee) ─
    let tantivy_candidates = engine.search_candidates(query, limits.pool);

    let items = lock(&cache.apps);
    let path_lookup = lock(&cache.path_lookup);
    let app_indices = lock(&cache.app_indices);

    let mut candidates: Vec<(i64, usize, MatchKind)> = Vec::with_capacity(64);
    let mut candidate_seen: HashSet<usize> = HashSet::with_capacity(64);

    for (cand_path, _tantivy_score) in tantivy_candidates {
        let Some(&idx) = path_lookup.get(&cand_path) else { continue };
        let Some(item) = items.get(idx) else { continue };
        if !filter.accepts(item) { continue; }

        let is_exact = item.normalized_name == query_lower
            || (item.item_type == ItemType::File
                && file_stem_lower(&item.normalized_name) == query_lower);
        let is_prefix = item.normalized_name.starts_with(&query_lower);
        // Every Tantivy hit already matches each query word as a word prefix
        // ("rep" → "Annual Report.pptx"). That must rank *below* a name that
        // starts with the query; previously it scored 1000 per word, above
        // the 700 given to true prefixes.
        let (mut score, kind) = if is_exact {
            (1200, MatchKind::Exact)
        } else if is_prefix {
            (700, MatchKind::Prefix)
        } else {
            (450, MatchKind::Word)
        };
        if item.category == "APP" {
            score += 150;
        }
        if candidate_seen.insert(idx) {
            candidates.push((score, idx, kind));
        }
    }

    if query.is_empty() {
        let all = items.iter().enumerate().filter(|(_, item)| filter.accepts(item));
        candidates.extend(all.map(|(idx, _)| (0, idx, MatchKind::Filter)));
    }

    // In-Memory Application Scan: Bounded strictly to installed applications (~100-300 items)
    // Guarantees all installed apps are instantly found even if uncommitted in Tantivy
    let matcher = SkimMatcherV2::default();
    for &idx in app_indices.iter() {
        if query.is_empty() || candidate_seen.contains(&idx) {
            continue;
        }
        let Some(item) = items.get(idx) else { continue };
        if !filter.accepts(item) { continue; }

        let is_exact = item.normalized_name == query_lower;
        let is_prefix = item.normalized_name.starts_with(&query_lower);
        let is_acronym = !item.acronym.is_empty() && item.acronym.starts_with(&query_lower);

        let base_score = if is_exact {
            Some((1200, MatchKind::Exact))
        } else if is_prefix {
            Some((700, MatchKind::Prefix))
        } else if is_acronym {
            Some((500, MatchKind::Acronym))
        } else {
            matcher.fuzzy_match(&item.name, query).map(|s| (s, MatchKind::Fuzzy))
        };

        if let Some((s, kind)) = base_score {
            candidate_seen.insert(idx);
            candidates.push((s + 150, idx, kind)); // APP category priority
        }
    }
    drop(app_indices);
    drop(path_lookup);

    // ── Stage 2: Bounded Top-K Selection ────────────────────────────────────
    if candidates.len() > limits.candidates {
        candidates.select_nth_unstable_by(limits.candidates, |a, b| b.0.cmp(&a.0));
        candidates.truncate(limits.candidates);
    }

    // ── Stage 3: Personal Composite Ranking ─────────────────────────────────
    // Aggregate launch frequency and recency across canonical path and all alternate paths
    let mut scored: Vec<(&SearchItem, Hit)> = candidates
        .into_iter()
        .filter_map(|(match_score, idx, kind)| {
            let item = items.get(idx)?;
            let mut count = 0u64;
            let mut last_ts = 0u64;
            let mut time_score = 0.0f32;

            for path in std::iter::once(&item.path).chain(&item.alternate_paths) {
                let (c, ts) = history_manager.get_launch_stats(path);
                count += c;
                last_ts = last_ts.max(ts);
                time_score = time_score.max(history_manager.get_time_score(path));
            }

            let is_app = item.category == "APP";
            let score = compute_score(match_score, count, last_ts, time_score, is_app, now);
            Some((item, Hit { score, kind }))
        })
        .collect();

    scored.sort_by(|a, b| b.1.score.partial_cmp(&a.1.score).unwrap_or(std::cmp::Ordering::Equal));

    // Materialize only the rows the caller asked for
    scored
        .into_iter()
        .take(limits.results)
        .map(|(item, hit)| project(item, hit))
        .collect()
}

// search
#[tauri::command]
pub fn search_items(
    query: String,
    state: State<'_, AppCache>,
    history_manager: State<'_, HistoryManager>,
    shortcut_manager: State<'_, crate::shortcuts::ShortcutManager>,
    index_state: State<'_, IndexState>,
    cmd_state: State<'_, CommandState>,
) -> Vec<SearchResult> {
    let query_trimmed = query.trim();

    // ── 1. Explicit command layer (> prefix) — kept for power users ──────────
    if query_trimmed.starts_with('>') {
        return handle_command(query_trimmed, &cmd_state.0);
    }

    // ── 1.1 Handle Keyword Filtering (e.g. app:, file:, folder:) ───────────
    let mut forced_category: Option<&str> = None;
    let mut forced_item_type: Option<crate::indexer::ItemType> = None;
    let mut actual_query = query_trimmed;

    if let Some(stripped) = query_trimmed.strip_prefix("app:") {
        forced_category = Some("APP");
        actual_query = stripped.trim();
    } else if let Some(stripped) = query_trimmed.strip_prefix("file:") {
        forced_item_type = Some(crate::indexer::ItemType::File);
        actual_query = stripped.trim();
    } else if let Some(stripped) = query_trimmed.strip_prefix("folder:") {
        forced_item_type = Some(crate::indexer::ItemType::Folder);
        actual_query = stripped.trim();
    } else if let Some(stripped) = query_trimmed.strip_prefix("command:") {
        forced_category = Some("COMMAND");
        actual_query = stripped.trim();
    }

    // ── 2. Empty query: show recents ───────────────────────────────────────
    if actual_query.is_empty() && forced_category != Some("COMMAND") {
        // A category/type filter should not fall back to the unfiltered
        // "Recently Used" list. Wait for a search term before returning results.
        if forced_category.is_some() || forced_item_type.is_some() {
            return Vec::new();
        }
        let items = lock(&state.apps);
        let path_lookup = lock(&state.path_lookup);
        return build_recents(
            &history_manager,
            &items,
            &path_lookup,
            forced_category,
            forced_item_type.as_ref(),
            8,
        );
    }

    // ── 3–5. Candidate retrieval and ranking ────────────────────────────────
    let filter = IndexFilter {
        categories: forced_category.map(str::to_string).into_iter().collect(),
        item_type: forced_item_type.clone(),
        within: None,
    };
    let mut file_results = search_index(
        &state,
        &index_state.0,
        &history_manager,
        actual_query,
        &filter,
        &SearchLimits::UI,
        |item, _| SearchResult::from(item.clone()),
    );
    let matcher = SkimMatcherV2::default();

    // ── 6. Ambient Intent Layer ──────────────────────────────────────────────
    let is_command_filter = forced_category == Some("COMMAND");
    let has_other_filter = (forced_category.is_some() && !is_command_filter) || forced_item_type.is_some();

    let mut command_results: Vec<SearchResult> = if has_other_filter {
        Vec::new()
    } else {
        detect_ambient_intent(actual_query, &shortcut_manager, is_command_filter, &matcher)
    };

    // Combine: command suggestions first (pinned at top of COMMAND section)
    command_results.append(&mut file_results);
    command_results
}

/// "quarterly report.pptx" → "quarterly report", so typing a file's name without
/// its extension counts as an exact match.
pub fn file_stem_lower(name_lower: &str) -> &str {
    match name_lower.rfind('.') {
        Some(dot) if dot > 0 => &name_lower[..dot],
        _ => name_lower,
    }
}

// ── Ambient Intent Detection ──────────────────────────────────────────────────
// Detects math and system keywords without requiring a `>` prefix.

fn detect_ambient_intent(
    query: &str, 
    shortcut_manager: &crate::shortcuts::ShortcutManager,
    force_all: bool,
    matcher: &SkimMatcherV2
) -> Vec<SearchResult> {
    let mut results = Vec::new();
    let q = query.trim().to_lowercase();
    let is_empty = q.is_empty();

    // ── Math: detect math expression patterns ───────────────────────────────
    if !is_empty && is_math_expression(query) {
        if let Some(result) = eval_expression(query) {
            let formatted = if result.fract() == 0.0 {
                format!("{}", result as i64)
            } else {
                format!("{:.6}", result).trim_end_matches('0').trim_end_matches('.').to_string()
            };
            let display = format!("{} = {}", query.trim(), formatted);
            let synthetic = SearchItem::synthetic(display.clone(), "", "COMMAND");
            results.push(SearchResult::with_inline_display(synthetic, display));
        }
    }

    // ── System actions: detect power/lock keywords ────────────────────────────
    let sys_actions: &[(&str, &str, &str, &str)] = &[
        ("shutdown",  "Shut Down PC",   "COMMAND:> sys shutdown", "power"),
        ("shut down", "Shut Down PC",   "COMMAND:> sys shutdown", "power"),
        ("restart",   "Restart PC",     "COMMAND:> sys restart",  "refresh-cw"),
        ("reboot",    "Restart PC",     "COMMAND:> sys restart",  "refresh-cw"),
        ("sleep",     "Sleep PC",       "COMMAND:> sys sleep",    "moon"),
        ("hibernate", "Sleep PC",       "COMMAND:> sys sleep",    "moon"),
        ("lock",      "Lock Screen",    "COMMAND:> sys lock",     "lock"),
        ("lock screen","Lock Screen",   "COMMAND:> sys lock",     "lock"),
        ("exit",      "Exit Spotlight", "COMMAND:> sys exit",     "log-out"),
        ("quit",      "Exit Spotlight", "COMMAND:> sys exit",     "log-out"),
    ];

    for (keyword, label, cmd_path, icon) in sys_actions {
        let is_match = if force_all && is_empty { 
            true 
        } else { 
            // Exact match or deliberate prefix (>= 4 chars). Never loosely fuzzy-match power commands!
            q == *keyword || (q.len() >= 4 && keyword.starts_with(&q))
        };
        
        if is_match {
            // Avoid duplicate matches (e.g. "shutdown" and "shut down")
            let already_added = results.iter().any(|r: &SearchResult| r.item.path == *cmd_path);
            if !already_added {
                let synthetic = SearchItem::new(
                    label.to_string(),
                    cmd_path.to_string(),
                    Some(icon.to_string()),
                    crate::indexer::ItemType::File,
                    "COMMAND".to_string(),
                );
                results.push(SearchResult::from(synthetic));
            }
        }
    }

    // ── Custom Web Shortcuts ──────────────────────────────────────────────────
    let shortcuts = shortcut_manager.get_all();
    for (alias, url) in shortcuts {
        let is_match = if force_all && is_empty { 
            true 
        } else { 
            // Prefix match, or fuzzy once the user has typed enough to mean it.
            // (Previously `q.starts_with(alias)` made a 1-letter alias match
            // every query starting with that letter and pin itself above apps.)
            alias.starts_with(&q) || (q.len() >= 2 && matcher.fuzzy_match(&alias, &q).is_some())
        };
        
        if is_match {
            let synthetic = SearchItem::new(
                alias.clone(),
                format!("COMMAND:{}", url),
                Some("link-2".to_string()),
                crate::indexer::ItemType::File,
                "WEB SHORTCUT".to_string(),
            );
            results.push(SearchResult::from(synthetic));
        }
    }

    // ── URL Detection & "Save Shortcut" ────────────────────────────────────────
    if !is_empty {
        let common_tlds = [".com", ".org", ".net", ".io", ".gov", ".edu", ".me", ".app", ".dev", ".ai"];
        let has_web_tld = common_tlds.iter().any(|tld| q.ends_with(tld));
        let is_web_prefix = q.starts_with("www.") || q.starts_with("http");
        
        let is_url = is_web_prefix || (has_web_tld && !q.contains(' '));

        if is_url {
            let open_path = if q.starts_with("http") { q.to_string() } else { format!("https://{}", q) };
            results.push(SearchResult::from(SearchItem::new(
                format!("Open {}", q),
                format!("COMMAND:{}", open_path),
                Some("globe".to_string()),
                crate::indexer::ItemType::File,
                "WEB".to_string(),
            )));
        }
    }

    // ── Management: Clear Shortcuts ──────────────────────────────────────────
    let is_clear_match = if force_all && is_empty { true } else { q == "clear shortcuts" || q == "> clear shortcuts" };
    if is_clear_match {
        results.push(SearchResult::from(SearchItem::new(
            "Wipe all saved shortcuts".to_string(),
            "CLEAR_SHORTCUTS".to_string(),
            Some("trash-2".to_string()),
            crate::indexer::ItemType::File,
            "COMMAND".to_string(),
        )));
    }

    // ── Currency Conversion ───────────────────────────────────────────────────
    results.append(&mut crate::currency::detect_currency_intent(query));

    // ── System HUD Intent ─────────────────────────────────────────────────────
    if q == "sys:" || q == "system" || q == "sys" {
        results.append(&mut crate::system_info::get_system_stats());
    }

    results
}

/// Returns true if the query looks like a math expression.
/// Supports arithmetic, parentheses, power (^), and functions like sqrt, sin, cos, tan, abs, ln, log.
fn is_math_expression(query: &str) -> bool {
    let s = query.replace(' ', "").to_lowercase();
    let has_op = s.contains('+') || s.contains('*') || s.contains('/') || s.contains('^') ||
        s.contains("sqrt") || s.contains("sin") || s.contains("cos") || s.contains("tan") ||
        s.contains("abs") || s.contains("ln") || s.contains("log") ||
        (s.contains('-') && s.find('-').is_some_and(|i| i > 0));
    if !has_op { return false; }
    s.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '+' || c == '-' || c == '*' || c == '/' || c == '^' || c == '(' || c == ')' || c.is_ascii_lowercase())
}

// ── Explicit Command handler (> prefix) ──────────────────────────────────────

fn handle_command(query: &str, registry: &CommandRegistry) -> Vec<SearchResult> {
    match registry.handle(query) {
        Some(CommandResult::Display(text)) => {
            let synthetic = SearchItem::synthetic(text.clone(), "", "COMMAND");
            vec![SearchResult::with_inline_display(synthetic, text)]
        }
        Some(CommandResult::Launch(_, _)) | Some(CommandResult::Silent) => {
            let synthetic = SearchItem::synthetic(
                format!("Run: > {}", query.trim_start_matches('>')),
                format!("COMMAND:{}", query),
                "COMMAND",
            );
            vec![SearchResult::from(synthetic)]
        }
        Some(CommandResult::Error(err)) => {
            let synthetic = SearchItem::synthetic(err.clone(), "", "COMMAND");
            vec![SearchResult::with_inline_display(synthetic, err)]
        }
        None => {
            let hints = registry.all_hints();
            hints.into_iter().map(|(prefix, desc)| {
                let synthetic = SearchItem::synthetic(
                    format!("> {}  — {}", prefix, desc),
                    "",
                    "COMMAND",
                );
                SearchResult::from(synthetic)
            }).collect()
        }
    }
}

// ── Recents Helper ──────────────────────────────────────────────────────────

fn build_recents(
    history_manager: &HistoryManager,
    items: &[SearchItem],
    path_lookup: &HashMap<String, usize>,
    forced_category: Option<&str>,
    forced_item_type: Option<&crate::indexer::ItemType>,
    limit: usize,
) -> Vec<SearchResult> {
    let history = history_manager.load();
    let mut recents = Vec::new();
    let mut seen_indices: HashSet<usize> = HashSet::new();
    let mut seen_commands: HashSet<String> = HashSet::new();

    for record in history.records.iter() {
        if recents.len() >= limit {
            break;
        }

        if record.path.starts_with("COMMAND:") {
            if forced_category.is_some() || forced_item_type.is_some() {
                continue;
            }
            if !seen_commands.insert(record.path.clone()) {
                continue;
            }

            let name = if record.path.contains("> health") {
                "System Health"
            } else if record.path.contains("> sys") {
                "System Action"
            } else {
                "Recent Action"
            };

            recents.push(SearchResult::from(SearchItem {
                name: format!("⚡ {}", name),
                normalized_name: format!("⚡ {}", name).to_lowercase(),
                acronym: String::new(),
                path: record.path.clone(),
                icon: None,
                item_type: crate::indexer::ItemType::File,
                category: "RECENT".to_string(),
                alternate_paths: Vec::new(),
            }));
        } else {
            // O(1) index lookup via path_lookup HashMap
            if let Some(&idx) = path_lookup.get(&record.path) {
                // Deduplicate canonical item: an app never appears more than once
                // in recents even if launched via different shortcuts or paths
                if !seen_indices.insert(idx) {
                    continue;
                }
                let cached = &items[idx];
                if let Some(cat) = forced_category {
                    if cached.category != cat {
                        continue;
                    }
                }
                if let Some(itype) = forced_item_type {
                    if cached.item_type != *itype {
                        continue;
                    }
                }
                let mut recent_item = cached.clone();
                recent_item.category = "RECENT".to_string();
                recents.push(SearchResult::from(recent_item));
            }
        }
    }

    recents
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_acronym_generation() {
        let item = SearchItem::new(
            "Windows Terminal".to_string(),
            "C:\\wt.exe".to_string(),
            None,
            crate::indexer::ItemType::App,
            "APP".to_string(),
        );
        assert_eq!(item.acronym, "wt");

        let vs_code = SearchItem::new(
            "Visual Studio Code".to_string(),
            "C:\\Code.exe".to_string(),
            None,
            crate::indexer::ItemType::App,
            "APP".to_string(),
        );
        assert_eq!(vs_code.acronym, "vsc");
    }

    #[test]
    fn test_math_detection() {
        assert!(is_math_expression("45 * 12"));
        assert!(is_math_expression("100 / 4"));
        assert!(is_math_expression("2^8"));
        assert!(is_math_expression("sqrt(144)"));
        assert!(!is_math_expression("chrome"));
        assert!(!is_math_expression("readme.md"));
    }

    #[test]
    fn test_folder_clean_name() {
        let item = SearchItem::new(
            "spotlight-win".to_string(),
            "D:\\Projects\\spotlight-win".to_string(),
            None,
            crate::indexer::ItemType::Folder,
            "FOLDER".to_string(),
        );
        assert_eq!(item.name, "spotlight-win");
        assert_eq!(item.normalized_name, "spotlight-win");
        assert!(item.normalized_name.starts_with("spotlight"));
    }

    #[test]
    fn test_system_command_safeguard_invariants() {
        let matcher = SkimMatcherV2::default();
        let temp_file = std::env::temp_dir().join("test_spotlight_shortcuts_1.json");
        let shortcut_manager = crate::shortcuts::ShortcutManager::with_path(temp_file);

        // Deliberate commands must trigger
        let res_shutdown = detect_ambient_intent("shutdown", &shortcut_manager, false, &matcher);
        assert!(res_shutdown.iter().any(|r| r.item.name.contains("Shut Down")));

        let res_restart = detect_ambient_intent("restart", &shortcut_manager, false, &matcher);
        assert!(res_restart.iter().any(|r| r.item.name.contains("Restart")));

        // Accidental or under-length prefixes (< 4 chars) must NOT trigger destructive actions
        let res_accidental = detect_ambient_intent("shu", &shortcut_manager, false, &matcher);
        assert!(!res_accidental.iter().any(|r| r.item.name.contains("Shut Down")));

        let res_res = detect_ambient_intent("res", &shortcut_manager, false, &matcher);
        assert!(!res_res.iter().any(|r| r.item.name.contains("Restart")));
    }

    #[test]
    fn test_url_single_focused_action() {
        let matcher = SkimMatcherV2::default();
        let temp_file = std::env::temp_dir().join("test_spotlight_shortcuts_2.json");
        let shortcut_manager = crate::shortcuts::ShortcutManager::with_path(temp_file);

        let results = detect_ambient_intent("github.com", &shortcut_manager, false, &matcher);
        let url_actions: Vec<_> = results.iter().filter(|r| r.item.category == "WEB").collect();
        
        // Invariant: Exactly one primary "Open" action must be presented
        assert_eq!(url_actions.len(), 1, "URL typing must yield exactly 1 focused action");
        assert!(url_actions[0].item.name.starts_with("Open github.com"));
    }

    #[test]
    fn test_tantivy_indexes_and_retrieves_files_and_folders() {
        let temp_dir = std::env::temp_dir().join(format!("spotlight_tantivy_test_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let engine = crate::index_engine::IndexEngine::open(&temp_dir).unwrap();
        let items = vec![
            SearchItem::new("Quarterly Report".to_string(), "C:\\Docs\\report.pdf".to_string(), None, crate::indexer::ItemType::File, "DOC".to_string()),
            SearchItem::new("Vacation Photos".to_string(), "C:\\Pictures\\Vacation".to_string(), None, crate::indexer::ItemType::Folder, "FOLDER".to_string()),
            SearchItem::new("Intro Video".to_string(), "C:\\Videos\\intro.mp4".to_string(), None, crate::indexer::ItemType::File, "VID".to_string()),
            SearchItem::new("aquaFlow".to_string(), "D:\\DevelopmentSide\\React Native\\aquaFlow".to_string(), None, crate::indexer::ItemType::Folder, "FOLDER".to_string()),
        ];
        engine.bulk_add(&items).unwrap();
        assert_eq!(engine.reader.searcher().num_docs(), 4);

        // 1. Prefix query
        let aqua_cand = engine.search_candidates("aqua", 5);
        assert_eq!(aqua_cand.len(), 1, "aqua should match aquaFlow via prefix!");
        assert_eq!(aqua_cand[0].0, "D:\\DevelopmentSide\\React Native\\aquaFlow");

        // 2. Full exact term query
        let full_cand = engine.search_candidates("aquaFlow", 5);
        assert_eq!(full_cand.len(), 1, "aquaFlow exact should match!");

        // 3. Multi-token conjunctive query
        let multi_cand = engine.search_candidates("quarterly rep", 5);
        assert_eq!(multi_cand.len(), 1, "Multi-token 'quarterly rep' should match Quarterly Report!");
        assert_eq!(multi_cand[0].0, "C:\\Docs\\report.pdf");

        // 4. Safe regex escaping: metacharacters should not panic or produce invalid regex
        let safe_cand = engine.search_candidates("report(1)+[test]?", 5);
        // Should safely execute search without regex errors
        let _ = safe_cand;

        let folder_cand = engine.search_candidates("vacation", 5);
        assert_eq!(folder_cand.len(), 1);
        assert_eq!(folder_cand[0].0, "C:\\Pictures\\Vacation");

        let video_cand = engine.search_candidates("intro", 5);
        assert_eq!(video_cand.len(), 1);
        assert_eq!(video_cand[0].0, "C:\\Videos\\intro.mp4");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_semantic_subtitles_for_apps_files_and_folders() {
        // 1. Regular application: NO raw path
        let app = SearchItem::new(
            "Discord".to_string(),
            r"C:\Users\User\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Discord.lnk".to_string(),
            None,
            crate::indexer::ItemType::App,
            "APP".to_string(),
        );
        let res = SearchResult::from(app);
        assert_eq!(res.subtitle, None, "Regular app should not display a raw path!");

        // 2. System utility: shows role
        let tool = SearchItem::new(
            "Disk Cleanup".to_string(),
            r"C:\Windows\System32\cleanmgr.exe".to_string(),
            None,
            crate::indexer::ItemType::App,
            "APP".to_string(),
        );
        let res = SearchResult::from(tool);
        assert_eq!(res.subtitle, Some("System utility".to_string()));

        // 3. File: clean parent breadcrumb
        let file = SearchItem::new(
            "README.md".to_string(),
            r"D:\DevelopmentSide\AI-Studio\spotlight-win\README.md".to_string(),
            None,
            crate::indexer::ItemType::File,
            "DOC".to_string(),
        );
        let res = SearchResult::from(file);
        assert_eq!(res.subtitle, Some("AI-Studio > spotlight-win".to_string()));

        // 4. Folder: clean parent context
        let folder = SearchItem::new(
            "spotlight-win".to_string(),
            r"D:\DevelopmentSide\AI-Studio\spotlight-win".to_string(),
            None,
            crate::indexer::ItemType::Folder,
            "FOLDER".to_string(),
        );
        let res = SearchResult::from(folder);
        assert_eq!(res.subtitle, Some("in AI-Studio".to_string()));
    }

    #[test]
    fn test_milestone_r3_personalization_invariants() {
        // 1. Invariant 1: build_recents deduplicates canonical items even if history
        // has separate records for canonical and alternate representation paths.
        let temp_dir = std::env::temp_dir().join(format!(
            "spotlight_r3_test_{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let history_file = temp_dir.join("history_v2.json");

        let canonical_path = r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Discord.lnk".to_string();
        let desktop_path = r"C:\Users\User\Desktop\Discord.lnk".to_string();

        let history = crate::history::History {
            records: vec![
                crate::history::LaunchRecord {
                    path: desktop_path.clone(),
                    count: 5,
                    last_launched: 1000,
                    hourly_distribution: [0; 24],
                },
                crate::history::LaunchRecord {
                    path: canonical_path.clone(),
                    count: 10,
                    last_launched: 2000,
                    hourly_distribution: [0; 24],
                },
            ],
        };
        std::fs::write(&history_file, serde_json::to_string(&history).unwrap()).unwrap();
        let history_manager = HistoryManager::with_path(history_file);

        let mut app_item = SearchItem::new(
            "Discord".to_string(),
            canonical_path.clone(),
            None,
            crate::indexer::ItemType::App,
            "APP".to_string(),
        );
        app_item.alternate_paths = vec![desktop_path.clone()];

        let items = vec![app_item.clone()];
        let mut path_lookup = HashMap::new();
        path_lookup.insert(canonical_path.clone(), 0);
        path_lookup.insert(desktop_path.clone(), 0);

        let recents = build_recents(&history_manager, &items, &path_lookup, None, None, 8);
        assert_eq!(recents.len(), 1, "App must appear exactly ONCE in recents despite multiple launch records for alternate paths!");
        assert_eq!(recents[0].item.name, "Discord");
        assert_eq!(recents[0].item.category, "RECENT");

        // 2. Invariant 2: In Stage 3 personal ranking for active queries,
        // launches under alternate paths must aggregate and boost the canonical item
        // without altering its category to 'RECENT'.
        let now = 2000u64;
        let mut total_count = 0u64;
        let mut latest_ts = 0u64;
        let mut max_time_score = 0.0f32;

        let (c, ts) = history_manager.get_launch_stats(&app_item.path);
        total_count += c;
        latest_ts = latest_ts.max(ts);
        max_time_score = max_time_score.max(history_manager.get_time_score(&app_item.path));

        for alt_path in &app_item.alternate_paths {
            let (c, ts) = history_manager.get_launch_stats(alt_path);
            total_count += c;
            latest_ts = latest_ts.max(ts);
            max_time_score = max_time_score.max(history_manager.get_time_score(alt_path));
        }

        assert_eq!(total_count, 15, "Launch count must aggregate across canonical and alternate paths");
        assert_eq!(latest_ts, 2000, "Latest launch timestamp must be taken across all paths");

        let boosted_score = compute_score(700, total_count, latest_ts, max_time_score, true, now);
        let unboosted_score = compute_score(700, 0, 0, 0.0, true, now);
        assert!(boosted_score > unboosted_score, "Aggregated history must boost composite score");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}

