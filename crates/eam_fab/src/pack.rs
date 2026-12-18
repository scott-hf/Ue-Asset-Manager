//! Pack a finished vault folder into a zip for the asset sanitizer's import inbox.
//!
//! The sanitizer (`crates/ue_asset_library/src/pipeline.rs`) claims `*.zip` files that stay
//! unchanged for a while and ignores `*.part`. The zip is therefore written as `<name>.zip.part`
//! and renamed once complete, so a half-written archive is never picked up.

use anyhow::{bail, Context, Result};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Result of [`pack_dir`].
#[derive(Debug, Clone)]
pub struct Packed {
    pub zip_path: PathBuf,
    pub files: u64,
    pub bytes: u64,
    pub zip_bytes: u64,
}

/// `<zip_dir>/<app_name>.zip`; refuses names that could escape `zip_dir`.
pub fn zip_target(zip_dir: &Path, app_name: &str) -> Result<PathBuf> {
    if app_name.is_empty()
        || app_name == "."
        || app_name == ".."
        || app_name.contains(['/', '\\', ':', '\0'])
    {
        bail!("unsafe app name for a zip file name: {app_name:?}");
    }
    Ok(zip_dir.join(format!("{app_name}.zip")))
}

fn collect(dir: &Path, rel: &str, out: &mut Vec<(PathBuf, String)>) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let rel_name = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let ft = e.file_type()?;
        if ft.is_dir() {
            collect(&e.path(), &rel_name, out)?;
        } else if ft.is_file() {
            out.push((e.path(), rel_name));
        }
    }
    Ok(())
}

fn write_zip(data_dir: &Path, part: &Path) -> Result<(u64, u64)> {
    let mut files = Vec::new();
    collect(data_dir, "", &mut files)
        .with_context(|| format!("scanning {}", data_dir.display()))?;
    if files.is_empty() {
        bail!("nothing to pack: {} has no files", data_dir.display());
    }
    let f = File::create(part).with_context(|| format!("creating {}", part.display()))?;
    let mut w = ZipWriter::new(BufWriter::with_capacity(1 << 20, f));
    let (mut n, mut total) = (0u64, 0u64);
    for (path, name) in &files {
        let len = fs::metadata(path)?.len();
        // UE packages are already compressed; storing keeps a multi-hundred-GB pack fast.
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .large_file(len >= u32::MAX as u64);
        w.start_file(name.as_str(), opts)?;
        let mut src = File::open(path).with_context(|| format!("reading {}", path.display()))?;
        total += io::copy(&mut src, &mut w)?;
        n += 1;
    }
    let mut inner = w.finish()?;
    inner.flush()?;
    let file = inner.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    Ok((n, total))
}

/// Zip the contents of `data_dir` (paths relative to it, `/` separators) into
/// `<zip_dir>/<app_name>.zip`. Written as `.zip.part`, renamed when complete; the `.part` is
/// removed on failure. An existing zip of the same name is replaced.
pub fn pack_dir(data_dir: &Path, zip_dir: &Path, app_name: &str) -> Result<Packed> {
    let target = zip_target(zip_dir, app_name)?;
    if !data_dir.is_dir() {
        bail!("vault data folder not found: {}", data_dir.display());
    }
    fs::create_dir_all(zip_dir).with_context(|| format!("creating {}", zip_dir.display()))?;
    let part = zip_dir.join(format!("{app_name}.zip.part"));
    match write_zip(data_dir, &part) {
        Ok((files, bytes)) => {
            if let Err(e) = fs::rename(&part, &target) {
                let _ = fs::remove_file(&part);
                return Err(e).with_context(|| format!("renaming to {}", target.display()));
            }
            let zip_bytes = fs::metadata(&target)?.len();
            Ok(Packed {
                zip_path: target,
                files,
                bytes,
                zip_bytes,
            })
        }
        Err(e) => {
            let _ = fs::remove_file(&part);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("eam_fab_pack_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn fake_vault_becomes_complete_zip_without_part() {
        let root = scratch("ok");
        let data = root.join("vault/CitySample_5.9/data");
        fs::create_dir_all(data.join("Content/Maps")).unwrap();
        fs::write(data.join("Content/Maps/A.umap"), b"map-bytes").unwrap();
        fs::write(data.join("Content/B.uasset"), b"b").unwrap();
        fs::write(data.join("Foo.uplugin"), b"{}").unwrap();
        let out = root.join("inbox");
        // a stale partial from an earlier crash must not survive
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("CitySample_5.9.zip.part"), b"junk").unwrap();

        let p = pack_dir(&data, &out, "CitySample_5.9").unwrap();
        assert_eq!(p.zip_path, out.join("CitySample_5.9.zip"));
        assert_eq!(p.files, 3);
        assert_eq!(p.bytes, 9 + 1 + 2);
        assert!(p.zip_bytes > 0);
        let left: Vec<String> = fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["CitySample_5.9.zip"], "no .part may remain");

        let mut z = zip::ZipArchive::new(File::open(&p.zip_path).unwrap()).unwrap();
        let mut names: Vec<String> = z.file_names().map(String::from).collect();
        names.sort();
        assert_eq!(
            names,
            ["Content/B.uasset", "Content/Maps/A.umap", "Foo.uplugin"]
        );
        let mut s = String::new();
        z.by_name("Content/Maps/A.umap")
            .unwrap()
            .read_to_string(&mut s)
            .unwrap();
        assert_eq!(s, "map-bytes");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_or_missing_data_fails_and_leaves_no_part() {
        let root = scratch("bad");
        let data = root.join("data");
        let out = root.join("inbox");
        assert!(pack_dir(&data, &out, "X").is_err());
        fs::create_dir_all(&data).unwrap();
        assert!(pack_dir(&data, &out, "X").is_err());
        assert!(!out.join("X.zip.part").exists());
        assert!(!out.join("X.zip").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unsafe_names_are_refused() {
        let d = Path::new("inbox");
        for n in ["", "..", "a/b", "a\\b", "C:x"] {
            assert!(zip_target(d, n).is_err(), "{n}");
        }
        assert!(zip_target(d, "CitySample_5.9").is_ok());
    }
}
