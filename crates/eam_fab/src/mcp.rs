//! Stdio MCP server (JSON-RPC 2.0, newline-delimited), same framing as
//! `crates/ue_asset_catalog/src/mcp.rs`.
//!
//! Tools: `fab_list_versions`, `fab_download` (background job), `fab_download_status`.

use crate::download::{PluginMode, Progress};
use crate::ops::{self, DownloadReq};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

struct Job {
    id: String,
    progress: Arc<Progress>,
    result: Mutex<Option<Result<Value, String>>>,
}

pub struct Server {
    handle: tokio::runtime::Handle,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    next: AtomicU64,
}

fn tools() -> Value {
    json!([
        {
            "name": "fab_list_versions",
            "description": "List the engine versions of a Fab / Epic vault item. Merges Fab library items and legacy launcher catalog releases. Per version: id (appName / artifactId to pass to fab_download), engine_versions, platforms, build_version.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Case-insensitive title substring, e.g. \"City Sample\""},
                    "deep": {"type": "boolean", "description": "Scan the whole launcher catalog for legacy-only items (slow, cached)"}
                },
                "required": ["query"]
            }
        },
        {
            "name": "fab_download",
            "description": "Download one version into the vault (<vault>/<appName>/data) and optionally copy it into a project. Runs as a background job: returns {job_id}; poll fab_download_status. With dry_run it resolves the manifest and returns file count and sizes immediately without writing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Version id (appName or Fab artifactId), e.g. CitySample_5.9"},
                    "platform": {"type": "string", "description": "Default Windows"},
                    "vault_only": {"type": "boolean", "description": "Do not copy into a project even if project is set"},
                    "project": {"type": "string", "description": "Path to a .uproject (or its directory)"},
                    "vault_dir": {"type": "string", "description": "Override the vault directory (default EAM_VAULT_DIR or <home>/EpicVault)"},
                    "zip_dir": {"type": "string", "description": "After the vault download, pack <vault>/<appName>/data into <zip_dir>/<appName>.zip (written as .part, renamed when complete). Point it at the sanitizer import inbox so ue_asset_sanitizer picks the item up."},
                    "dry_run": {"type": "boolean"}
                },
                "required": ["id"]
            }
        },
        {
            "name": "fab_download_status",
            "description": "Progress or final result of a fab_download job.",
            "inputSchema": {
                "type": "object",
                "properties": {"job_id": {"type": "string"}},
                "required": ["job_id"]
            }
        }
    ])
}

fn ok_reply(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn err_reply(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn tool_text(v: &Value, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": serde_json::to_string_pretty(v).unwrap_or_default()}],
        "isError": is_error
    })
}

fn tool_err(msg: &str) -> Value {
    tool_text(&json!({"ok": false, "error": msg}), true)
}

impl Server {
    pub fn new(handle: tokio::runtime::Handle) -> Self {
        Server {
            handle,
            jobs: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        }
    }

