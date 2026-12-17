//! Epic login reuse: reads the GTK app's `epic_auth.json` (schema 1), logs in through egs-api
//! (resume or refresh) and writes changed tokens back atomically in the same schema.
//! Token values are never printed or logged.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use egs_api::api::types::account::UserData;
use egs_api::EpicGames;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const SCHEMA: u32 = 1;
const FILE_NAME: &str = "epic_auth.json";
const MIN_TOKEN_VALIDITY_SECS: i64 = 600;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredAuth {
    pub schema: u32,
    pub access_token: Option<String>,
    pub token_type: Option<String>,
    pub expires_at: Option<String>,
    pub refresh_token: Option<String>,
    pub refresh_expires_at: Option<String>,
}

fn fmt_time(t: Option<DateTime<Utc>>) -> Option<String> {
    t.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

pub fn parse_time(s: &Option<String>) -> Option<DateTime<Utc>> {
    s.as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
}

fn usable(now: DateTime<Utc>, exp: Option<DateTime<Utc>>) -> bool {
    exp.is_some_and(|e| (e - now).num_seconds() > MIN_TOKEN_VALIDITY_SECS)
}

impl StoredAuth {
    pub fn from_user_data(ud: &UserData) -> Self {
        Self {
            schema: SCHEMA,
            access_token: ud.access_token().map(String::from),
            token_type: ud.token_type.clone(),
            expires_at: fmt_time(ud.expires_at),
            refresh_token: ud.refresh_token().map(String::from),
            refresh_expires_at: fmt_time(ud.refresh_expires_at),
        }
    }

    pub fn access_usable(&self, now: DateTime<Utc>) -> bool {
        self.access_token.as_deref().is_some_and(|t| !t.is_empty())
            && usable(now, parse_time(&self.expires_at))
    }

    pub fn refresh_usable(&self, now: DateTime<Utc>) -> bool {
        self.refresh_token.as_deref().is_some_and(|t| !t.is_empty())
            && usable(now, parse_time(&self.refresh_expires_at))
    }

    /// Tokens that are expired (by the usual margin) are left out so egs-api falls back to refresh.
    pub fn to_user_data(&self, now: DateTime<Utc>) -> UserData {
        let mut ud = UserData::new();
        if self.access_usable(now) {
            ud.set_access_token(self.access_token.clone());
            ud.expires_at = parse_time(&self.expires_at);
            ud.token_type = Some(
                self.token_type
                    .clone()
                    .unwrap_or_else(|| "bearer".to_string()),
            );
        }
        if self.refresh_usable(now) {
            ud.set_refresh_token(self.refresh_token.clone());
            ud.refresh_expires_at = parse_time(&self.refresh_expires_at);
        }
        ud
    }
}

/// `EAM_AUTH_FILE`, else the same place the GTK app uses (`<user data dir>/epic_asset_manager`).
pub fn auth_path() -> PathBuf {
    if let Some(p) = std::env::var_os("EAM_AUTH_FILE").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    };
    base.unwrap_or_else(|| PathBuf::from("."))
        .join("epic_asset_manager")
        .join(FILE_NAME)
}

