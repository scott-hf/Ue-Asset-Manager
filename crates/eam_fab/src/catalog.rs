//! Network side of listing/resolving: Fab library + legacy marketplace assets.

use crate::auth::{self, Session};
use crate::versions::{self, Item};
use anyhow::{anyhow, bail, Result};
use egs_api::api::types::epic_asset::EpicAsset;
use egs_api::api::types::fab_library::FabAsset;
use futures_util::stream::{self, StreamExt};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

pub async fn fab_library(s: &mut Session) -> Result<Vec<FabAsset>> {
    let id = s.account_id.clone();
    let lib = s
        .eg
        .try_fab_library_items(id)
        .await
        .map_err(|e| anyhow!("Fab library request failed: {e:?}"))?;
    Ok(lib.results)
}

pub async fn legacy_assets(s: &mut Session, platform: &str) -> Result<Vec<EpicAsset>> {
    s.eg
        .try_list_assets(Some(platform.to_string()), None)
        .await
        .map_err(|e| anyhow!("launcher asset list failed: {e:?}"))
}

fn title_cache_path() -> PathBuf {
    auth::auth_path().with_file_name("eam_fab_titles.json")
}

fn load_title_cache() -> HashMap<String, String> {
    std::fs::read(title_cache_path())
        .ok()
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default()
}

fn save_title_cache(c: &HashMap<String, String>) {
    if let Ok(json) = serde_json::to_vec(c) {
        let p = title_cache_path();
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// Items matching `query`. Legacy titles are not in the launcher asset list, so legacy candidates
/// are the catalog ids linked from matching Fab items, app names that look like the query, and
/// ids whose title is cached from an earlier `deep` scan. `deep` looks up every catalog item.
pub async fn list_versions(s: &mut Session, query: &str, deep: bool) -> Result<Vec<Item>> {
    if versions::norm_title(query).is_empty() {
        bail!("query must not be empty");
    }
    let fab = fab_library(s).await?;
    let legacy = legacy_assets(s, "Windows").await?;
    eprintln!(
        "[eam_fab] fab library: {} items, launcher assets: {}",
        fab.len(),
        legacy.len()
    );

    let mut items: Vec<Item> = Vec::new();
    let mut want_catalog: BTreeMap<String, ()> = BTreeMap::new();
    for a in &fab {
        if versions::title_matches(&a.title, query) {
            items.push(versions::fab_item(a));
            if let Some(l) = a.legacy_item_id.as_ref().filter(|l| !l.is_empty()) {
                want_catalog.insert(l.clone(), ());
            }
        }
    }

    let mut by_catalog: BTreeMap<String, Vec<EpicAsset>> = BTreeMap::new();
    for a in legacy {
        by_catalog.entry(a.catalog_item_id.clone()).or_default().push(a);
    }

    let mut cache = load_title_cache();
    if deep {
        let missing: Vec<EpicAsset> = by_catalog
            .values()
            .filter(|v| !cache.contains_key(&v[0].catalog_item_id))
            .map(|v| v[0].clone())
            .collect();
        eprintln!("[eam_fab] deep scan: {} catalog lookups", missing.len());
        let eg = s.eg.clone();
        let res: Vec<(String, Option<String>)> = stream::iter(missing)
            .map(|a| {
                let mut eg = eg.clone();
                async move {
                    let title = eg.asset_info(&a).await.and_then(|i| i.title);
                    (a.catalog_item_id, title)
                }
            })
            .buffer_unordered(16)
            .collect()
            .await;
        for (id, t) in res {
            if let Some(t) = t {
                cache.insert(id, t);
            }
        }
        save_title_cache(&cache);
    }
    for (cid, assets) in &by_catalog {
        let name_hit = assets
            .iter()
            .any(|a| versions::title_matches(&a.app_name, query));
        let cache_hit = cache
            .get(cid)
            .is_some_and(|t| versions::title_matches(t, query));
        if name_hit || cache_hit {
            want_catalog.insert(cid.clone(), ());
        }
    }

    let mut targets: Vec<(String, Vec<EpicAsset>)> = Vec::new();
    for cid in want_catalog.keys() {
        if let Some(assets) = by_catalog.get(cid) {
            targets.push((cid.clone(), assets.clone()));
        }
    }
    let eg = s.eg.clone();
    let looked: Vec<Option<Item>> = stream::iter(targets)
        .map(|(_cid, assets)| {
            let mut eg = eg.clone();
            async move {
                let info = eg.asset_info(&assets[0]).await;
                let title = info
                    .as_ref()
                    .and_then(|i| i.title.clone())
                    .unwrap_or_else(|| assets[0].app_name.clone());
                versions::legacy_item(&title, &assets, info.as_ref())
            }
        })
        .buffer_unordered(8)
        .collect()
        .await;
    for it in looked.into_iter().flatten() {
        if versions::title_matches(&it.title, query) || it.catalog_item_id.is_some() {
            items.push(it);
        }
    }
    // Keep only items that match the query by title after merging (legacy hits via app name
    // or via the fab link can carry a different title).
    let merged = versions::merge_items(items);
    Ok(merged
        .into_iter()
        .filter(|i| versions::title_matches(&i.title, query) || i.fab_asset_id.is_some())
        .collect())
}

/// Where a version id can be downloaded from.
#[derive(Debug, Clone)]
pub enum Source {
    Fab {
        asset_id: String,
        namespace: String,
        artifact_id: String,
    },
    Legacy {
        asset: Box<EpicAsset>,
    },
}

impl Source {
    pub fn name(&self) -> &'static str {
        match self {
            Source::Fab { .. } => "fab",
            Source::Legacy { .. } => "legacy",
        }
    }
}

/// `pref`: "auto" (fab first), "fab" or "legacy".
pub async fn resolve(s: &mut Session, id: &str, platform: &str, pref: &str) -> Result<Source> {
    let mut fab_hit: Option<Source> = None;
    let mut legacy_hit: Option<Source> = None;
    if pref != "legacy" {
        for a in fab_library(s).await? {
            if let Some(pv) = a.project_versions.iter().find(|pv| pv.artifact_id == id) {
                fab_hit = Some(Source::Fab {
                    asset_id: a.asset_id.clone(),
                    namespace: a.asset_namespace.clone(),
                    artifact_id: pv.artifact_id.clone(),
                });
                break;
            }
        }
    }
    if pref != "fab" && (fab_hit.is_none() || pref == "legacy") {
        if let Some(a) = legacy_assets(s, platform)
            .await?
            .into_iter()
            .find(|a| a.app_name == id)
        {
            legacy_hit = Some(Source::Legacy { asset: Box::new(a) });
        }
    }
    fab_hit
        .or(legacy_hit)
        .ok_or_else(|| anyhow!("id '{id}' not found in the Fab library or the launcher asset list (source preference: {pref})"))
}
