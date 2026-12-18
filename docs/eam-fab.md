# eam_fab

Headless (no GTK) companion to the Epic Asset Manager app. It lists the engine
versions of a Fab / vault item and downloads one version into the vault or a
project, using the same Epic login file as the app.

Build: `cargo build -p eam_fab --release` (binary `target/release/eam_fab`).
On Windows use the MSVC toolchain (`cargo +stable-x86_64-pc-windows-msvc ...`)
when the default toolchain is `-gnu` without MinGW installed.

JSON goes to stdout, human logs to stderr. Token contents are never printed.

## Environment

| Variable | Meaning |
| --- | --- |
| `EAM_AUTH_FILE` | Login file (schema 1, same as the app). Default `%LOCALAPPDATA%/epic_asset_manager/epic_auth.json` (`$XDG_CONFIG_HOME`/`~/.config` elsewhere). |
| `EAM_VAULT_DIR` | Default vault directory. Default `%USERPROFILE%/EpicVault`. |

Login: the stored tokens are loaded, refreshed through egs-api when needed, and
written back atomically (temp file + rename) in the same schema. Refreshing
rotates the refresh token, so the GTK app and `eam_fab` should share one file
(the default) rather than hold two copies.

## list-versions

```
eam_fab list-versions --query "City Sample" [--deep]
```

Merges Fab library items and legacy launcher catalog releases. Output:

```json
{"query": "City Sample", "items": [{
  "title": "City Sample", "sources": ["fab", "legacy"],
  "fab_asset_id": "...", "catalog_item_id": "...", "namespace": "...",
  "versions": [{"id": "CitySample_5.9", "sources": ["fab"],
    "engine_versions": ["5.9"], "platforms": ["Windows", "Mac"],
    "build_version": "5.9.0-..."}]}]}
```

`id` is what `download --id` takes (legacy appName or Fab artifactId). The
launcher asset list carries no titles, so legacy candidates are catalog ids
linked from matching Fab items, app names matching the query, and ids whose
title was cached by an earlier `--deep` scan (`eam_fab_titles.json` next to the
auth file). Legacy-only items whose app name and Fab title do not match the
query need one `--deep` run first (about 2000 catalog lookups, cached).

## download

```
eam_fab download --id CitySample_5.9 [--platform Windows] [--vault-dir DIR]
                 [--project <.uproject>] [--vault-only] [--no-vault] [--overwrite]
                 [--source auto|fab|legacy] [--plugin auto|on|off] [--dry-run]
                 [--zip-dir DIR]
```

- Files are assembled into `<vault>/<appName>/data/` (`manifest.json` and the
  binary `manifest` sit beside it). Chunks are fetched in parallel (16 in
  flight, 6 retries over the mirror list), cached in `<vault>/<appName>/temp/`
  and deleted as their last consumer finishes. Every file is SHA1-verified
  against the manifest (3 attempts). Existing files with the right size and
  SHA1 are skipped, so a re-run resumes.
- `--project`: copies like the app's `copy_files` into the project directory.
  Existing target files are kept unless `--overwrite` (old file becomes `.bak`).
  Plugins (a `.uplugin` at a plugin root, no `Content/`) go to `Plugins/<Name>/`;
  override detection with `--plugin on|off`. `--vault-only` ignores `--project`.
  `--no-vault` extracts straight into the project (non-plugins only).
- `--zip-dir DIR` (MCP: `zip_dir`): once the vault download has completed,
  pack `<vault>/<appName>/data` into `DIR/<appName>.zip` (paths relative to
  `data/`, `/` separators, stored without compression, zip64 for files over
  4 GiB). This is the format the `ue_asset_sanitizer` service takes: point DIR
  at its import inbox. The zip is written as `<appName>.zip.part` and renamed
  to `.zip` only when complete (the sanitizer ignores `.part` and waits for a
  `.zip` to stop changing, `crates/ue_asset_library/src/pipeline.rs`), so a
  partial archive is never claimed; a failed pack removes the `.part`. An
  existing `<appName>.zip` is replaced. Needs the vault copy, so it is refused
  together with `--no-vault`. The result JSON gains `zip_path`, `zip_files` and
  `zip_bytes` (null without `--zip-dir`); `--dry-run` reports the planned
  `zip_path`. A re-run after a failed pack resumes cheaply (vault files are
  skipped) and only repeats the zip step.
- `--zip-dir` is for loose asset packs only. A whole Epic project (e.g. CitySample)
  is not sanitized: omit `--zip-dir` and stage the vault `data/` folder directly.
- Names from the manifest are validated: absolute paths, `..`, `.`, `:` and NUL
  are refused.
- `--dry-run` resolves the manifest and prints file count and sizes, writing
  nothing:
  `{"ok":true,"dry_run":true,"id":...,"source":"fab","app_name":...,"files":N,"chunks":N,"total_download_size":B,"total_size":B,"vault_path":...,"project_path":null}`
- A real run prints a `{"event":"progress",...}` line every 2 s, then
  `{"ok":true,"event":"result","files":N,"bytes":B,"skipped_existing":N,"project_files_copied":N,"vault_path":...,"project_path":...}`.
- Errors: `{"ok":false,"error":"..."}` on stdout, exit code 1.

## mcp

`eam_fab mcp` is a stdio MCP server (JSON-RPC 2.0, newline-delimited, protocol
2024-11-05 and newer). Tools:

- `fab_list_versions {query: string, deep?: bool}` - same JSON as `list-versions`.
- `fab_download {id: string, platform?: string, vault_only?: bool, project?: string, vault_dir?: string, zip_dir?: string, dry_run?: bool}`
  - `dry_run` returns the dry-run JSON at once. Otherwise a background job
  starts and `{ok, job_id, state:"running"}` comes back.
- `fab_download_status {job_id: string}` - `state` is `running` (with progress
  counters), `done` (with the result JSON) or `failed` (with `error`).

Claude config example:

```json
{"mcpServers": {"eam_fab": {"command": "C:/tools/eam_fab.exe", "args": ["mcp"],
  "env": {"EAM_AUTH_FILE": "C:/Users/me/epic_auth.json", "EAM_VAULT_DIR": "D:/EpicVault"}}}}
```

## Running on a remote machine

1. Copy `eam_fab.exe` to the machine.
2. Copy the login file from a machine where the app is signed in to a private
   location there and point `EAM_AUTH_FILE` at it (or sign in with the app).
   Treat the file as a secret; do not put it in a repo or share. One file per
   machine: two machines refreshing the same copy invalidate each other.
3. Set `EAM_VAULT_DIR` to a disk with room, then run `eam_fab download ...` over
   ssh or register `eam_fab mcp` as an MCP server.