/// Atomic write: temp file in the same directory, then rename over the target.
pub fn save_to(path: &Path, auth: &StoredAuth) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_vec_pretty(auth).map_err(std::io::Error::other)?;
    let tmp = dir.join(format!("{FILE_NAME}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Missing, unreadable, corrupt or other-schema files yield `None`.
pub fn load_from(path: &Path) -> Option<StoredAuth> {
    let data = std::fs::read(path).ok()?;
    match serde_json::from_slice::<StoredAuth>(&data) {
        Ok(a) if a.schema == SCHEMA => Some(a),
        _ => None,
    }
}

/// What to write back after a login: `None` when nothing changed. Fields the new session lacks
/// are kept from the old file so a partial session never erases a still-valid refresh token.
pub fn merge_for_save(old: &StoredAuth, new: &StoredAuth) -> Option<StoredAuth> {
    if new.access_token.is_none() && new.refresh_token.is_none() {
        return None;
    }
    let merged = StoredAuth {
        schema: SCHEMA,
        access_token: new.access_token.clone().or_else(|| old.access_token.clone()),
        token_type: new.token_type.clone().or_else(|| old.token_type.clone()),
        expires_at: new.expires_at.clone().or_else(|| old.expires_at.clone()),
        refresh_token: new
            .refresh_token
            .clone()
            .or_else(|| old.refresh_token.clone()),
        refresh_expires_at: new
            .refresh_expires_at
            .clone()
            .or_else(|| old.refresh_expires_at.clone()),
    };
    (&merged != old).then_some(merged)
}

/// Account id = the `sub` claim of the access token JWT.
pub fn jwt_sub(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v.get("sub")?.as_str().map(str::to_string)
}

pub struct Session {
    pub eg: EpicGames,
    pub account_id: String,
}

pub async fn connect() -> Result<Session> {
    let path = auth_path();
    let stored = load_from(&path).ok_or_else(|| {
        anyhow!(
            "no usable Epic login file at {} (sign in with the Asset Manager first, or set EAM_AUTH_FILE)",
            path.display()
        )
    })?;
    let mut eg = EpicGames::new();
    eg.set_user_details(stored.to_user_data(Utc::now()));
    if !eg.login().await {
        bail!(
            "Epic login failed (refresh token expired or rejected); sign in again with the Asset Manager"
        );
    }
    let ud = eg.user_details();
    let new = StoredAuth::from_user_data(&ud);
    if let Some(merged) = merge_for_save(&stored, &new) {
        save_to(&path, &merged)
            .with_context(|| format!("writing refreshed login to {}", path.display()))?;
        eprintln!("[eam_fab] refreshed login saved to {}", path.display());
    }
    let account_id = ud
        .account_id
        .clone()
        .filter(|a| !a.is_empty())
        .or_else(|| ud.access_token().and_then(jwt_sub))
        .ok_or_else(|| anyhow!("cannot determine the account id (no account_id, no JWT sub)"))?;
    Ok(Session { eg, account_id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn tmp_file() -> PathBuf {
        let n = N.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir()
            .join(format!("eam_fab_test_{}_{}", std::process::id(), n))
            .join("epic_auth.json")
    }

    fn sample() -> StoredAuth {
        StoredAuth {
            schema: 1,
            access_token: Some("a.b.c".into()),
            token_type: Some("bearer".into()),
            expires_at: Some("2030-01-01T00:00:00.000Z".into()),
            refresh_token: Some("r".into()),
            refresh_expires_at: Some("2030-02-01T00:00:00.000Z".into()),
        }
    }

    #[test]
    fn round_trip_keeps_schema() {
        let p = tmp_file();
        let a = sample();
        save_to(&p, &a).unwrap();
        assert_eq!(load_from(&p), Some(a));
        let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        let mut keys: Vec<_> = raw.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "access_token",
                "expires_at",
                "refresh_expires_at",
                "refresh_token",
                "schema",
                "token_type"
            ]
        );
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn wrong_schema_and_corrupt_are_none() {
        let p = tmp_file();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"not json").unwrap();
        assert_eq!(load_from(&p), None);
        let mut a = sample();
        a.schema = 9;
        std::fs::write(&p, serde_json::to_vec(&a).unwrap()).unwrap();
        assert_eq!(load_from(&p), None);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn user_data_round_trip() {
        let now: DateTime<Utc> = "2029-01-01T00:00:00Z".parse().unwrap();
        let ud = sample().to_user_data(now);
        let back = StoredAuth::from_user_data(&ud);
        assert_eq!(back.access_token, sample().access_token);
        assert_eq!(back.refresh_token, sample().refresh_token);
        assert_eq!(back.expires_at, sample().expires_at);
        // expired tokens are left out
        let late: DateTime<Utc> = "2031-01-01T00:00:00Z".parse().unwrap();
        let ud = sample().to_user_data(late);
        assert!(ud.access_token().is_none() && ud.refresh_token().is_none());
    }

    #[test]
    fn merge_only_when_changed_and_keeps_old_fields() {
        let old = sample();
        assert_eq!(merge_for_save(&old, &old), None);
        let mut new = old.clone();
        new.access_token = Some("x.y.z".into());
        new.refresh_token = None;
        let m = merge_for_save(&old, &new).unwrap();
        assert_eq!(m.access_token.as_deref(), Some("x.y.z"));
        assert_eq!(m.refresh_token.as_deref(), Some("r"));
        let empty = StoredAuth {
            access_token: None,
            refresh_token: None,
            ..old.clone()
        };
        assert_eq!(merge_for_save(&old, &empty), None);
    }

    #[test]
    fn jwt_sub_is_decoded() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"sub":"abc123","x":1}"#);
        assert_eq!(jwt_sub(&format!("h.{payload}.s")).as_deref(), Some("abc123"));
        assert_eq!(jwt_sub("nonsense"), None);
    }
}
