//! Retry limit for `ue_asset_enrich`: assets the vision model keeps failing on are set aside
//! instead of being asked again in every batch.
//!
//! State lives in `<library>/vision_quarantine/`, apart from the packs:
//! * `<zip name>.json`: one record per failing asset (attempts, last error, quarantined or not);
//! * `<zip name>/<asset path>.png`: the thumbnail of each quarantined asset, for a look by eye.
//!
//! To release an asset, delete its record (or the whole json file), or run with `--force`.
//! A new model or prompt version starts with a clean slate, like the vision overlay itself.

use crate::vision::PROMPT_VERSION;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use ue_asset_library::{rfc3339_utc, unix_secs, LibraryEntry};

/// Failed attempts (one per run) after which an asset is quarantined.
pub const MAX_ATTEMPTS: u32 = 3;
pub const DIR: &str = "vision_quarantine";
const SCHEMA: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub attempts: u32,
    pub quarantined: bool,
    pub last_error: String,
    pub last_failed: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Quarantine {
    schema: u32,
    model: String,
    prompt_version: u32,
    /// Keyed by `game_path`.
    pub items: BTreeMap<String, Failure>,
}

impl Quarantine {
    fn new(model: &str) -> Quarantine {
        Quarantine {
            schema: SCHEMA,
            model: model.to_string(),
            prompt_version: PROMPT_VERSION,
            items: BTreeMap::new(),
        }
    }

    /// The records of this pack for `model`; missing, corrupt or for another model/prompt = empty.
    pub fn load(entry: &LibraryEntry, model: &str) -> Quarantine {
        fs::read_to_string(record_path(entry))
            .ok()
            .and_then(|t| serde_json::from_str::<Quarantine>(&t).ok())
            .filter(|q| {
                q.schema == SCHEMA && q.model == model && q.prompt_version == PROMPT_VERSION
            })
            .unwrap_or_else(|| Quarantine::new(model))
    }

    pub fn contains(&self, game_path: &str) -> bool {
        self.items.get(game_path).is_some_and(|f| f.quarantined)
    }

    /// Count one failed attempt. `true` when this attempt put the asset in quarantine.
    pub fn record_failure(&mut self, game_path: &str, error: &str) -> bool {
        let f = self.items.entry(game_path.to_string()).or_insert(Failure {
            attempts: 0,
            quarantined: false,
            last_error: String::new(),
            last_failed: String::new(),
        });
        f.attempts += 1;
        f.last_error = error.to_string();
        f.last_failed = rfc3339_utc(unix_secs());
        let newly = !f.quarantined && f.attempts >= MAX_ATTEMPTS;
        f.quarantined |= newly;
        newly
    }

    /// Write the records atomically (temp file next to them, then rename).
    pub fn save(&self, entry: &LibraryEntry) -> io::Result<()> {
        let path = record_path(entry);
        fs::create_dir_all(dir(entry))?;
        let mut tmp = path.clone().into_os_string();
        tmp.push(format!(".tmp-{}", std::process::id()));
        let tmp = PathBuf::from(tmp);
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(&tmp, &path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

fn dir(entry: &LibraryEntry) -> PathBuf {
    entry.zip_path.with_file_name(DIR)
}

fn zip_name(entry: &LibraryEntry) -> String {
    entry
        .zip_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `<library>/vision_quarantine/<zip name>.json`.
pub fn record_path(entry: &LibraryEntry) -> PathBuf {
    dir(entry).join(format!("{}.json", zip_name(entry)))
}

/// `<library>/vision_quarantine/<zip name>/<asset path with "/" as "__">.png`.
pub fn thumbnail_path(entry: &LibraryEntry, game_path: &str) -> PathBuf {
    let name: String = game_path
        .trim_start_matches('/')
        .replace('/', "__")
        .chars()
        .map(|c| {
            if c.is_control() || r#"\:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    dir(entry).join(zip_name(entry)).join(format!("{name}.png"))
}

pub fn save_thumbnail(entry: &LibraryEntry, game_path: &str, image: &[u8]) -> io::Result<()> {
    let path = thumbnail_path(entry, game_path);
    fs::create_dir_all(path.with_file_name(""))?;
    fs::write(path, image)
}

/// Drop the picture of an asset that left quarantine; a missing file is fine.
pub fn remove_thumbnail(entry: &LibraryEntry, game_path: &str) {
    let _ = fs::remove_file(thumbnail_path(entry, game_path));
}
