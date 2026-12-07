//! Loopback-only host for the embedded React worktree viewer.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsString,
    fs,
    io::{Cursor, Read, Write},
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::Args;
use graft::repo::{RepoPathContentState, RepoTrackedPathKind, Repository};
use graft_sdk::{
    CommitChangedPathsOptions, ContinueMergeOptions, InventoryKind, InventoryOptions,
    ListMergeConflictsOptions, ListMergePathsOptions, MergePathFilter, MergePathResult,
    MergeStatus, MergeVersion, ReadMergeVersionOptions, ReadPathContentOptions, RepositorySession,
    ResolveMergeCellOptions, ResolveMergeRowOptions, SetMergePathResultOptions,
    SqliteDiffPathsOptions, SqliteDiffResponse, WriteAndStageTextResultOptions,
};
use graft_sqlite::repo_service::{RepositoryCommand, RepositoryCommandService};
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const MAX_TEXT: u64 = 2 * 1024 * 1024;
const MAX_REQUEST: u64 = MAX_TEXT * 6 + 4096;
const PAGE_SIZE: usize = 100;
const MAX_TREE_PATHS: usize = 20_000;
const CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; media-src 'self'; frame-src 'self'; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

mod loading;
mod preview;

struct EmbeddedAsset {
    path: &'static str,
    content_type: &'static str,
    bytes: &'static [u8],
}

include!("../../../web-ui/generated/assets.rs");

fn embedded_asset(path: &str) -> Option<&'static EmbeddedAsset> {
    ASSETS.iter().find(|asset| asset.path == path)
}

fn asset_cache_control(path: &str) -> &'static str {
    if path.starts_with("/assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    }
}

#[derive(Args)]
pub struct UiArgs {
    /// Folder inside an existing Graft repository.
    #[arg(default_value = ".")]
    path: PathBuf,
    /// Loopback port; by default the OS chooses an available port.
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Print the URL without launching the system browser.
    #[arg(long)]
    no_open: bool,
}

pub fn arguments() -> Vec<OsString> {
    directory_arguments(std::env::args_os().collect())
}

fn directory_arguments(mut args: Vec<OsString>) -> Vec<OsString> {
    // Only an existing folder is a shorthand. Normal subcommands and flags
    // retain clap's existing behavior, including errors for unknown commands.
    if args.get(1).is_some_and(|arg| Path::new(arg).is_dir()) {
        let cmds =
            <crate::Command as clap::Subcommand>::augment_subcommands(clap::Command::new("graft"));
        if args[1]
            .to_str()
            .is_none_or(|name| cmds.find_subcommand(name).is_none())
        {
            args.insert(1, OsString::from("ui"));
        }
    }
    args
}

pub fn run(args: UiArgs) -> Result<()> {
    let loading = loading::StartupLoading::start();
    let viewer = Viewer::open(&args.path)?;
    let server = Server::http(("127.0.0.1", args.port))
        .map_err(|e| anyhow::anyhow!("cannot start local viewer: {e}"))?;
    let port = server
        .server_addr()
        .to_ip()
        .context("missing listener address")?
        .port();
    let origin = format!("http://127.0.0.1:{port}");
    let mut secret = [0_u8; 32];
    getrandom::fill(&mut secret).map_err(|e| anyhow::anyhow!("cannot create session: {e}"))?;
    let token: String = secret.iter().map(|b| format!("{b:02x}")).collect();
    let url = format!("{origin}/#token={token}");
    drop(loading);
    println!(
        "Graft · {}\n{url}\nPress Ctrl+C to stop.",
        viewer.root.display()
    );
    if !args.no_open
        && let Err(e) = open_browser(&url)
    {
        eprintln!("Could not open browser: {e}. Open the URL above.");
    }
    for request in server.incoming_requests() {
        handle_request(request, &viewer, &origin, &token);
    }
    Ok(())
}

fn open_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let status = Command::new("open").arg(url).status()?;
    #[cfg(target_os = "windows")]
    let status = Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .status()?;
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let status = Command::new("xdg-open").arg(url).status()?;
    if !status.success() {
        bail!("browser launcher exited with {status}");
    }
    Ok(())
}

fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

fn authorized(
    host: Option<&str>,
    origin: Option<&str>,
    auth: Option<&str>,
    expected: &str,
    token: &str,
) -> bool {
    host == expected.strip_prefix("http://")
        && origin.is_none_or(|v| v == expected)
        && auth.is_some_and(|v| v.strip_prefix("Bearer ") == Some(token))
}

