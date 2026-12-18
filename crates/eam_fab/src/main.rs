//! `eam_fab` CLI: JSON on stdout, human logs on stderr.

use eam_fab::download::{PluginMode, Progress};
use eam_fab::{mcp, ops};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "eam_fab - headless Epic/Fab vault tool

USAGE:
  eam_fab list-versions --query <title substring> [--deep]
  eam_fab download --id <appName|artifactId> [--platform Windows] [--vault-dir DIR]
                   [--project <.uproject>] [--vault-only] [--no-vault] [--overwrite]
                   [--source auto|fab|legacy] [--plugin auto|on|off] [--dry-run]
                   [--zip-dir <dir>]   also pack the vault data into <dir>/<appName>.zip
  eam_fab mcp                      stdio MCP server (JSON-RPC 2.0)

ENV: EAM_AUTH_FILE (login file), EAM_VAULT_DIR (default vault, else <home>/EpicVault)";

fn take(args: &mut Vec<String>, flag: &str) -> Result<Option<String>, String> {
    if let Some(i) = args.iter().position(|a| a == flag) {
        if i + 1 >= args.len() {
            return Err(format!("{flag} needs a value"));
        }
        let v = args.remove(i + 1);
        args.remove(i);
        return Ok(Some(v));
    }
    Ok(None)
}

fn flag(args: &mut Vec<String>, name: &str) -> bool {
    match args.iter().position(|a| a == name) {
        Some(i) => {
            args.remove(i);
            true
        }
        None => false,
    }
}

fn parse_download(mut a: Vec<String>) -> Result<ops::DownloadReq, String> {
    let id = take(&mut a, "--id")?.ok_or("--id is required")?;
    let mut r = ops::DownloadReq::new(&id);
    if let Some(v) = take(&mut a, "--platform")? {
        r.platform = v;
    }
    if let Some(v) = take(&mut a, "--source")? {
        if !["auto", "fab", "legacy"].contains(&v.as_str()) {
            return Err("--source must be auto, fab or legacy".into());
        }
        r.source = v;
    }
    r.vault_dir = take(&mut a, "--vault-dir")?.map(PathBuf::from);
    r.project = take(&mut a, "--project")?.map(PathBuf::from);
    if let Some(v) = take(&mut a, "--plugin")? {
        r.plugin_mode = match v.as_str() {
            "auto" => PluginMode::Auto,
            "on" => PluginMode::On,
            "off" => PluginMode::Off,
            _ => return Err("--plugin must be auto, on or off".into()),
        };
    }
    r.zip_dir = take(&mut a, "--zip-dir")?.map(PathBuf::from);
    r.vault_only = flag(&mut a, "--vault-only");
    r.no_vault = flag(&mut a, "--no-vault");
    r.overwrite = flag(&mut a, "--overwrite");
    r.dry_run = flag(&mut a, "--dry-run");
    if let Some(x) = a.first() {
        return Err(format!("unexpected argument: {x}"));
    }
    Ok(r)
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let cmd = args.remove(0);
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("eam_fab: cannot start runtime: {e}");
            return ExitCode::from(1);
        }
    };
    let fail = |msg: String| {
        eprintln!("eam_fab: {msg}");
        println!("{}", serde_json::json!({"ok": false, "error": msg}));
        ExitCode::from(1)
    };
    match cmd.as_str() {
        "list-versions" => {
            let q = match take(&mut args, "--query") {
                Ok(Some(q)) => q,
                Ok(None) => return fail("--query is required".into()),
                Err(e) => return fail(e),
            };
            let deep = flag(&mut args, "--deep");
            if let Some(x) = args.first() {
                return fail(format!("unexpected argument: {x}"));
            }
            match rt.block_on(ops::list_versions(&q, deep)) {
                Ok(v) => {
                    println!("{}", serde_json::to_string_pretty(&v).unwrap());
                    ExitCode::SUCCESS
                }
                Err(e) => fail(format!("{e:#}")),
            }
        }
        "download" => {
            let req = match parse_download(args) {
                Ok(r) => r,
                Err(e) => return fail(e),
            };
            let progress = Arc::new(Progress::default());
            let p2 = progress.clone();
            let dry = req.dry_run;
            let reporter = rt.spawn(async move {
                if dry {
                    return;
                }
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    println!("{}", p2.snapshot());
                }
            });
            let res = rt.block_on(ops::run_download(&req, progress));
            reporter.abort();
            match res {
                Ok(v) => {
                    println!("{v}");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(format!("{e:#}")),
            }
        }
        "mcp" => match mcp::serve_stdio(rt) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("eam_fab mcp: {e}");
                ExitCode::from(1)
            }
        },
        _ => fail(format!("unknown command '{cmd}'\n\n{USAGE}")),
    }
}