    /// One incoming line. `None` means no reply (notification).
    pub fn handle_line(&self, line: &str) -> Option<Value> {
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(err_reply(&Value::Null, -32700, &format!("parse error: {e}"))),
        };
        let Some(id) = v.get("id").cloned() else {
            return None; // notification
        };
        let Some(method) = v.get("method").and_then(Value::as_str) else {
            return Some(err_reply(&id, -32600, "missing method"));
        };
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => {
                let want = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let proto = PROTOCOLS.iter().find(|p| **p == want).unwrap_or(&PROTOCOLS[0]);
                ok_reply(
                    &id,
                    json!({
                        "protocolVersion": proto,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "eam_fab", "version": env!("CARGO_PKG_VERSION")}
                    }),
                )
            }
            "ping" => ok_reply(&id, json!({})),
            "tools/list" => ok_reply(&id, json!({"tools": tools()})),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match self.call_tool(name, &args) {
                    Some(r) => ok_reply(&id, r),
                    None => err_reply(&id, -32602, &format!("unknown tool: {name}")),
                }
            }
            other => err_reply(&id, -32601, &format!("method not found: {other}")),
        })
    }

    fn call_tool(&self, name: &str, args: &Value) -> Option<Value> {
        Some(match name {
            "fab_list_versions" => {
                let Some(q) = args.get("query").and_then(Value::as_str) else {
                    return Some(tool_err("query is required"));
                };
                let deep = args.get("deep").and_then(Value::as_bool).unwrap_or(false);
                match self.handle.block_on(ops::list_versions(q, deep)) {
                    Ok(v) => tool_text(&v, false),
                    Err(e) => tool_err(&format!("{e:#}")),
                }
            }
            "fab_download" => self.start_download(args),
            "fab_download_status" => {
                let Some(jid) = args.get("job_id").and_then(Value::as_str) else {
                    return Some(tool_err("job_id is required"));
                };
                let job = self.jobs.lock().unwrap().get(jid).cloned();
                match job {
                    None => tool_err(&format!("unknown job_id: {jid}")),
                    Some(j) => {
                        let res = j.result.lock().unwrap().clone();
                        match res {
                            None => {
                                let mut p = j.progress.snapshot();
                                p["job_id"] = json!(j.id);
                                p["state"] = json!("running");
                                tool_text(&p, false)
                            }
                            Some(Ok(mut v)) => {
                                v["job_id"] = json!(j.id);
                                v["state"] = json!("done");
                                tool_text(&v, false)
                            }
                            Some(Err(e)) => tool_text(
                                &json!({"ok": false, "job_id": j.id, "state": "failed", "error": e}),
                                true,
                            ),
                        }
                    }
                }
            }
            _ => return None,
        })
    }

    fn start_download(&self, args: &Value) -> Value {
        let Some(id) = args.get("id").and_then(Value::as_str) else {
            return tool_err("id is required");
        };
        let mut req = DownloadReq::new(id);
        if let Some(p) = args.get("platform").and_then(Value::as_str) {
            req.platform = p.to_string();
        }
        req.vault_only = args.get("vault_only").and_then(Value::as_bool).unwrap_or(false);
        req.dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        req.project = args.get("project").and_then(Value::as_str).map(PathBuf::from);
        req.vault_dir = args.get("vault_dir").and_then(Value::as_str).map(PathBuf::from);
        req.zip_dir = args.get("zip_dir").and_then(Value::as_str).map(PathBuf::from);
        req.plugin_mode = PluginMode::Auto;
        if req.dry_run {
            let p = Arc::new(Progress::default());
            return match self.handle.block_on(ops::run_download(&req, p)) {
                Ok(v) => tool_text(&v, false),
                Err(e) => tool_err(&format!("{e:#}")),
            };
        }
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let job = Arc::new(Job {
            id: format!("job-{n}"),
            progress: Arc::new(Progress::default()),
            result: Mutex::new(None),
        });
        self.jobs.lock().unwrap().insert(job.id.clone(), job.clone());
        let j2 = job.clone();
        // The egs-api futures are not provably `Send` (higher-ranked lifetime), so the job is
        // driven by `block_on` on its own OS thread instead of `Handle::spawn`.
        let handle = self.handle.clone();
        std::thread::spawn(move || {
            let r = handle
                .block_on(ops::run_download(&req, j2.progress.clone()))
                .map_err(|e| format!("{e:#}"));
            *j2.result.lock().unwrap() = Some(r);
        });
        tool_text(&json!({"ok": true, "job_id": job.id, "state": "running"}), false)
    }
}

/// Serve MCP on stdin/stdout until EOF. `rt` outlives the loop so jobs keep running.
pub fn serve_stdio(rt: tokio::runtime::Runtime) -> io::Result<()> {
    let server = Server::new(rt.handle().clone());
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(reply) = server.handle_line(line) {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> (tokio::runtime::Runtime, Server) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let s = Server::new(rt.handle().clone());
        (rt, s)
    }

    #[test]
    fn initialize_echoes_known_protocol() {
        let (_rt, s) = server();
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#)
            .unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(r["result"]["serverInfo"]["name"], "eam_fab");
    }

    #[test]
    fn tools_list_has_three_tools() {
        let (_rt, s) = server();
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .unwrap();
        let names: Vec<&str> = r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["fab_list_versions", "fab_download", "fab_download_status"]);
    }

    #[test]
    fn errors_and_notifications() {
        let (_rt, s) = server();
        assert!(s
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
        let r = s.handle_line("not json").unwrap();
        assert_eq!(r["error"]["code"], -32700);
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#)
            .unwrap();
        assert_eq!(r["error"]["code"], -32601);
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"x"}}"#)
            .unwrap();
        assert_eq!(r["error"]["code"], -32602);
    }

    #[test]
    fn status_unknown_job_is_tool_error() {
        let (_rt, s) = server();
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"fab_download_status","arguments":{"job_id":"zzz"}}}"#)
            .unwrap();
        assert_eq!(r["result"]["isError"], true);
    }
}
