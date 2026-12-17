//! Path safety for manifest file names and the project mapping (plugin layout logic mirrors
//! `src/ui/widgets/download_manager/plugin_layout.rs` of the GTK app).

use anyhow::{bail, Result};
use std::path::PathBuf;

/// Validate a manifest file name and turn it into a relative path. Refuses absolute names,
/// drive letters, `..`, `.`, empty components, NUL and `:` (NTFS streams).
pub fn safe_rel_path(name: &str) -> Result<PathBuf> {
    let norm = name.replace('\\', "/");
    if norm.is_empty() {
        bail!("empty file name in manifest");
    }
    if norm.starts_with('/') {
        bail!("absolute file name in manifest: {name}");
    }
    let mut out = PathBuf::new();
    for comp in norm.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            bail!("unsafe path component in manifest file name: {name}");
        }
        if comp.contains([':', '\0']) {
            bail!("unsafe character in manifest file name: {name}");
        }
        out.push(comp);
    }
    Ok(out)
}

pub type PluginRoot = (String, String);

const LAYOUT_PREFIXES: [&str; 3] = ["Engine/Plugins/Marketplace/", "Engine/Plugins/", "Plugins/"];

fn split_root(file: &str) -> Option<(String, String, String)> {
    let normalized = file.replace('\\', "/");
    let normalized = normalized.trim_start_matches('/');
    for prefix in LAYOUT_PREFIXES {
        if let Some(rest) = normalized.strip_prefix(prefix) {
            let (folder, inner) = rest.split_once('/')?;
            if folder.is_empty() || inner.is_empty() {
                return None;
            }
            return Some((
                format!("{prefix}{folder}/"),
                folder.to_string(),
                inner.to_string(),
            ));
        }
    }
    None
}

fn strip_release_suffix(folder: &str) -> Option<String> {
    let v = folder.rfind('V')?;
    let (head, digits) = (&folder[..v], &folder[v + 1..]);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) || head.len() <= 12 {
        return None;
    }
    let (name, hash) = head.split_at(head.len() - 12);
    let is_hash = hash
        .chars()
        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    (is_hash && !name.is_empty()).then(|| name.to_string())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\', ':']) && name != "." && name != ".."
}

pub fn plugin_roots(files: &[String]) -> Result<Vec<PluginRoot>, String> {
    let mut roots: Vec<(String, String, Vec<String>)> = Vec::new();
    for file in files {
        let Some((prefix, folder, inner)) = split_root(file) else {
            continue;
        };
        let idx = match roots.iter().position(|r| r.0 == prefix) {
            Some(i) => i,
            None => {
                roots.push((prefix, folder, Vec::new()));
                roots.len() - 1
            }
        };
        if !inner.contains('/') {
            if let Some(stem) = inner.strip_suffix(".uplugin") {
                roots[idx].2.push(stem.to_string());
            }
        }
    }
    let mut result = Vec::new();
    for (prefix, folder, mut stems) in roots {
        stems.sort();
        stems.dedup();
        let name = match stems.len() {
            1 => Some(stems.remove(0)),
            0 if prefix.starts_with("Engine/Plugins/Marketplace/") => strip_release_suffix(&folder),
            0 => Some(folder.clone()),
            _ => None,
        };
        match name.filter(|n| valid_name(n)) {
            Some(name) => result.push((prefix, name)),
            None => {
                return Err(format!(
                    "Cannot determine the plugin name for '{}' ({} .uplugin files)",
                    prefix.trim_end_matches('/'),
                    stems.len()
                ));
            }
        }
    }
    Ok(result)
}

pub fn map_plugin_path(roots: &[PluginRoot], file: &str) -> Option<String> {
    let (prefix, _, inner) = split_root(file)?;
    if inner.split('/').any(|c| c == ".." || c.is_empty()) {
        return None;
    }
    let (_, name) = roots.iter().find(|(p, _)| *p == prefix)?;
    Some(format!("Plugins/{name}/{inner}"))
}

/// Heuristic stand-in for the app's `is_plugin` flag: a plugin pack has an `.uplugin` at the
/// root of a plugin folder and ships nothing under `Content/`.
pub fn looks_like_plugin(files: &[String]) -> bool {
    let has_uplugin = files.iter().any(|f| {
        split_root(f).is_some_and(|(_, _, inner)| !inner.contains('/') && inner.ends_with(".uplugin"))
    });
    let has_content = files
        .iter()
        .any(|f| f.replace('\\', "/").trim_start_matches('/').starts_with("Content/"));
    has_uplugin && !has_content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_paths_accepted() {
        assert_eq!(
            safe_rel_path("Content/Maps/a.umap").unwrap(),
            PathBuf::from("Content").join("Maps").join("a.umap")
        );
        assert!(safe_rel_path("Content\\Maps\\a.umap").is_ok());
        assert!(safe_rel_path("a.txt").is_ok());
    }

    #[test]
    fn unsafe_paths_refused() {
        for bad in [
            "",
            "../x",
            "a/../../x",
            "/etc/passwd",
            "\\windows\\x",
            "C:/x",
            "C:\\x",
            "a/./b",
            "a//b",
            "a/b/",
            "a/b.txt:stream",
            "a\0b",
            "..",
        ] {
            assert!(safe_rel_path(bad).is_err(), "should refuse {bad:?}");
        }
    }

    #[test]
    fn plugin_detection_and_mapping() {
        let f: Vec<String> = [
            "Engine/Plugins/Marketplace/UIEffectaaaff14a0cffV9/Foo.uplugin",
            "Engine/Plugins/Marketplace/UIEffectaaaff14a0cffV9/Source/A.cpp",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert!(looks_like_plugin(&f));
        let roots = plugin_roots(&f).unwrap();
        assert_eq!(
            map_plugin_path(&roots, &f[1]).as_deref(),
            Some("Plugins/Foo/Source/A.cpp")
        );
        assert_eq!(map_plugin_path(&roots, "Content/x.uasset"), None);
        assert!(!looks_like_plugin(&["Content/a.uasset".to_string()]));
    }
}