fn handle_request(mut request: Request, viewer: &Viewer, origin: &str, token: &str) {
    let path = request.url().split('?').next().unwrap_or("").to_string();
    let is_auth = |req: &Request, auth: Option<&str>| {
        authorized(
            header(req, "Host"),
            header(req, "Origin"),
            auth,
            origin,
            token,
        )
    };
    if header(&request, "Host") != origin.strip_prefix("http://") {
        return respond(
            request,
            403,
            "application/json",
            br#"{"error":"Invalid host"}"#.to_vec(),
        );
    }
    if !path.starts_with("/api/") {
        return serve_asset(request, &path);
    }
    if let Some(encoded) = path.strip_prefix("/api/preview/") {
        let auth = request
            .url()
            .split_once("?token=")
            .map(|(_, v)| format!("Bearer {v}"));
        if request.method() != &Method::Get || !is_auth(&request, auth.as_deref()) {
            respond(
                request,
                403,
                "text/plain",
                b"Preview not authorized".to_vec(),
            );
        } else {
            preview::serve(request, viewer, encoded);
        }
        return;
    }
    if !is_auth(&request, header(&request, "Authorization")) {
        return respond(
            request,
            403,
            "application/json",
            br#"{"error":"This local session is not authorized. Open the URL printed by graft."}"#
                .to_vec(),
        );
    }
    if request.method() != &Method::Post {
        return respond(
            request,
            405,
            "application/json",
            br#"{"error":"POST required"}"#.to_vec(),
        );
    }
    let (status, value) = match read_input(&mut request).and_then(|i| viewer.dispatch(&path, i)) {
        Ok(value) => (200, value),
        Err(error) => (
            if error.downcast_ref::<SaveConflict>().is_some() {
                409
            } else {
                400
            },
            json!({"error": format!("{error:#}")}),
        ),
    };
    respond(
        request,
        status,
        "application/json",
        serde_json::to_vec(&value).expect("JSON serializes"),
    );
}

fn read_input(request: &mut Request) -> Result<Input> {
    if request
        .body_length()
        .is_some_and(|n| n as u64 > MAX_REQUEST)
    {
        bail!("request too large");
    }
    let mut body = Vec::new();
    request
        .as_reader()
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut body)?;
    if body.len() as u64 > MAX_REQUEST {
        bail!("request too large");
    }
    serde_json::from_slice(&body).context("invalid request")
}

fn serve_asset(request: Request, path: &str) {
    if request.method() != &Method::Get {
        return respond(request, 405, "text/plain", b"Method not allowed".to_vec());
    }
    let Some(asset) = embedded_asset(path) else {
        return respond(request, 404, "text/plain", b"Not found".to_vec());
    };
    let resp = Response::new(
        StatusCode(200),
        Vec::new(),
        Cursor::new(asset.bytes),
        Some(asset.bytes.len()),
        None,
    );
    send_response(request, asset.content_type, asset_cache_control(path), resp);
}

fn respond(request: Request, status: u16, mime: &str, data: Vec<u8>) {
    send_response(
        request,
        mime,
        "no-store",
        Response::from_data(data).with_status_code(StatusCode(status)),
    );
}

fn send_response<R: Read>(request: Request, mime: &str, cache: &str, mut response: Response<R>) {
    for (k, v) in [
        ("Content-Type", mime),
        ("Cache-Control", cache),
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "no-referrer"),
        ("Content-Security-Policy", CSP),
    ] {
        response.add_header(Header::from_bytes(k, v).expect("static HTTP header"));
    }
    let _ = request.respond(response);
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    identity: Option<Value>,
    column: Option<String>,
    filter: Option<String>,
    view: Option<String>,
    path: Option<String>,
    revision: Option<String>,
    previous_path: Option<String>,
    table: Option<String>,
    after: Option<String>,
    offset: Option<usize>,
    content: Option<String>,
    expected: Option<String>,
    name: Option<String>,
    action: Option<String>,
    state_token: Option<String>,
}

impl Input {
    fn path(&self) -> Result<&str> {
        self.path.as_deref().context("path required")
    }
    fn token(&self) -> Result<&str> {
        self.state_token.as_deref().context("merge state required")
    }
}

fn to_json(value: impl Serialize) -> Result<Value> {
    Ok(serde_json::to_value(value)?)
}

fn parse_merge_side(action: Option<&str>, err: &'static str) -> Result<MergePathResult> {
    match action {
        Some("ours") => Ok(MergePathResult::Ours),
        Some("theirs") => Ok(MergePathResult::Theirs),
        _ => bail!("{err}"),
    }
}

fn check_text_content(content: &str) -> Result<()> {
    if content.len() as u64 > MAX_TEXT || content.contains('\0') {
        bail!("invalid text content");
    }
    Ok(())
}

