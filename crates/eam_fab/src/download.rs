//! Manifest resolution and the chunk download / assemble / verify engine.

use crate::auth::Session;
use crate::catalog::Source;
use crate::paths;
use anyhow::{anyhow, bail, Context, Result};
use egs_api::api::types::chunk::Chunk;
use egs_api::api::types::download_manifest::DownloadManifest;
use futures_util::stream::{self, StreamExt};
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;
use tokio::sync::{OnceCell, Semaphore};

const CHUNK_RETRIES: usize = 6;
const NET_PARALLEL: usize = 16;
const FILE_PARALLEL: usize = 4;
const PREFETCH: usize = 8;

#[derive(Debug, Clone)]
pub struct Part {
    pub guid: String,
    pub offset: u64,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub name: String,
    pub rel: PathBuf,
    pub hash: String,
    pub parts: Vec<Part>,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub app_name: String,
    pub build_version: String,
    pub files: Vec<FileEntry>,
    pub urls: HashMap<String, Vec<String>>,
    pub download_size: u64,
    pub total_size: u64,
}

impl Plan {
    /// Same inputs as the app: `dms[0]` supplies the files, every manifest supplies mirrors.
    pub fn from_manifests(dms: &[DownloadManifest], fallback_name: &str) -> Result<Plan> {
        let dm = dms.first().ok_or_else(|| anyhow!("no download manifests"))?;
        let mut urls: HashMap<String, Vec<String>> = HashMap::new();
        for m in dms {
            for f in m.files().values() {
                for p in &f.file_chunk_parts {
                    if let Some(l) = &p.link {
                        let list = urls.entry(p.guid.clone()).or_default();
                        let l = l.to_string();
                        if !list.contains(&l) {
                            list.push(l);
                        }
                    }
                }
            }
        }
        let mut files = Vec::new();
        for f in &dm.file_manifest_list {
            let rel = paths::safe_rel_path(&f.filename)?;
            let mut parts = Vec::new();
            let mut size = 0u64;
            for p in &f.file_chunk_parts {
                if !urls.contains_key(&p.guid) {
                    bail!("chunk {} of {} has no download link", p.guid, f.filename);
                }
                size += p.size as u64;
                parts.push(Part {
                    guid: p.guid.clone(),
                    offset: p.offset as u64,
                    size: p.size as u64,
                });
            }
            files.push(FileEntry {
                name: f.filename.clone(),
                rel,
                hash: f.file_hash.to_lowercase(),
                parts,
                size,
            });
        }
        files.sort_by(|a, b| a.name.cmp(&b.name));
        let app_name = if dm.app_name_string.is_empty() {
            fallback_name.to_string()
        } else {
            dm.app_name_string.clone()
        };
        paths::safe_rel_path(&app_name).context("manifest app name is not a safe directory name")?;
        Ok(Plan {
            app_name,
            build_version: dm.build_version_string.clone(),
            files,
            urls,
            download_size: dm.total_download_size() as u64,
            total_size: dm.total_size() as u64,
        })
    }
}

/// Fetch the download manifests for a resolved source.
pub async fn fetch_manifests(
    s: &mut Session,
    src: &Source,
    platform: &str,
) -> Result<Vec<DownloadManifest>> {
    match src {
        Source::Legacy { asset } => {
            let manifest = s
                .eg
                .try_asset_manifest(
                    Some(platform.to_string()),
                    None,
                    Some(asset.namespace.clone()),
                    Some(asset.catalog_item_id.clone()),
                    Some(asset.app_name.clone()),
                )
                .await
                .map_err(|e| anyhow!("asset manifest request failed: {e:?}"))?;
            let dms = s.eg.asset_download_manifests(manifest).await;
            if dms.is_empty() {
                bail!("no download manifests could be fetched for {}", asset.app_name);
            }
            Ok(dms)
        }
        Source::Fab {
            asset_id,
            namespace,
            artifact_id,
        } => {
            let infos = s
                .eg
                .fab_asset_manifest(artifact_id, namespace, asset_id, Some(platform))
                .await
                .map_err(|e| anyhow!("fab asset manifest request failed: {e:?}"))?;
            let info = infos
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("no download info returned for {artifact_id}"))?;
            let mut last = None;
            for base in info.distribution_point_base_urls.clone() {
                match s.eg.fab_download_manifest(info.clone(), &base).await {
                    Ok(m) => return Ok(vec![m]),
                    Err(e) => last = Some(format!("{e:?}")),
                }
            }
            bail!(
                "no usable distribution point for {artifact_id}: {}",
                last.unwrap_or_else(|| "no base urls".into())
            )
        }
    }
}

#[derive(Default)]
pub struct Progress {
    pub phase: Mutex<String>,
    pub total_files: AtomicU64,
    pub files_done: AtomicU64,
    pub download_total: AtomicU64,
    pub downloaded: AtomicU64,
    pub written: AtomicU64,
}

