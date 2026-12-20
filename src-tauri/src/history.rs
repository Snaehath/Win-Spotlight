use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use tauri::Manager;
use chrono::{Local, Timelike};
use crate::search::lock;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct LaunchRecord {
    pub path: String,
    pub count: u32,
    #[serde(default)]
    pub last_launched: u64,
    pub hourly_distribution: [u32; 24], // Count of launches per hour (0-23)
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct History {
    pub records: Vec<LaunchRecord>,
}

pub struct HistoryManager {
    path: PathBuf,
    cache: std::sync::Mutex<Option<History>>,
}

impl HistoryManager {
    pub fn new(app: &tauri::App) -> Self {
        let mut path = app.path().app_data_dir().unwrap_or_else(|_| PathBuf::from("."));
        let _ = fs::create_dir_all(&path);
        path.push("history_v2.json");
        Self::with_path(path)
    }

    pub fn with_path(path: PathBuf) -> Self {
        Self { 
            path,
            cache: std::sync::Mutex::new(None),
        }
    }

    fn load_from_disk(&self) -> History {
        if let Ok(content) = fs::read_to_string(&self.path) {
            match serde_json::from_str::<History>(&content) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("[History] Corrupt history detected: {}. Backing up before reset.", e);
                    let timestamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let backup_name = format!("history_v2.corrupt.{}.json", timestamp);
                    let backup_path = self.path.with_file_name(backup_name);
                    let _ = fs::rename(&self.path, backup_path);
                    History { records: Vec::new() }
                }
            }
        } else {
            History { records: Vec::new() }
        }
    }

    pub fn load(&self) -> History {
        let mut cache = lock(&self.cache);
        if let Some(h) = &*cache {
            return h.clone();
        }

        let history = self.load_from_disk();
        *cache = Some(history.clone());
        history
    }

    /// Applies `change` and writes the result to disk. The lock is held
    /// throughout, so launches from the window and the Byte link can't
    /// overwrite each other.
    fn update(&self, change: impl FnOnce(&mut History)) {
        let mut cache = lock(&self.cache);
        let history = cache.get_or_insert_with(|| self.load_from_disk());
        change(history);

        if let Ok(content) = serde_json::to_string_pretty(history) {
            let _ = fs::write(&self.path, content);
        }
    }

    pub fn record_launch(&self, item_path: String) {
        let now = Local::now().timestamp() as u64;
        let hour = Local::now().hour() as usize;

        self.update(|history| {
            if let Some(record) = history.records.iter_mut().find(|r| r.path == item_path) {
                record.count += 1;
                record.last_launched = now;
                record.hourly_distribution[hour] += 1;
            } else {
                let mut record = LaunchRecord {
                    path: item_path,
                    count: 1,
                    last_launched: now,
                    hourly_distribution: [0; 24],
                };
                record.hourly_distribution[hour] = 1;
                history.records.push(record);
            }

            // Sort by recency (newest first)
            history.records.sort_by(|a, b| b.last_launched.cmp(&a.last_launched));

            // Prune old history if it gets too large (keep top 100)
            history.records.truncate(100);
        });
    }

    /// Fast in-memory lookup of launch stats (count, last_launched_secs)
    /// without cloning the History struct.
    pub fn get_launch_stats(&self, item_path: &str) -> (u64, u64) {
        let mut cache_guard = lock(&self.cache);
        if cache_guard.is_none() {
            *cache_guard = Some(self.load_from_disk());
        }

        if let Some(ref history) = *cache_guard {
            if let Some(rec) = history.records.iter().find(|r| r.path == item_path) {
                return (rec.count as u64, rec.last_launched);
            }
        }
        (0, 0)
    }

    /// Get the "Time Relevance" score for a path based on current hour without cloning.
    /// Scale: 0.0 to 1.0
    pub fn get_time_score(&self, item_path: &str) -> f32 {
        let mut cache_guard = lock(&self.cache);
        if cache_guard.is_none() {
            *cache_guard = Some(self.load_from_disk());
        }

        let current_hour = Local::now().hour() as usize;

        if let Some(ref history) = *cache_guard {
            if let Some(record) = history.records.iter().find(|r| r.path == item_path) {
                let total_launches = record.count as f32;
                if total_launches == 0.0 { return 0.0; }

                // Weight current hour + neighbors (smoothing)
                let prev_hour = if current_hour == 0 { 23 } else { current_hour - 1 };
                let next_hour = (current_hour + 1) % 24;

                let weight = record.hourly_distribution[current_hour] as f32 * 1.0
                           + record.hourly_distribution[prev_hour] as f32 * 0.5
                           + record.hourly_distribution[next_hour] as f32 * 0.5;

                return (weight / total_launches).min(1.0);
            }
        }
        0.0
    }

    pub fn remove_entry(&self, item_path: &str) {
        self.update(|history| history.records.retain(|r| r.path != item_path));
    }

    pub fn clear_web_history(&self) {
        // Remove all entries that start with COMMAND: and look like URLs
        // We keep other commands like sys or calc if desired, but here we purge web-related ones.
        self.update(|history| {
            history.records.retain(|r| {
                !(r.path.starts_with("COMMAND:http") || r.path.starts_with("COMMAND:www."))
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_corrupt_history_backed_up_and_recovers() {
        let temp_dir = std::env::temp_dir().join(format!("spotlight_test_history_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let _ = fs::create_dir_all(&temp_dir);
        let history_file = temp_dir.join("history_v2.json");

        // Write corrupt/invalid JSON content
        fs::write(&history_file, b"NOT_VALID_JSON_CORRUPTED_DATA{{{").unwrap();

        let mgr = HistoryManager {
            path: history_file.clone(),
            cache: std::sync::Mutex::new(None),
        };

        let loaded = mgr.load_from_disk();
        // Should recover gracefully with empty records
        assert_eq!(loaded.records.len(), 0);

        // Should have backed up the corrupt file
        let entries: Vec<_> = fs::read_dir(&temp_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();

        assert!(
            entries.iter().any(|name| name.starts_with("history_v2.corrupt.")),
            "Corrupted history file was not preserved with a backup: {:?}",
            entries
        );

        // Cleanup
        let _ = fs::remove_dir_all(&temp_dir);
    }
}
