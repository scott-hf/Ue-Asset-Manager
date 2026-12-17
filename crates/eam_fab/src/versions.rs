//! Pure logic: normalize and merge Fab library items and legacy marketplace catalog releases.

use egs_api::api::types::asset_info::AssetInfo;
use egs_api::api::types::epic_asset::EpicAsset;
use egs_api::api::types::fab_library::FabAsset;
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Version {
    /// appName (legacy) or artifactId (fab); the value `download --id` takes.
    pub id: String,
    pub sources: Vec<String>,
    pub engine_versions: Vec<String>,
    pub platforms: Vec<String>,
    pub build_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Item {
    pub title: String,
    pub sources: Vec<String>,
    pub fab_asset_id: Option<String>,
    pub catalog_item_id: Option<String>,
    pub namespace: Option<String>,
    pub versions: Vec<Version>,
}

/// `UE_5.9` / `ue 5.9` / `5.9` -> `5.9`.
pub fn normalize_engine(s: &str) -> String {
    let t = s.trim();
    let lower = t.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("ue_")
        .or_else(|| lower.strip_prefix("ue"))
        .unwrap_or(&lower)
        .trim_start_matches(['_', ' ', '-']);
    rest.to_string()
}

/// Lowercase alphanumerics only, so "City Sample" matches "CitySample".
pub fn norm_title(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub fn title_matches(title: &str, query: &str) -> bool {
    let q = norm_title(query);
    !q.is_empty() && norm_title(title).contains(&q)
}

fn version_key(v: &Version) -> (u64, u64, u64, String) {
    let first = v.engine_versions.first().cloned().unwrap_or_default();
    let mut it = first.split('.').map(|p| p.parse::<u64>().unwrap_or(u64::MAX));
    let a = it.next().unwrap_or(u64::MAX);
    let b = it.next().unwrap_or(u64::MAX);
    let c = it.next().unwrap_or(0);
    (a, b, c, v.id.clone())
}

fn union_sorted(a: &[String], b: &[String]) -> Vec<String> {
    a.iter()
        .chain(b.iter())
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Merge versions with the same id (union of sources/engines/platforms), sorted by engine.
pub fn merge_versions(list: Vec<Version>) -> Vec<Version> {
    let mut out: Vec<Version> = Vec::new();
    for v in list {
        match out.iter_mut().find(|o| o.id == v.id) {
            Some(o) => {
                o.sources = union_sorted(&o.sources, &v.sources);
                o.engine_versions = union_sorted(&o.engine_versions, &v.engine_versions);
                o.platforms = union_sorted(&o.platforms, &v.platforms);
                if o.build_version.is_none() {
                    o.build_version = v.build_version;
                }
            }
            None => out.push(v),
        }
    }
    out.sort_by_key(version_key);
    out
}

/// Merge items describing the same product: same catalog item id, or same normalized title.
pub fn merge_items(list: Vec<Item>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::new();
    for it in list {
        let pos = out.iter().position(|o| {
            (o.catalog_item_id.is_some() && o.catalog_item_id == it.catalog_item_id)
                || norm_title(&o.title) == norm_title(&it.title)
        });
        match pos {
            Some(i) => {
                let o = &mut out[i];
                o.sources = union_sorted(&o.sources, &it.sources);
                o.fab_asset_id = o.fab_asset_id.take().or(it.fab_asset_id);
                o.catalog_item_id = o.catalog_item_id.take().or(it.catalog_item_id);
                o.namespace = o.namespace.take().or(it.namespace);
                let mut all = std::mem::take(&mut o.versions);
                all.extend(it.versions);
                o.versions = merge_versions(all);
            }
            None => out.push(it),
        }
    }
    for o in &mut out {
        o.versions = merge_versions(std::mem::take(&mut o.versions));
    }
    out.sort_by_key(|a| a.title.to_lowercase());
    out
}

pub fn fab_item(a: &FabAsset) -> Item {
    let versions = a
        .project_versions
        .iter()
        .map(|pv| {
            let build = pv
                .build_versions
                .iter()
                .find(|b| b.platform.eq_ignore_ascii_case("windows"))
                .or_else(|| pv.build_versions.first())
                .map(|b| b.build_version.clone());
            Version {
                id: pv.artifact_id.clone(),
                sources: vec!["fab".into()],
                engine_versions: union_sorted(
                    &pv.engine_versions
                        .iter()
                        .map(|e| normalize_engine(e))
                        .collect::<Vec<_>>(),
                    &[],
                ),
                platforms: union_sorted(&pv.target_platforms, &[]),
                build_version: build,
            }
        })
        .collect();
    Item {
        title: a.title.clone(),
        sources: vec!["fab".into()],
        fab_asset_id: Some(a.asset_id.clone()),
        catalog_item_id: a.legacy_item_id.clone().filter(|s| !s.is_empty()),
        namespace: Some(a.asset_namespace.clone()),
        versions: merge_versions(versions),
    }
}

/// One legacy catalog item: its owned app names (`assets`) plus catalog metadata when known.
pub fn legacy_item(title: &str, assets: &[EpicAsset], info: Option<&AssetInfo>) -> Option<Item> {
    let first = assets.first()?;
    let mut versions: Vec<Version> = Vec::new();
    if let Some(info) = info {
        for r in info.release_info.iter().flatten() {
            let Some(app) = r.app_id.clone().filter(|s| !s.is_empty()) else {
                continue;
            };
            let build = assets
                .iter()
                .find(|a| a.app_name == app)
                .map(|a| a.build_version.clone())
                .filter(|s| !s.is_empty());
            versions.push(Version {
                id: app,
                sources: vec!["legacy".into()],
                engine_versions: union_sorted(
                    &r.compatible_apps
                        .iter()
                        .flatten()
                        .map(|e| normalize_engine(e))
                        .collect::<Vec<_>>(),
                    &[],
                ),
                platforms: union_sorted(r.platform.as_deref().unwrap_or(&[]), &[]),
                build_version: build,
            });
        }
    }
    for a in assets {
        if !versions.iter().any(|v| v.id == a.app_name) {
            versions.push(Version {
                id: a.app_name.clone(),
                sources: vec!["legacy".into()],
                engine_versions: vec![],
                platforms: vec![],
                build_version: Some(a.build_version.clone()).filter(|s| !s.is_empty()),
            });
        }
    }
    Some(Item {
        title: title.to_string(),
        sources: vec!["legacy".into()],
        fab_asset_id: None,
        catalog_item_id: Some(first.catalog_item_id.clone()),
        namespace: Some(first.namespace.clone()),
        versions: merge_versions(versions),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use egs_api::api::types::fab_library::{BuildVersion, ProjectVersion};

    fn v(id: &str, src: &str, eng: &[&str]) -> Version {
        Version {
            id: id.into(),
            sources: vec![src.into()],
            engine_versions: eng.iter().map(|s| s.to_string()).collect(),
            platforms: vec![],
            build_version: None,
        }
    }

    #[test]
    fn engine_normalization() {
        assert_eq!(normalize_engine("UE_5.9"), "5.9");
        assert_eq!(normalize_engine(" ue_5.0 "), "5.0");
        assert_eq!(normalize_engine("5.3"), "5.3");
    }

    #[test]
    fn title_matching_ignores_spaces_and_case() {
        assert!(title_matches("City Sample", "citysample"));
        assert!(title_matches("CitySample", "City Sample"));
        assert!(!title_matches("Matrix", "City"));
        assert!(!title_matches("Anything", "  "));
    }

    #[test]
    fn merge_unions_and_sorts_numerically() {
        let list = vec![
            v("CitySample_5.10", "legacy", &["5.10"]),
            v("CitySample_5.9", "fab", &["5.9"]),
            v("CitySample_5.9", "legacy", &["5.9"]),
            v("CitySample_5.2", "legacy", &["5.2"]),
        ];
        let m = merge_versions(list);
        let ids: Vec<_> = m.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, ["CitySample_5.2", "CitySample_5.9", "CitySample_5.10"]);
        assert_eq!(m[1].sources, ["fab", "legacy"]);
    }

    #[test]
    fn fab_item_normalizes_and_merges_with_legacy() {
        let fab = FabAsset {
            asset_id: "ba9b".into(),
            asset_namespace: "ue".into(),
            title: "City Sample".into(),
            legacy_item_id: Some("5629".into()),
            project_versions: vec![ProjectVersion {
                artifact_id: "CitySample_5.9".into(),
                engine_versions: vec!["UE_5.9".into()],
                target_platforms: vec!["Windows".into(), "Mac".into()],
                build_versions: vec![BuildVersion {
                    build_version: "5.9.0-1".into(),
                    platform: "Windows".into(),
                }],
            }],
            ..Default::default()
        };
        let a = fab_item(&fab);
        assert_eq!(a.versions[0].engine_versions, ["5.9"]);
        assert_eq!(a.versions[0].build_version.as_deref(), Some("5.9.0-1"));
        let legacy = Item {
            title: "City Sample".into(),
            sources: vec!["legacy".into()],
            fab_asset_id: None,
            catalog_item_id: Some("5629".into()),
            namespace: Some("ue".into()),
            versions: vec![v("CitySample_5.8", "legacy", &["5.8"]), v("CitySample_5.9", "legacy", &["5.9"])],
        };
        let merged = merge_items(vec![a, legacy]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].sources, ["fab", "legacy"]);
        assert_eq!(merged[0].versions.len(), 2);
        assert_eq!(merged[0].versions[1].sources, ["fab", "legacy"]);
        assert_eq!(merged[0].fab_asset_id.as_deref(), Some("ba9b"));
    }
}