impl Progress {
    pub fn set_phase(&self, p: &str) {
        *self.phase.lock().unwrap() = p.to_string();
    }
    pub fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "event": "progress",
            "phase": self.phase.lock().unwrap().clone(),
            "files_done": self.files_done.load(Ordering::Relaxed),
            "files_total": self.total_files.load(Ordering::Relaxed),
            "downloaded_bytes": self.downloaded.load(Ordering::Relaxed),
            "download_total_bytes": self.download_total.load(Ordering::Relaxed),
            "written_bytes": self.written.load(Ordering::Relaxed),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PluginMode {
    Auto,
    On,
    Off,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub vault_dir: PathBuf,
    /// Directory containing the `.uproject`.
    pub project_dir: Option<PathBuf>,
    /// Extract straight into the project, skipping the vault copy (non-plugins only).
    pub no_vault: bool,
    pub overwrite: bool,
    pub plugin_mode: PluginMode,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub files: u64,
    pub bytes: u64,
    pub skipped_existing: u64,
    pub project_files_copied: u64,
    pub vault_path: Option<String>,
    pub project_path: Option<String>,
}

struct Ctx {
    plan: Plan,
    client: reqwest::Client,
    net: Semaphore,
    temp: PathBuf,
    data: PathBuf,
    cells: Mutex<HashMap<String, Arc<OnceCell<()>>>>,
    refs: Mutex<HashMap<String, usize>>,
    progress: Arc<Progress>,
    project_dir: Option<PathBuf>,
    overwrite: bool,
    plugin_roots: Option<Vec<paths::PluginRoot>>,
    copied: AtomicU64,
    direct: bool,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha1_file(p: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha1::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

async fn parse_chunk(bytes: Vec<u8>) -> Result<Chunk> {
    tokio::task::spawn_blocking(move || Chunk::from_vec(bytes))
        .await
        .map_err(|_| anyhow!("chunk parser panicked (corrupt data)"))?
        .ok_or_else(|| anyhow!("chunk could not be parsed"))
}

fn save_manifest(app_dir: &Path, dm: &DownloadManifest) {
    if let Ok(json) = serde_json::to_string(dm) {
        let _ = std::fs::write(app_dir.join("manifest.json"), json);
    }
    let _ = std::fs::write(app_dir.join("manifest"), dm.to_vec());
}

pub async fn execute(
    dms: &[DownloadManifest],
    plan: Plan,
    opts: &Options,
    progress: Arc<Progress>,
) -> Result<Summary> {
    let app_dir = opts.vault_dir.join(&plan.app_name);
    let temp = app_dir.join("temp");
    let names: Vec<String> = plan.files.iter().map(|f| f.name.clone()).collect();
    let plugin = match opts.plugin_mode {
        PluginMode::On => true,
        PluginMode::Off => false,
        PluginMode::Auto => paths::looks_like_plugin(&names),
    };
    let to_project_direct = opts.no_vault && opts.project_dir.is_some() && !plugin;
    let data = if to_project_direct {
        opts.project_dir.clone().unwrap()
    } else {
        app_dir.join("data")
    };
    let plugin_roots = if plugin && opts.project_dir.is_some() {
        Some(paths::plugin_roots(&names).map_err(|e| anyhow!(e))?)
    } else {
        None
    };
    std::fs::create_dir_all(&data)?;
    std::fs::create_dir_all(&temp)?;
    save_manifest(&app_dir, &dms[0]);

    progress.set_phase("verifying existing files");
    progress.total_files.store(plan.files.len() as u64, Ordering::Relaxed);
    progress.download_total.store(plan.download_size, Ordering::Relaxed);

    let client = reqwest::Client::builder()
        .user_agent("eam_fab/0.1")
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(300))
        .build()?;

    // Skip files that are already complete and hash-clean.
    let check: Vec<(usize, bool)> = stream::iter(plan.files.iter().enumerate())
        .map(|(i, f)| {
            let p = data.join(&f.rel);
            let (size, hash) = (f.size, f.hash.clone());
            async move {
                let ok = tokio::task::spawn_blocking(move || {
                    std::fs::metadata(&p).map(|m| m.len() == size).unwrap_or(false)
                        && sha1_file(&p).map(|h| h == hash).unwrap_or(false)
                })
                .await
                .unwrap_or(false);
                (i, ok)
            }
        })
        .buffer_unordered(FILE_PARALLEL)
        .collect()
        .await;
    let present: Vec<bool> = {
        let mut v = vec![false; plan.files.len()];
        for (i, ok) in check {
            v[i] = ok;
        }
        v
    };
    let skipped = present.iter().filter(|p| **p).count() as u64;
    progress.files_done.store(skipped, Ordering::Relaxed);

    let mut refs: HashMap<String, usize> = HashMap::new();
    for (f, done) in plan.files.iter().zip(&present) {
        if !*done {
            for p in &f.parts {
                *refs.entry(p.guid.clone()).or_default() += 1;
            }
        }
    }
    let total_size = plan.total_size;
    let pending: Vec<FileEntry> = plan
        .files
        .iter()
        .zip(&present)
        .filter(|(_, d)| !**d)
        .map(|(f, _)| f.clone())
        .collect();
    let all_files: Vec<FileEntry> = plan.files.clone();
    let ctx = Arc::new(Ctx {
        plan,
        client,
        net: Semaphore::new(NET_PARALLEL),
        temp: temp.clone(),
        data: data.clone(),
        cells: Mutex::new(HashMap::new()),
        refs: Mutex::new(refs),
        progress: progress.clone(),
        project_dir: opts.project_dir.clone(),
        overwrite: opts.overwrite,
        plugin_roots,
        copied: AtomicU64::new(0),
        direct: to_project_direct,
    });

    progress.set_phase("downloading");
    // Already-present files still go to the project when requested.
    if ctx.project_dir.is_some() && !to_project_direct {
        for (f, done) in all_files.iter().zip(&present) {
            if *done {
                copy_to_project(&ctx, f).await;
            }
        }
    }
    let results: Vec<Result<()>> = stream::iter(pending)
        .map(|f| {
            let ctx = ctx.clone();
            async move { process_file(&ctx, &f).await }
        })
        .buffer_unordered(FILE_PARALLEL)
        .collect()
        .await;
    let errors: Vec<String> = results
        .into_iter()
        .filter_map(|r| r.err().map(|e| format!("{e:#}")))
        .collect();
    if !errors.is_empty() {
        bail!(
            "{} file(s) failed; first: {}",
            errors.len(),
            errors.first().unwrap()
        );
    }
    let _ = std::fs::remove_dir_all(&temp);
    progress.set_phase("done");
    Ok(Summary {
        files: all_files.len() as u64,
        bytes: total_size,
        skipped_existing: skipped,
        project_files_copied: ctx.copied.load(Ordering::Relaxed),
        vault_path: (!to_project_direct).then(|| data.display().to_string()),
        project_path: opts
            .project_dir
            .as_ref()
            .map(|p| p.display().to_string()),
    })
}

async fn process_file(ctx: &Arc<Ctx>, f: &FileEntry) -> Result<()> {
    let mut last_err = None;
    for attempt in 0..3 {
        match assemble(ctx, f, attempt == 0).await {
            Ok(true) => {
                ctx.progress.files_done.fetch_add(1, Ordering::Relaxed);
                if ctx.project_dir.is_some() && !ctx.direct {
                    copy_to_project(ctx, f).await;
                }
                return Ok(());
            }
            Ok(false) => {
                last_err = Some(anyhow!("SHA1 mismatch for {}", f.name));
                for p in &f.parts {
                    drop_chunk(ctx, &p.guid);
                }
            }
            Err(e) => last_err = Some(e.context(format!("file {}", f.name))),
        }
    }
    Err(last_err.unwrap())
}

fn drop_chunk(ctx: &Ctx, guid: &str) {
    ctx.cells.lock().unwrap().remove(guid);
    let _ = std::fs::remove_file(ctx.temp.join(format!("{guid}.chunk")));
}

/// Returns Ok(true) when the file was written and its SHA1 matches the manifest.
async fn assemble(ctx: &Arc<Ctx>, f: &FileEntry, count_refs: bool) -> Result<bool> {
    let dest = ctx.data.join(&f.rel);
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let part_path = dest.with_file_name(format!(
        "{}.eamfab-part",
        dest.file_name().unwrap().to_string_lossy()
    ));
    let mut out = tokio::io::BufWriter::with_capacity(
        1 << 20,
        tokio::fs::File::create(&part_path)
            .await
            .with_context(|| format!("creating {}", part_path.display()))?,
    );
    let mut hasher = Sha1::new();
    let mut parts = stream::iter(f.parts.clone())
        .map(|p| {
            let ctx = ctx.clone();
            async move {
                let data = load_chunk(&ctx, &p.guid).await?;
                let end = p
                    .offset
                    .checked_add(p.size)
                    .ok_or_else(|| anyhow!("chunk range overflow"))?;
                if end as usize > data.data.len() {
                    bail!("chunk {} is smaller than the manifest range", p.guid);
                }
                Ok::<_, anyhow::Error>((p, data))
            }
        })
        .buffered(PREFETCH);
    while let Some(item) = parts.next().await {
        let (p, ch) = item?;
        let slice = &ch.data[p.offset as usize..(p.offset + p.size) as usize];
        hasher.update(slice);
        out.write_all(slice).await?;
        ctx.progress.written.fetch_add(p.size, Ordering::Relaxed);
        if count_refs {
            release_ref(ctx, &p.guid);
        }
    }
    drop(parts);
    out.flush().await?;
    drop(out);
    let ok = hex(&hasher.finalize()) == f.hash;
    if ok {
        let _ = tokio::fs::remove_file(&dest).await;
        tokio::fs::rename(&part_path, &dest).await?;
    } else {
        let _ = tokio::fs::remove_file(&part_path).await;
    }
    Ok(ok)
}

fn release_ref(ctx: &Ctx, guid: &str) {
    let mut refs = ctx.refs.lock().unwrap();
    if let Some(n) = refs.get_mut(guid) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            refs.remove(guid);
            drop(refs);
            drop_chunk(ctx, guid);
        }
    }
}

