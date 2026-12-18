//! High level operations shared by the CLI and the MCP server.

use crate::download::{self, Options, Plan, PluginMode, Progress};
use crate::{auth, catalog, pack};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct DownloadReq {
    pub id: String,
    pub platform: String,
    /// "auto" | "fab" | "legacy"
    pub source: String,
    pub vault_dir: Option<PathBuf>,
    /// `.uproject` file (or its directory).
    pub project: Option<PathBuf>,
    pub vault_only: bool,
    pub no_vault: bool,
    pub overwrite: bool,
    pub plugin_mode: PluginMode,
    pub dry_run: bool,
    /// After the vault download, pack `<vault>/<appName>/data` into `<zip_dir>/<appName>.zip`
    /// (the sanitizer inbox format; written as `.part`, renamed when complete).
    pub zip_dir: Option<PathBuf>,
}

impl DownloadReq {
    pub fn new(id: &str) -> Self {
        DownloadReq {
            id: id.to_string(),
            platform: "Windows".into(),
            source: "auto".into(),
            vault_dir: None,
            project: None,
            vault_only: false,
            no_vault: false,
            overwrite: false,
            plugin_mode: PluginMode::Auto,
            dry_run: false,
            zip_dir: None,
        }
    }
}

/// `EAM_VAULT_DIR`, else `<home>/EpicVault`.
pub fn default_vault() -> PathBuf {
    if let Some(p) = std::env::var_os("EAM_VAULT_DIR").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("EpicVault")
}

/// `.uproject` path (or project directory) -> project directory.
pub fn project_dir(p: &std::path::Path) -> Result<PathBuf> {
    if p.is_dir() {
        return Ok(p.to_path_buf());
    }
    if p.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("uproject"))
    {
        if !p.is_file() {
            bail!("project file not found: {}", p.display());
        }
        return Ok(p
            .parent()
            .map(|d| d.to_path_buf())
            .unwrap_or_else(|| PathBuf::from(".")));
    }
    bail!(
        "--project must be a .uproject file or a project directory: {}",
        p.display()
    )
}

pub async fn list_versions(query: &str, deep: bool) -> Result<Value> {
    let mut s = auth::connect().await?;
    let items = catalog::list_versions(&mut s, query, deep).await?;
    Ok(json!({ "query": query, "items": items }))
}

pub async fn run_download(req: &DownloadReq, progress: Arc<Progress>) -> Result<Value> {
    if req.zip_dir.is_some() && req.no_vault {
        bail!("zip_dir needs the vault copy; it cannot be combined with no_vault");
    }
    progress.set_phase("login");
    let mut s = auth::connect().await?;
    progress.set_phase("resolving");
    let src = catalog::resolve(&mut s, &req.id, &req.platform, &req.source).await?;
    eprintln!("[eam_fab] {} resolved from {}", req.id, src.name());
    let dms = download::fetch_manifests(&mut s, &src, &req.platform).await?;
    let plan = Plan::from_manifests(&dms, &req.id)?;
    let vault = req.vault_dir.clone().unwrap_or_else(default_vault);
    let proj = match (&req.project, req.vault_only) {
        (Some(p), false) => Some(project_dir(p)?),
        _ => None,
    };
    if req.dry_run {
        return Ok(json!({
            "ok": true,
            "dry_run": true,
            "id": req.id,
            "source": src.name(),
            "app_name": plan.app_name,
            "build_version": plan.build_version,
            "files": plan.files.len(),
            "chunks": plan.urls.len(),
            "total_download_size": plan.download_size,
            "total_size": plan.total_size,
            "vault_path": vault.join(&plan.app_name).join("data").display().to_string(),
            "project_path": proj.map(|p| p.display().to_string()),
            "zip_path": zip_path_preview(req.zip_dir.as_deref(), &plan.app_name)?,
        }));
    }
    // Fail on an unusable name before the (possibly huge) download, not after it.
    zip_path_preview(req.zip_dir.as_deref(), &plan.app_name)?;
    let opts = Options {
        vault_dir: vault.clone(),
        project_dir: proj,
        no_vault: req.no_vault,
        overwrite: req.overwrite,
        plugin_mode: req.plugin_mode,
    };
    let source = src.name();
    let app = plan.app_name.clone();
    let sum = download::execute(&dms, plan, &opts, progress.clone()).await?;
    let zip = match &req.zip_dir {
        Some(zd) => {
            progress.set_phase("zipping");
            let data = vault.join(&app).join("data");
            let (zd, app2) = (zd.clone(), app.clone());
            let p = tokio::task::spawn_blocking(move || pack::pack_dir(&data, &zd, &app2))
                .await
                .map_err(|e| anyhow::anyhow!("zip task failed: {e}"))??;
            eprintln!(
                "[eam_fab] packed {} files into {}",
                p.files,
                p.zip_path.display()
            );
            Some(p)
        }
        None => None,
    };
    Ok(json!({
        "ok": true,
        "event": "result",
        "id": req.id,
        "source": source,
        "app_name": app,
        "files": sum.files,
        "bytes": sum.bytes,
        "skipped_existing": sum.skipped_existing,
        "project_files_copied": sum.project_files_copied,
        "vault_path": sum.vault_path,
        "project_path": sum.project_path,
        "zip_path": zip.as_ref().map(|p| p.zip_path.display().to_string()),
        "zip_files": zip.as_ref().map(|p| p.files),
        "zip_bytes": zip.as_ref().map(|p| p.zip_bytes),
    }))
}

fn zip_path_preview(zip_dir: Option<&std::path::Path>, app: &str) -> Result<Option<String>> {
    match zip_dir {
        Some(d) => Ok(Some(pack::zip_target(d, app)?.display().to_string())),
        None => Ok(None),
    }
}