fn open_readonly_sqlite(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_millis(500))?;
    Ok(conn)
}

fn list_user_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    Ok(stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

struct Viewer {
    root: PathBuf,
    session: RepositorySession,
    historical_summaries: RefCell<VecDeque<(String, Value)>>,
}

impl Viewer {
    fn open(path: &Path) -> Result<Self> {
        let repo = Repository::discover(path)
            .context("open a folder inside an existing Graft repository")?;
        let root = repo.worktree().canonicalize()?;
        let session = RepositorySession::new(&root);
        session.open()?;
        Ok(Self {
            root,
            session,
            historical_summaries: RefCell::new(VecDeque::new()),
        })
    }

    fn commit_info(&self, revision: &str) -> Result<(String, Option<String>)> {
        let page = self
            .session
            .commit_changed_paths(&CommitChangedPathsOptions {
                revision: revision.to_string(),
                limit: 1,
                after: None,
            })?;
        Ok((page.revision, page.parent))
    }

    fn dispatch(&self, endpoint: &str, input: Input) -> Result<Value> {
        match endpoint {
            "/api/snapshot" => self.snapshot(),
            "/api/history" => self.history(&input),
            "/api/commit" => to_json(self.session.commit_changed_paths(
                &CommitChangedPathsOptions {
                    revision: input.revision.context("revision required")?,
                    limit: 100,
                    after: input.after,
                },
            )?),
            "/api/file" => self.file(&input),
            "/api/sqlite-diff" => self.sqlite_diff(&input),
            "/api/database" => self.database(&input),
            "/api/database-cell" => self.database_cell(&input),
            "/api/database-tables" => self.database_tables(&input),
            "/api/save" => self.save(&input),
            "/api/branches" => self.branch_command(&input),
            "/api/merge" => self.merge_paths(&input),
            "/api/conflict" => self.conflict(&input),
            "/api/resolve-row" | "/api/resolve-cell" => {
                let path = input.path.context("path required")?;
                self.safe_path(&path)?;
                let table = input.table.context("table required")?;
                let identity = input.identity.context("row identity required")?;
                let expected_state_token = input.state_token.context("merge state required")?;
                let result =
                    parse_merge_side(input.action.as_deref(), "select current or incoming")?;
                if endpoint == "/api/resolve-cell" {
                    let column = input.column.context("column required")?;
                    to_json(self.session.resolve_merge_cell(&ResolveMergeCellOptions {
                        path: path.into(),
                        table,
                        identity,
                        column,
                        result,
                        expected_state_token,
                    })?)
                } else {
                    to_json(self.session.resolve_merge_row(&ResolveMergeRowOptions {
                        path: path.into(),
                        table,
                        identity,
                        result,
                        expected_state_token,
                    })?)
                }
            }
            "/api/resolve" => {
                let path = input.path.context("path required")?;
                self.safe_path(&path)?;
                if input.action.as_deref() == Some("edited") {
                    let content = input.content.context("resolved content required")?;
                    check_text_content(&content)?;
                    if content.lines().any(|l| l.starts_with("<<<<<<< "))
                        && content.lines().any(|l| l.starts_with(">>>>>>> "))
                    {
                        bail!("resolve all text conflict blocks before saving");
                    }
                    if self.current_content(&path)?["etag"].as_str() != input.expected.as_deref() {
                        bail!(
                            "The merge result changed outside the viewer. Reopen this conflict before saving."
                        );
                    }
                    let expected_state_token = input.state_token.context("merge state required")?;
                    return to_json(self.session.write_and_stage_text_result(
                        &WriteAndStageTextResultOptions {
                            path: path.into(),
                            content,
                            expected_state_token,
                        },
                    )?);
                }
                let result = parse_merge_side(input.action.as_deref(), "choose ours or theirs")?;
                let expected_state_token = input.state_token.context("merge state required")?;
                to_json(
                    self.session
                        .set_merge_path_result(&SetMergePathResultOptions {
                            path: path.into(),
                            result,
                            expected_state_token,
                        })?,
                )
            }
            "/api/merge-continue" => to_json(
                self.session.continue_merge(&ContinueMergeOptions {
                    message: input
                        .content
                        .filter(|m| !m.trim().is_empty())
                        .context("commit message required")?,
                    expected_state_token: input.state_token.context("merge state required")?,
                })?,
            ),
            _ => bail!("unknown endpoint"),
        }
    }

    fn history(&self, input: &Input) -> Result<Value> {
        let filter = input.filter.as_deref().unwrap_or("").trim().to_lowercase();
        if filter.is_empty() {
            return to_json(self.session.history_summaries(40, input.after.as_deref())?);
        }
        if filter.len() > 1024 {
            bail!("filter too long");
        }
        let (mut cursor, mut matches) = (input.after.clone(), Vec::new());
        loop {
            let page = self.session.history_summaries(100, cursor.as_deref())?;
            let count = page.commits.len();
            for (index, commit) in page.commits.into_iter().enumerate() {
                if !commit.message.to_lowercase().contains(&filter)
                    && !commit.id.to_lowercase().contains(&filter)
                {
                    continue;
                }
                let id = commit.id.clone();
                matches.push(commit);
                if matches.len() == 40 {
                    return Ok(
                        json!({"commits": matches, "has_more": index + 1 < count || page.has_more, "next_cursor": id}),
                    );
                }
            }
            if !page.has_more {
                return Ok(json!({"commits": matches, "has_more": false, "next_cursor": null}));
            }
            let next = page.next_cursor.context("missing history cursor")?;
            if cursor.as_ref() == Some(&next) {
                bail!("history cursor did not advance");
            }
            cursor = Some(next);
        }
    }

    fn branch_command(&self, input: &Input) -> Result<Value> {
        let command = match input.action.as_deref() {
            None | Some("list") => RepositoryCommand::branch_list(false, false),
            Some(action @ ("create" | "switch")) => {
                let name = input.name.as_deref().context("branch name required")?;
                if name.is_empty() || name.starts_with('-') || name.chars().any(char::is_whitespace)
                {
                    bail!("invalid branch name");
                }
                if action == "create" {
                    RepositoryCommand::branch_create(name.to_string(), None)
                } else {
                    RepositoryCommand::switch_branch(name.to_string(), false)
                }
            }
            _ => bail!("unknown branch action"),
        };
        // Branch commands use the canonical service. Release the resident runtime
        // before opening it, then restore the viewer even if the command fails.
        self.session.close()?;
        let result = (|| -> Result<Value> {
            let mut svc = RepositoryCommandService::open(self.session.target())?;
            Ok(serde_json::from_str(
                &svc.execute(command)?.context("missing branch response")?,
            )?)
        })();
        self.session.open()?;
        result
    }

    fn merge_paths(&self, input: &Input) -> Result<Value> {
        let status = self.session.get_merge_status()?;
        if let MergeStatus::Merging { ref state_token, .. } = status {
            let page = self.session.list_merge_paths(&ListMergePathsOptions {
                filter: MergePathFilter::All,
                limit: 100,
                after: input.after.clone(),
                expected_state_token: state_token.clone(),
            })?;
            Ok(json!({ "status": status, "paths": page.items, "next_cursor": page.next_cursor }))
        } else {
            Ok(json!({ "status": status, "paths": [] }))
        }
    }

    fn conflict(&self, input: &Input) -> Result<Value> {
        let path = input.path()?;
        let full_path = self.safe_path(path)?;
        let token = input.token()?;
        let mut after = None;
        let sqlite = loop {
            let page = self.session.list_merge_paths(&ListMergePathsOptions {
                filter: MergePathFilter::All,
                limit: 100,
                after,
                expected_state_token: token.into(),
            })?;
            if let Some(item) = page.items.iter().find(|item| item.path == path) {
                break item.kind == RepoTrackedPathKind::SqliteDatabase;
            }
            after = page.next_cursor;
            if after.is_none() {
                bail!("path is not part of the active merge");
            }
        };
        let read = |version| -> Result<Value> {
            if sqlite {
                return Ok(json!({"content": {"state": "sqlite"}}));
            }
            to_json(self.session.read_merge_version(&ReadMergeVersionOptions {
                path: path.into(),
                version,
                max_bytes: MAX_TEXT,
                expected_state_token: token.into(),
            })?)
        };
        let conflicts = self
            .session
            .list_merge_conflicts(&ListMergeConflictsOptions {
                path: path.into(),
                limit: 100,
                after: input.after.clone(),
                expected_state_token: token.into(),
            })?;
        let mut tables = Vec::new();
        if sqlite {
            let conn = open_readonly_sqlite(&full_path)?;
            let tx = conn.unchecked_transaction()?;
            let names: BTreeSet<_> = conflicts
                .items
                .iter()
                .filter_map(|i| i["table"].as_str())
                .collect();
            for name in names {
                let quoted = name.replace('"', "\"\"");
                // Structural conflicts may reference a table absent from the current schema.
                let Ok(stmt) = tx.prepare(&format!("SELECT * FROM \"{quoted}\" LIMIT 0")) else {
                    continue;
                };
                let columns: Vec<_> = stmt
                    .column_names()
                    .into_iter()
                    .map(str::to_string)
                    .collect();
                let alias: Option<String> = tx.query_row(
                    "SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM pragma_index_list(?1) WHERE origin = 'pk') \
                     AND (SELECT COUNT(*) FROM pragma_table_info(?1) WHERE pk > 0) = 1 \
                     THEN (SELECT name FROM pragma_table_info(?1) WHERE pk > 0 AND lower(type) = 'integer') END",
                    [name],
                    |r| r.get(0),
                )?;
                tables.push(json!({"name": name, "columns": columns, "rowid_alias": alias}));
            }
        }
        let result_etag = if sqlite {
            None
        } else {
            self.current_content(path)?["etag"]
                .as_str()
                .map(str::to_string)
        };
        Ok(json!({
            "base": read(MergeVersion::Base)?, "ours": read(MergeVersion::Ours)?,
            "theirs": read(MergeVersion::Theirs)?, "result": read(MergeVersion::Result)?,
            "result_etag": result_etag, "tables": tables,
            "conflicts": conflicts.items, "next_cursor": conflicts.next_cursor,
        }))
    }

    fn snapshot(&self) -> Result<Value> {
        let status = self.session.status()?;
        let (mut paths, mut truncated) = (BTreeSet::new(), false);
        'inventory: for kind in [InventoryKind::Tracked, InventoryKind::Untracked] {
            let mut after = None;
            loop {
                let page =
                    self.session
                        .inventory(&InventoryOptions { kind, limit: 1000, after })?;
                for item in page.items {
                    if self.safe_path(&item.path).is_ok_and(|p| p.is_file()) {
                        if paths.len() >= MAX_TREE_PATHS {
                            truncated = true;
                            break 'inventory;
                        }
                        paths.insert(item.path);
                    }
                }
                if !page.has_more {
                    break;
                }
                after = page.next_cursor;
            }
        }
        let databases: Vec<_> = paths
            .iter()
            .filter(|p| {
                let ext = Path::new(p)
                    .extension()
                    .and_then(|v| v.to_str())
                    .unwrap_or_default();
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "eidos" | "sqlite" | "sqlite3" | "db" | "db3"
                ) && self.safe_path(p).is_ok_and(|p| has_sqlite_header(&p))
            })
            .collect();
        Ok(json!({
            "root": self.root.file_name().unwrap_or_default().to_string_lossy(),
            "databases": databases, "paths": paths, "status": status, "truncated": truncated,
            "merge": self.session.get_merge_status()?,
        }))
    }

    fn safe_path(&self, path: &str) -> Result<PathBuf> {
        if path.is_empty() {
            bail!("path required");
        }
        graft::repo::validate_repo_path_identity(path)?;
        if Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
            || path.split('/').any(|p| p.eq_ignore_ascii_case(".graft"))
        {
            bail!("invalid worktree path");
        }
        let candidate = self.root.join(path);
        // Validate the closest existing ancestor too, including dangling links.
        let mut ancestor = candidate.as_path();
        loop {
            match fs::symlink_metadata(ancestor) {
                Ok(_) => {
                    let resolved = ancestor.canonicalize()?;
                    if !resolved.starts_with(&self.root)
                        || resolved.strip_prefix(&self.root)?.components().any(|p| {
                            p.as_os_str()
                                .to_str()
                                .is_some_and(|s| s.eq_ignore_ascii_case(".graft"))
                        })
                    {
                        bail!("path escapes the worktree");
                    }
                    return Ok(candidate);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    ancestor = ancestor.parent().context("invalid path")?;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn current_content(&self, path: &str) -> Result<Value> {
        let path = self.safe_path(path)?;
        let metadata = match fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json!({"state": "absent"}));
            }
            Err(e) => return Err(e.into()),
        };
        if !metadata.is_file() {
            bail!("not a regular file");
        }
        let mut file = fs::File::open(&path)?;
        let mut bytes = Vec::with_capacity(16);
        (&mut file).take(16).read_to_end(&mut bytes)?;
        if bytes == b"SQLite format 3\0" {
            return Ok(json!({"state": "sqlite", "size": metadata.len()}));
        }
        if metadata.len() > MAX_TEXT {
            return Ok(json!({"state": "too_large", "size": metadata.len()}));
        }
        bytes.reserve(metadata.len().saturating_sub(bytes.len() as u64) as usize);
        file.take(MAX_TEXT + 1 - bytes.len() as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_TEXT {
            return Ok(json!({"state": "too_large", "size": bytes.len()}));
        }
        let etag = fingerprint(&bytes);
        if bytes.contains(&0) {
            return Ok(json!({"state": "binary", "size": bytes.len()}));
        }
        Ok(match String::from_utf8(bytes) {
            Ok(content) => json!({"state": "utf8", "content": content, "etag": etag}),
            Err(e) => json!({"state": "invalid_utf8", "size": e.as_bytes().len()}),
        })
    }

    fn revision_content(&self, path: &str, revision: Option<&str>) -> Result<Value> {
        self.safe_path(path)?;
        let Some(revision) = revision else {
            return Ok(json!({"state": "absent"}));
        };
        let content = self
            .session
            .read_path_content(&ReadPathContentOptions {
                path: PathBuf::from(path),
                revision: revision.to_string(),
                max_bytes: MAX_TEXT,
            })?
            .content;
        match content {
            RepoPathContentState::Utf8 { ref content, .. } if content.contains('\0') => {
                Ok(json!({"state": "binary"}))
            }
            _ => to_json(content),
        }
    }

    fn file(&self, input: &Input) -> Result<Value> {
        let path = input.path()?;
        if input.view.as_deref() == Some("file") {
            return Ok(
                json!({"before": {"state": "absent"}, "after": self.current_content(path)?}),
            );
        }
        let prev = input.previous_path.as_deref().unwrap_or(path);
        let (before_rev, after) = if let Some(rev) = &input.revision {
            (
                self.commit_info(rev)?.1,
                self.revision_content(path, Some(rev))?,
            )
        } else {
            let head = self.session.status()?["current_head"]
                .as_str()
                .map(str::to_string);
            (head, self.current_content(path)?)
        };
        Ok(json!({"before": self.revision_content(prev, before_rev.as_deref())?, "after": after}))
    }

    fn sqlite_diff(&self, input: &Input) -> Result<Value> {
        self.sqlite_diff_response(input, true)
    }

    fn sqlite_diff_response(&self, input: &Input, include_rows: bool) -> Result<Value> {
        let path = input.path()?;
        self.safe_path(path)?;
        let (root, from, to) = if let Some(rev) = &input.revision {
            let (rev, parent) = self.commit_info(rev)?;
            if parent.is_some() {
                (None, parent, Some(rev))
            } else {
                (Some(rev), None, None)
            }
        } else {
            (
                None,
                self.session.status()?["current_head"]
                    .as_str()
                    .map(str::to_string),
                None,
            )
        };
        let unborn = root.is_none() && from.is_none() && to.is_none();
        let staged = unborn
            && self.session.status()?["paths"]
                .as_array()
                .is_some_and(|paths| {
                    paths.iter().any(|e| {
                        e["path"] == path
                            && e["unstaged_change"].is_null()
                            && !e["staged_change"].is_null()
                    })
                });
        let mut options = SqliteDiffPathsOptions {
            paths: vec![PathBuf::from(path)],
            staged,
            staged_fallback: unborn,
            root,
            from,
            to,
            response: SqliteDiffResponse::Summary,
            limit: 1,
            after: None,
        };
        // Only immutable commit pairs are cached. Worktree reads must continue
        // to observe concurrent agent writes and staged changes.
        let cache_key = input
            .revision
            .as_ref()
            .map(|_| json!([path, options.root, options.from, options.to]).to_string());
        let cached = cache_key.as_ref().and_then(|key| {
            self.historical_summaries
                .borrow()
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        });
        let file = match cached {
            Some(file) => file,
            None => {
                let file = self
                    .session
                    .diff_sqlite_paths(&options)?
                    .paths
                    .first()
                    .context("no diff result")?
                    .diff["files"][0]
                    .clone();
                if let Some(key) = cache_key {
                    let mut cache = self.historical_summaries.borrow_mut();
                    if cache.len() >= 16 {
                        cache.pop_front();
                    }
                    cache.push_back((key, file.clone()));
                }
                file
            }
        };
        if !include_rows {
            return Ok(file);
        }
        let Some(table) = input
            .table
            .clone()
            .or_else(|| file["summaries"][0]["name"].as_str().map(str::to_string))
        else {
            let mut result = if file.is_object() { file } else { json!({}) };
            result["summaries"] = json!([]);
            result["tables"] = json!([]);
            label_unborn_diff(&mut result, unborn);
            return Ok(result);
        };
        options.response = SqliteDiffResponse::Rows {
            table,
            limit: PAGE_SIZE,
            after: input.after.clone(),
        };
        let mut result = self
            .session
            .diff_sqlite_paths(&options)?
            .paths
            .first()
            .context("no row result")?
            .diff["files"][0]
            .clone();
        for key in [
            "summaries",
            "schema_changes",
            "opaque_changes",
            "limitations",
        ] {
            result[key] = file[key].clone();
        }
        label_unborn_diff(&mut result, unborn);
        Ok(result)
    }

    fn database(&self, input: &Input) -> Result<Value> {
        let path = self.safe_path(input.path()?)?;
        let version = database_version(&path);
        let version_key = version.to_string();
        if input.offset.is_some() {
            if input
                .expected
                .as_deref()
                .context("database version required for row pages")?
                != version_key
            {
                bail!("The database changed. Refresh the table before loading more rows.");
            }
        } else if input.expected.as_deref() == Some(version_key.as_str()) {
            return Ok(json!({"unchanged": true}));
        }
        let conn = open_readonly_sqlite(&path)?;
        let tx = conn.unchecked_transaction()?;
        let tables = list_user_tables(&tx)?;
        let Some(table) = input.table.as_ref().or(tables.first()) else {
            return Ok(
                json!({"tables": tables, "columns": [], "rows": [], "total_rows": 0, "offset": 0, "has_more": false, "version": version}),
            );
        };
        if !tables.contains(table) {
            bail!("unknown table");
        }
        let offset = input.offset.unwrap_or(0);
        if offset > 1_000_000_000 {
            bail!("offset too large");
        }
        let quoted = table.replace('"', "\"\"");
        let total_rows: i64 =
            tx.query_row(&format!("SELECT COUNT(*) FROM \"{quoted}\""), [], |r| {
                r.get(0)
            })?;
        let mut stmt = tx.prepare(&format!("SELECT * FROM \"{quoted}\" LIMIT ?1 OFFSET ?2"))?;
        let columns: Vec<_> = stmt
            .column_names()
            .iter()
            .map(|n| (*n).to_string())
            .collect();
        let mut query = stmt.query([(PAGE_SIZE + 1) as i64, offset as i64])?;
        let (mut rows, mut truncated_cells) = (Vec::new(), Vec::new());
        while let Some(row) = query.next()? {
            let (mut values, mut truncated) = (Vec::with_capacity(columns.len()), Vec::new());
            for index in 0..columns.len() {
                let (val, is_trunc) = sqlite_value(row.get_ref(index)?);
                if is_trunc {
                    truncated.push(index);
                }
                values.push(val);
            }
            rows.push(values);
            truncated_cells.push(truncated);
        }
        let has_more = rows.len() > PAGE_SIZE;
        rows.truncate(PAGE_SIZE);
        truncated_cells.truncate(PAGE_SIZE);
        if database_version(&path) != version {
            bail!("The database changed while reading. Refresh the table and try again.");
        }
        Ok(json!({
            "tables": tables, "table": table, "columns": columns, "rows": rows,
            "truncated_cells": truncated_cells, "has_more": has_more,
            "offset": offset, "total_rows": total_rows, "version": version,
        }))
    }

    fn database_cell(&self, input: &Input) -> Result<Value> {
        let path = self.safe_path(input.path()?)?;
        let expected: Value = serde_json::from_str(
            input
                .expected
                .as_deref()
                .context("database version required")?,
        )
        .context("invalid database version")?;
        if database_version(&path) != expected {
            bail!("The database changed. Close this detail and reopen the cell after refresh.");
        }
        let table = input
            .table
            .as_deref()
            .context("table required")?
            .replace('"', "\"\"");
        let column = input.column.as_deref().context("column required")?;
        let offset = input.offset.context("row offset required")?;
        if offset > 1_000_000_000 {
            bail!("offset too large");
        }
        let conn = open_readonly_sqlite(&path)?;
        let tx = conn.unchecked_transaction()?;
        if !tx
            .prepare(&format!("SELECT * FROM \"{table}\" LIMIT 0"))?
            .column_names()
            .contains(&column)
        {
            bail!("unknown column");
        }
        let quoted_col = column.replace('"', "\"\"");
        let value = tx
            .query_row(
                &format!("SELECT \"{quoted_col}\" FROM \"{table}\" LIMIT 1 OFFSET ?1"),
                [offset as i64],
                |row| match row.get_ref(0)? {
                    ValueRef::Text(t) if t.len() as u64 <= MAX_TEXT => {
                        Ok(Some(json!(String::from_utf8_lossy(t))))
                    }
                    ValueRef::Text(_) => Ok(None),
                    value => Ok(Some(sqlite_value(value).0)),
                },
            )?
            .context("This value exceeds the 2 MB detail limit; use the CLI to inspect it.")?;
        if database_version(&path) != expected {
            bail!("The database changed while reading. Reopen the cell after refresh.");
        }
        Ok(json!({"value": value}))
    }

    fn database_tables(&self, input: &Input) -> Result<Value> {
        if input.view.as_deref() == Some("file") {
            let path = self.safe_path(input.path()?)?;
            let tables = list_user_tables(&open_readonly_sqlite(&path)?)?;
            return Ok(
                json!({"tables": tables.into_iter().map(|name| json!({"name": name})).collect::<Vec<_>>()}),
            );
        }
        Ok(diff_table_catalog(
            &self.sqlite_diff_response(input, false)?,
        ))
    }

    fn save(&self, input: &Input) -> Result<Value> {
        let path = input.path()?;
        let current = self.current_content(path)?;
        if current["state"] != "utf8" {
            bail!("only existing UTF-8 text files can be edited");
        }
        let expected = input
            .expected
            .as_deref()
            .context("expected file version required")?;
        if current["etag"].as_str() != Some(expected) {
            return Err(SaveConflict.into());
        }
        let content = input.content.as_deref().context("content required")?;
        check_text_content(content)?;
        let full_path = self.safe_path(path)?;
        if fs::symlink_metadata(&full_path)?.file_type().is_symlink() {
            bail!("editing symbolic links is not supported");
        }
        let mut file =
            tempfile::NamedTempFile::new_in(full_path.parent().context("missing parent")?)?;
        file.as_file()
            .set_permissions(fs::metadata(&full_path)?.permissions())?;
        file.write_all(content.as_bytes())?;
        file.as_file().sync_all()?;
        // Recheck after preparing the replacement to catch concurrent agent saves.
        if self.current_content(path)?["etag"].as_str() != Some(expected) {
            return Err(SaveConflict.into());
        }
        self.safe_path(path)?;
        file.persist(&full_path).context("could not save file")?;
        Ok(json!({"etag": fingerprint(content.as_bytes())}))
    }
}

fn diff_table_catalog(diff: &Value) -> Value {
    let mut tables = BTreeMap::new();
    for summary in diff["summaries"].as_array().into_iter().flatten() {
        if let Some(name) = summary["name"].as_str() {
            tables.insert(name.to_string(), summary.clone());
        }
    }
    for (field, flag, op_key, only_tables) in [
        ("schema_changes", "schema_changed", "op", true),
        ("opaque_changes", "opaque", "change", false),
    ] {
        for change in diff[field].as_array().into_iter().flatten() {
            if only_tables && change["entry_type"] != "table" {
                continue;
            }
            if let Some(name) = change["name"].as_str() {
                let table = tables
                    .entry(name.to_string())
                    .or_insert_with(|| json!({"name": name}));
                table[flag] = json!(true);
                table["change"] = change[op_key].clone();
            }
        }
    }
    let mut catalog = json!({"tables": tables.into_values().collect::<Vec<_>>()});
    if let Some(name) = diff["summaries"][0]["name"].as_str() {
        catalog["default_table"] = json!(name);
    }
    catalog
}

fn has_sqlite_header(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut magic = Vec::with_capacity(16);
    file.take(16).read_to_end(&mut magic).is_ok() && magic == b"SQLite format 3\0"
}

fn label_unborn_diff(result: &mut Value, unborn: bool) {
    if unborn {
        result["message"] = json!("Before the first commit, diff uses the staging area.");
    }
}

// WAL writes invalidate cached pages even before checkpointing the main file.
fn database_version(path: &Path) -> Value {
    let stamp = |file: &Path| {
        fs::metadata(file).ok().map(|m| {
            let modified = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos().to_string());
            json!([m.len(), modified])
        })
    };
    let wal = path.with_file_name(format!(
        "{}-wal",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    json!([stamp(path), stamp(&wal)])
}

fn sqlite_value(value: ValueRef<'_>) -> (Value, bool) {
    match value {
        ValueRef::Null => (Value::Null, false),
        ValueRef::Integer(v) => (json!(v), false),
        ValueRef::Real(v) => (json!(v), false),
        ValueRef::Text(v) => {
            let text = String::from_utf8_lossy(v);
            if text.chars().count() > 4096 {
                (
                    json!(format!("{}…", text.chars().take(4096).collect::<String>())),
                    true,
                )
            } else {
                (json!(text), false)
            }
        }
        ValueRef::Blob(v) => (json!({"blob_bytes": v.len()}), false),
    }
}

fn fingerprint(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Debug)]
struct SaveConflict;
impl std::fmt::Display for SaveConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This file changed outside the viewer. Your draft is still available; reopen the file before saving.")
    }
}
impl std::error::Error for SaveConflict {}

#[cfg(test)]
mod tests;