async fn load_chunk(ctx: &Arc<Ctx>, guid: &str) -> Result<Chunk> {
    let cell = ctx
        .cells
        .lock()
        .unwrap()
        .entry(guid.to_string())
        .or_default()
        .clone();
    cell.get_or_try_init(|| fetch_chunk(ctx, guid)).await?;
    let path = ctx.temp.join(format!("{guid}.chunk"));
    let bytes = tokio::fs::read(&path)
        .await
        .with_context(|| format!("reading cached chunk {guid}"))?;
    match parse_chunk(bytes).await {
        Ok(c) => Ok(c),
        Err(e) => {
            drop_chunk(ctx, guid);
            Err(e.context(format!("cached chunk {guid} is corrupt")))
        }
    }
}

async fn fetch_chunk(ctx: &Arc<Ctx>, guid: &str) -> Result<()> {
    let path = ctx.temp.join(format!("{guid}.chunk"));
    if let Ok(m) = tokio::fs::metadata(&path).await {
        if m.len() > 0 {
            ctx.progress.downloaded.fetch_add(m.len(), Ordering::Relaxed);
            return Ok(());
        }
    }
    let urls = ctx
        .plan
        .urls
        .get(guid)
        .ok_or_else(|| anyhow!("no url for chunk {guid}"))?;
    let mut last = String::new();
    for attempt in 0..CHUNK_RETRIES {
        let url = &urls[attempt % urls.len()];
        let permit = ctx.net.acquire().await?;
        let got: Result<Vec<u8>> = async {
            let r = ctx.client.get(url).send().await?.error_for_status()?;
            Ok(r.bytes().await?.to_vec())
        }
        .await;
        drop(permit);
        match got {
            Ok(bytes) => {
                let len = bytes.len() as u64;
                if let Err(e) = parse_chunk(bytes.clone()).await {
                    last = format!("{e:#}");
                } else {
                    let tmp = path.with_extension("chunk.tmp");
                    tokio::fs::write(&tmp, &bytes).await?;
                    tokio::fs::rename(&tmp, &path).await?;
                    ctx.progress.downloaded.fetch_add(len, Ordering::Relaxed);
                    return Ok(());
                }
            }
            Err(e) => last = format!("{e:#}"),
        }
        tokio::time::sleep(std::time::Duration::from_millis(400 * (1 << attempt.min(5)))).await;
    }
    bail!("chunk {guid} failed after {CHUNK_RETRIES} attempts: {last}")
}

/// Like the app's `copy_files`: plugin files go to `Plugins/<Name>/`, existing files are kept
/// unless `overwrite`, in which case the old file is renamed to `.bak`.
async fn copy_to_project(ctx: &Arc<Ctx>, f: &FileEntry) {
    let Some(project) = ctx.project_dir.clone() else {
        return;
    };
    let rel: PathBuf = match &ctx.plugin_roots {
        Some(roots) => match paths::map_plugin_path(roots, &f.name) {
            Some(m) => match paths::safe_rel_path(&m) {
                Ok(p) => p,
                Err(_) => return,
            },
            None => return,
        },
        None => f.rel.clone(),
    };
    let from = ctx.data.join(&f.rel);
    let (overwrite, ctx2) = (ctx.overwrite, ctx.clone());
    let done = tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        let tar = project.join(rel);
        if tar.exists() {
            if !overwrite {
                return Ok(false);
            }
            let mut bak = tar.clone().into_os_string();
            bak.push(".bak");
            std::fs::rename(&tar, PathBuf::from(bak))?;
        }
        if let Some(parent) = tar.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(from, tar)?;
        Ok(true)
    })
    .await;
    match done {
        Ok(Ok(true)) => {
            ctx2.copied.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Ok(false)) => {}
        Ok(Err(e)) => eprintln!("[eam_fab] copy to project failed for {}: {e}", f.name),
        Err(e) => eprintln!("[eam_fab] copy task failed for {}: {e}", f.name),
    }
}
