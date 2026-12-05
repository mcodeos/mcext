//! LSP Server: Backend struct + LanguageServer implementation
//!
//! Phase 0 keeps existing LSP behavior (goto-definition, references, semantic tokens, diagnostics),
//! all handlers internally delegate to `features::*` module. Zero behavior changes.
//!
//! Phase 2 incremental sync + debounce:
//! - TextDocumentSyncKind::INCREMENTAL
//! - ReparseScheduler debounce 150ms
//! - version validation to prevent out-of-order diagnostics

use crate::common::ServerConfig;
use crate::index::IndexCommand;
use crate::mccsrv::MccServer;
use crate::project::{find_project_root_from_file, project_root_for, ProjectConfig};
use crate::state::WorkspaceState;
use crate::util::uri_fs_path;
use dashmap::DashMap;
// Note: McURI is just String, no need to import mcc
use ropey::Rope;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};
use tracing::{debug, error, info, trace, warn};

/// mcode LSP server
pub struct Backend {
    pub client: Client,
    pub state: Arc<WorkspaceState>,
    /// Config (updated by did_change_configuration after startup)
    pub config: Arc<DashMap<String, ServerConfig>>,
    /// MCC server subprocess manager (for RPC mode)
    pub mcc_server: Arc<tokio::sync::RwLock<Option<MccServer>>>,
    /// Per-root handles (U862 leg 1, ARCH-283 §3 interactive row): one daemon
    /// connection and one `WorkspaceState` per workspace folder. Empty in the
    /// single-root degenerate shape, where `state`/`mcc_server` above carry
    /// everything exactly as before — the router below picks the handle.
    pub routes: std::sync::RwLock<Vec<RootHandle>>,
}

/// One workspace folder's world: its own daemon connection and its own
/// state tables. Two folders share nothing — a document routed to one
/// handle can never see the other's world (process-isolated behind the
/// daemon seam; ARCH-283: the process hosts the world).
pub struct RootHandle {
    /// Canonical workspace folder path (the routing key).
    pub root: PathBuf,
    pub mcc_server: Arc<tokio::sync::RwLock<Option<MccServer>>>,
    pub state: Arc<WorkspaceState>,
}

impl Backend {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            state: Arc::new(WorkspaceState::with_worker()),
            config: Arc::new(DashMap::new()),
            // Create mcc_server with default config, will be started in initialize()
            mcc_server: Arc::new(tokio::sync::RwLock::new(Some(MccServer::new()))),
            routes: std::sync::RwLock::new(Vec::new()),
        }
    }

    /// The handle whose folder covers `path` by the longest prefix (component
    /// boundary, the same law mcc's grant gate runs). Falls back to the
    /// single-root legacy fields when no folder matches — the pre-multi-root
    /// shape — so a file outside every folder still answers through the
    /// default connection instead of erroring.
    pub fn route(&self, path: &std::path::Path) -> (Arc<WorkspaceState>, Arc<tokio::sync::RwLock<Option<MccServer>>>) {
        let routes = self.routes.read().unwrap();
        let fallback = (self.state.clone(), self.mcc_server.clone());
        route_pick(&routes, &fallback, path)
    }
}

/// The routing decision, free of any `Backend` instance so the cross-root
/// tests can run it against a bare handle table (b12442 batch B): the
/// longest component-prefix wins, a file outside every folder takes the
/// fallback pair unchanged.
pub fn route_pick(
    routes: &[RootHandle],
    fallback: &(Arc<WorkspaceState>, Arc<tokio::sync::RwLock<Option<MccServer>>>),
    path: &std::path::Path,
) -> (Arc<WorkspaceState>, Arc<tokio::sync::RwLock<Option<MccServer>>>) {
    let mut best: Option<&RootHandle> = None;
    for r in routes.iter() {
        if path.starts_with(&r.root)
            && best
                .map(|b| r.root.components().count() > b.root.components().count())
                .unwrap_or(true)
        {
            best = Some(r);
        }
    }
    match best {
        Some(h) => (h.state.clone(), h.mcc_server.clone()),
        None => (fallback.0.clone(), fallback.1.clone()),
    }
}

impl Backend {
    /// Resolve the project context (entry, top, libs) for a command invoked from
    /// a file. Shared by `mcode.viz` and `mcode.buildProject`.
    ///
    /// Walk up from the active file to its nearest project manifest. Two scopes,
    /// selected by `batch_fallback`:
    ///
    /// - **Build Project** (`batch_fallback = true`): *project* scope — use the
    ///   manifest's entry/top_module, so the whole project is built rather than
    ///   the active sub-file (a file like us513.mc defines a component, not the
    ///   top).
    /// - **viz** (`batch_fallback = false`): *file* scope — render the active
    ///   file's own entities. The file is passed through as the entry and `top`
    ///   is suppressed (empty) so mcc resolves targets from that file itself
    ///   (its modules → components → interfaces), not the project top. The
    ///   manifest still supplies the dependency `libs` so references into other
    ///   project files/libraries resolve. An explicit `top` argument still wins
    ///   (renders just that named target).
    ///
    /// `build.*` reloads libs (params) and the project graph (from the absolute
    /// entry) on every call, so per-call entry+libs is sufficient — no
    /// set_project_root/load_project needed.
    ///
    /// `batch_fallback` enables the unified "no-manifest folder" semantics
    /// (mcd use-design §19.5 rule 3): when there is no project manifest for the
    /// target, return the *folder* to batch-parse (all `.mc` files recursively,
    /// each file's default top) instead of a single standalone file. `mcode.viz`
    /// passes `false` (it always renders one entry); `mcode.buildProject` passes
    /// `true`.
    fn resolve_project_context(
        &self,
        entry_arg: Option<&str>,
        top_arg: Option<&str>,
        batch_fallback: bool,
    ) -> std::result::Result<(String, Option<String>, Vec<String>), String> {
        let project_root = self
            .config
            .get("current")
            .and_then(|c| c.project_root.clone());

        debug!(
            "resolve_project_context: entry_arg={:?} project_root={:?} batch_fallback={}",
            entry_arg, project_root, batch_fallback
        );

        match entry_arg {
            Some(e) => {
                let file = normalize_entry_path(e);
                let file_path = Path::new(&file);
                // Folder entry (Build Project with no active .mc editor): project
                // if it has a manifest, else batch-parse the whole folder.
                if batch_fallback && file_path.is_dir() {
                    return match ProjectConfig::load_from(file_path) {
                        Some(c) => Ok((
                            c.entry_path(file_path),
                            c.project.top_module.clone(),
                            c.dependency_names().iter().map(|s| s.to_string()).collect(),
                        )),
                        None => Ok((file, None, Vec::new())),
                    };
                }
                match find_project_root_from_file(file_path) {
                    Some(root) => match ProjectConfig::load_from(&root) {
                        Some(c) => {
                            let libs: Vec<String> =
                                c.dependency_names().iter().map(|s| s.to_string()).collect();
                            if batch_fallback {
                                // Build Project: project scope — the manifest's
                                // entry/top_module is the thing being built.
                                Ok((c.entry_path(&root), c.project.top_module.clone(), libs))
                            } else {
                                // viz: file scope — render the active file's own
                                // entities. Pass the file through as the entry and
                                // suppress the project top (empty `top`) so mcc's
                                // resolve_targets reads this file's modules →
                                // components → interfaces. `libs` still loads the
                                // project's dependencies so cross-file refs resolve.
                                Ok((
                                    normalize_entry_path(e),
                                    Some(top_arg.unwrap_or_default().to_string()),
                                    libs,
                                ))
                            }
                        }
                        // Nearest manifest exists but won't parse → treat as standalone.
                        None => Ok((
                            normalize_entry_path(e),
                            top_arg.map(|s| s.to_string()),
                            Vec::new(),
                        )),
                    },
                    // No manifest above the file.
                    None => {
                        if batch_fallback {
                            // Unified principle: batch-parse the opened folder
                            // (workspace project_root) if any, else the file's own
                            // directory — the mcc server's build.full directory
                            // branch recurses over every `.mc` file.
                            let batch_root = match &project_root {
                                Some(r) if r.is_dir() => r.to_string_lossy().to_string(),
                                _ => file_path
                                    .parent()
                                    .map(|p| p.to_string_lossy().to_string())
                                    .unwrap_or_else(|| normalize_entry_path(e)),
                            };
                            Ok((batch_root, None, Vec::new()))
                        } else {
                            // Standalone file (viz etc.): build just this file.
                            Ok((
                                normalize_entry_path(e),
                                top_arg.map(|s| s.to_string()),
                                Vec::new(),
                            ))
                        }
                    }
                }
            }
            // Backward compat: no file argument → keep the old project_root logic.
            None => match &project_root {
                Some(root) => match ProjectConfig::load_from(root) {
                    Some(c) => Ok((
                        c.entry_path(root),
                        c.project.top_module.clone(),
                        c.dependency_names().iter().map(|s| s.to_string()).collect(),
                    )),
                    // project_root exists but has no manifest → batch-parse it.
                    None => {
                        if batch_fallback {
                            Ok((root.to_string_lossy().to_string(), None, Vec::new()))
                        } else {
                            Err("no project manifest entry and no file argument".into())
                        }
                    }
                },
                None => Err("no project root and no file argument".into()),
            },
        }
    }

    /// Handle `mcode.check`: inline dry-run of a document through the daemon's
    /// `check` RPC (mode A — overlay slot, workspace untouched). arg[0] = a
    /// `file://` URI (or plain path); without an argument the summary of the
    /// last-used document is not knowable, so the command answers an error.
    async fn execute_check(
        &self,
        params: &tower_lsp::lsp_types::ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        let uri_arg = params
            .arguments
            .first()
            .and_then(|v| v.as_str())
            .map(normalize_entry_path);
        let Some(raw) = uri_arg else {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.check: need a file URI argument",
            })));
        };
        let Some(uri) = Url::from_file_path(&raw).ok() else {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": format!("mcode.check: not a file path: {raw}"),
            })));
        };
        let Some(rope) = self.state.document_rope(&uri) else {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": format!("mcode.check: document not open: {raw}"),
            })));
        };
        let content = rope.slice(..).to_string();

        let (route_state, route_mcc) = self.route(Path::new(&uri_fs_path(&uri)));
        let server_guard = route_mcc.read().await;
        let Some(server) = server_guard.as_ref() else {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.check: mcc server not initialized",
            })));
        };
        if !server.is_connected() {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.check: mcc server not connected",
            })));
        }
        // Serialize with other RPC calls (mcc is single-threaded).
        let _rpc_guard = self.state.rpc_lock.lock().await;
        match server.client() {
            Some(client) => match client.check(&content).await {
                Ok(resp) => Ok(Some(serde_json::json!({
                    "ok": true,
                    "summary": {
                        "errors": resp.summary.errors,
                        "warnings": resp.summary.warnings,
                        "library_errors": resp.library.errors,
                        "library_warnings": resp.library.warnings,
                    },
                }))),
                Err(e) => Ok(Some(
                    serde_json::json!({"ok": false, "error": e.to_string()}),
                )),
            },
            None => Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.check: mcc client not connected",
            }))),
        }
    }

    /// Handle `mcode.explain`: resolve an error code through the daemon's
    /// `explain` RPC. arg[0] = the code, accepted as `"E5060"`, `"5060"` or
    /// the number `5060`.
    async fn execute_explain(
        &self,
        params: &tower_lsp::lsp_types::ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        let Some(arg) = params.arguments.first() else {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.explain: need an error code argument",
            })));
        };
        let code = match arg {
            serde_json::Value::Number(n) => n.as_u64(),
            serde_json::Value::String(s) => s
                .trim()
                .trim_start_matches(['E', 'e'])
                .parse::<u64>()
                .ok(),
            _ => None,
        };
        let Some(code) = code.and_then(|c| u32::try_from(c).ok()) else {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": format!("mcode.explain: not an error code: {arg}"),
            })));
        };

        let server_guard = self.mcc_server.read().await;
        let Some(server) = server_guard.as_ref() else {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.explain: mcc server not initialized",
            })));
        };
        if !server.is_connected() {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.explain: mcc server not connected",
            })));
        }
        let _rpc_guard = self.state.rpc_lock.lock().await;
        match server.client() {
            Some(client) => match client.explain(code).await {
                Ok(v) => Ok(Some(serde_json::json!({"ok": true, "explain": v}))),
                Err(e) => Ok(Some(
                    serde_json::json!({"ok": false, "error": e.to_string()}),
                )),
            },
            None => Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.explain: mcc client not connected",
            }))),
        }
    }

    /// Handle `mcode.buildProject`: run a full project build (daemon `build.full`
    /// RPC) and return the envelope (summary + flattened per-phase diagnostics) to
    /// the client, which renders it to the Output console and Problems tab.
    async fn execute_build_project(
        &self,
        params: &tower_lsp::lsp_types::ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        // arg[0] = entry .mc file path (absolute fsPath from the TS client) — optional.
        let entry_arg = params
            .arguments
            .first()
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        // arg[1] = top module name — optional, matches mcode.viz.
        let top_arg = params
            .arguments
            .get(1)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let (entry, top, libs) = match self.resolve_project_context(
            entry_arg.as_deref(),
            top_arg.as_deref(),
            true, // buildProject: no-manifest folder → batch-parse all .mc files
        ) {
            Ok(t) => t,
            Err(e) => {
                return Ok(Some(serde_json::json!({
                    "ok": false,
                    "error": format!("mcode.buildProject: {e}"),
                })))
            }
        };

        // Route by the entry file's own location (U862 leg 1): the build
        // belongs to the folder that holds the entry, not to the first root.
        let (route_state, route_mcc) = self.route(Path::new(&entry));
        let server_guard = route_mcc.read().await;
        let Some(server) = server_guard.as_ref() else {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.buildProject: mcc server not initialized",
            })));
        };
        if !server.is_connected() {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.buildProject: mcc server not connected",
            })));
        }

        info!(
            "mcode.buildProject: building entry={entry} top={:?} libs={:?}",
            top, libs
        );

        // Serialize with other RPC calls (mcc is single-threaded — see server/mod.rs:445).
        let _rpc_guard = self.state.rpc_lock.lock().await;

        // The dependency precondition: a library that is not installed cannot
        // be loaded, so a build would report "library not found" where the
        // real fact is "not installed yet". The readiness face installs what
        // is missing before the build runs.
        let readiness = match project_root_for(&entry) {
            Some(root) => {
                let declared = ProjectConfig::load_from(&root)
                    .map(|c| c.dependency_requirements())
                    .unwrap_or_default();
                crate::deps::ensure_dependencies(server, &root, &declared).await
            }
            None => crate::deps::DepReadiness::default(),
        };
        if !readiness.installed.is_empty() {
            info!(
                "mcode.buildProject: installed {} dependency pack(s): {}",
                readiness.installed.len(),
                readiness.installed.join(", ")
            );
        }
        for note in &readiness.notes {
            warn!("mcode.buildProject: dependency: {note}");
        }

        match server.build_full(&entry, top.as_deref(), &libs).await {
            Ok(resp) => {
                // Flatten pass0/pass1/pass2 diagnostics into one list for the client.
                let diagnostics: Vec<serde_json::Value> = [&resp.pass0, &resp.pass1, &resp.pass2]
                    .iter()
                    .flat_map(|p| &p.diagnostics)
                    .map(|d| {
                        serde_json::json!({
                            "phase": d.phase,
                            "severity": d.severity,
                            "code": d.code,
                            "message": d.message,
                            "file": d.location.file,
                            "line": d.location.line,
                            "column": d.location.column,
                            "pos": d.location.pos,
                            "len": d.location.len,
                        })
                    })
                    .collect();
                let s = &resp.summary;
                info!(
                    "mcode.buildProject: ok, errors={} warnings={} elapsed_ms={}",
                    s.errors, s.warnings, s.elapsed_ms
                );
                let mut payload = serde_json::json!({
                    "ok": true,
                    "summary": {
                        "module_count": s.module_count,
                        "component_count": s.component_count,
                        "interface_count": s.interface_count,
                        "instance_count": s.instance_count,
                        "net_count": s.net_count,
                        "errors": s.errors,
                        "warnings": s.warnings,
                        "elapsed_ms": s.elapsed_ms,
                        "stats": s.stats,
                    },
                    "diagnostics": diagnostics,
                });
                // The dependency precondition's answer: what the build ran
                // against, what this run installed, what is still missing.
                payload["deps"] = serde_json::json!({
                    "declared": readiness.declared,
                    "installed": readiness.installed,
                    "missing": readiness.missing,
                    "notes": readiness.notes,
                    "ready": readiness.ready(),
                });
                // Failure ledger (resolve-gate-design.md §7.1-2) — omit when the
                // backend didn't return one (older mcc daemon).
                if let Some(ledger) = &resp.ledger {
                    if let Ok(v) = serde_json::to_value(ledger) {
                        payload["ledger"] = v;
                    }
                }
                // A build is an explicit workspace-level trigger: refresh the
                // ERC cache (rpc_lock is already held) and republish every
                // affected file's merged diagnostics under `mcc-erc`. The
                // external judge rides the same trigger when it is named;
                // absent or refused, nothing of it shows.
                let erc_count =
                    crate::features::erc::run_and_cache(&self.state, server).await;
                let ext_count =
                    crate::features::erc::run_external_and_cache(&self.state, server, None).await;
                payload["erc"] = serde_json::json!({ "violations": erc_count, "external": ext_count });
                crate::features::erc::republish_affected(&self.state, &self.client).await;
                Ok(Some(payload))
            }
            Err(e) => {
                warn!("mcode.buildProject: build failed: {e}");
                Ok(Some(
                    serde_json::json!({"ok": false, "error": e.to_string()}),
                ))
            }
        }
    }

    /// Synchronous path for did_save: immediate parse + publish
    async fn on_change_full(&self, uri: Url, text: &str, version: Option<i32>) {
        debug!("on_change_full: {}", uri.path());
        let rope = Rope::from_str(text);
        let ver = version.unwrap_or(-1);
        self.state.insert_document(uri.clone(), rope.clone(), ver);

        // Fire immediately, bypass debounce. The scheduled parse runs against
        // the handle this document routes to (U862 leg 1) — not the legacy slot.
        let (_rs, route_mcc) = self.route(Path::new(&uri_fs_path(&uri)));
        let state = Arc::clone(&self.state);
        let mcc_server = route_mcc;
        let client = self.client.clone();
        let uri_for_task = uri.clone();
        self.state.project.scheduler.fire_immediately(uri, move || {
            tokio::spawn(parse_and_publish(
                state,
                mcc_server,
                client,
                uri_for_task,
                version,
            ));
        });
    }

    /// Incremental path for did_change: apply changes + schedule debounced reparse
    async fn on_change_incremental(
        &self,
        uri: Url,
        changes: &[TextDocumentContentChangeEvent],
        version: Option<i32>,
    ) {
        debug!("on_change_incremental: {}", uri.path());

        // Get Rope, apply changes
        let mut rope = self
            .state
            .document_rope(&uri)
            .unwrap_or_else(|| Rope::from_str(""));
        if let Err(e) = crate::state::apply_changes(&mut rope, changes) {
            debug!("apply_changes failed: {e}");
            return;
        }

        // ★ Adjust cached lapper offsets so F12 is accurate before the
        // debounced reparse completes.
        crate::state::adjust_lapper_for_changes(&self.state, &uri, changes, &rope);

        let ver = version.unwrap_or(-1);
        self.state.insert_document(uri.clone(), rope, ver);

        // Schedule debounced reparse
        let (_rs, route_mcc) = self.route(Path::new(&uri_fs_path(&uri)));
        let state = Arc::clone(&self.state);
        let mcc_server = route_mcc;
        let client = self.client.clone();
        let uri_for_task = uri.clone();
        self.state.project.scheduler.schedule(uri, move || {
            tokio::spawn(parse_and_publish(
                state,
                mcc_server,
                client,
                uri_for_task,
                version,
            ));
        });
    }

    /// Build the ServerCapabilities response (extracted from initialize).
    /// The live `mcodels.*` settings (defaults until the first
    /// didChangeConfiguration arrives).
    fn current_config(&self) -> ServerConfig {
        self.config
            .get("current")
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    /// Formatting options from the live settings (`mcodels.format.tabSize`).
    fn format_options(&self) -> crate::features::fmt::FormatOptions {
        let mut options = crate::features::fmt::FormatOptions::new();
        options.indent_size = self.current_config().format_tab_size as usize;
        options
    }

    fn build_capabilities() -> ServerCapabilities {
        ServerCapabilities {
            text_document_sync: Some(TextDocumentSyncCapability::Options(
                TextDocumentSyncOptions {
                    open_close: Some(true),
                    change: Some(TextDocumentSyncKind::INCREMENTAL),
                    save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                        include_text: Some(true),
                    })),
                    ..Default::default()
                },
            )),
            workspace: Some(WorkspaceServerCapabilities {
                workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                    supported: Some(true),
                    change_notifications: Some(OneOf::Left(true)),
                }),
                file_operations: None,
            }),
            semantic_tokens_provider: Some(
                SemanticTokensServerCapabilities::SemanticTokensRegistrationOptions(
                    SemanticTokensRegistrationOptions {
                        text_document_registration_options: TextDocumentRegistrationOptions {
                            document_selector: Some(vec![DocumentFilter {
                                language: Some("mcode".to_string()),
                                scheme: Some("file".to_string()),
                                pattern: None,
                            }]),
                        },
                        semantic_tokens_options: SemanticTokensOptions {
                            work_done_progress_options: WorkDoneProgressOptions::default(),
                            legend: SemanticTokensLegend {
                                token_types: crate::common::LEGEND_TYPE.into(),
                                token_modifiers: vec![],
                            },
                            range: Some(true),
                            full: Some(SemanticTokensFullOptions::Delta { delta: Some(true) }),
                        },
                        static_registration_options: StaticRegistrationOptions::default(),
                    },
                ),
            ),
            definition_provider: Some(OneOf::Left(true)),
            references_provider: Some(OneOf::Left(true)),
            // Handlers exist (document_symbol / rename / workspace symbol
            // below); without these declarations VSCode never calls them.
            document_symbol_provider: Some(OneOf::Left(true)),
            // `prepare_provider` opts into `prepareRename` (inline edit box
            // anchored on the identifier) alongside the `rename` handler.
            rename_provider: Some(OneOf::Right(RenameOptions {
                prepare_provider: Some(true),
                work_done_progress_options: WorkDoneProgressOptions::default(),
            })),
            // Backed by the project symbols cache the workspace index
            // already maintains — no mcc round-trip on the query path.
            workspace_symbol_provider: Some(OneOf::Left(true)),
            completion_provider: Some(CompletionOptions {
                resolve_provider: Some(true),
                // `.`/`:` = member & system-path segments, ` ` = attr keys,
                // `/` = use-path segments, `@` = library versions.
                trigger_characters: Some(vec![
                    ".".to_string(),
                    ":".to_string(),
                    " ".to_string(),
                    "/".to_string(),
                    "@".to_string(),
                ]),
                all_commit_characters: Some(vec![]),
                completion_item: None,
                work_done_progress_options: WorkDoneProgressOptions::default(),
            }),
            document_formatting_provider: Some(OneOf::Left(true)),
            document_range_formatting_provider: Some(OneOf::Left(true)),
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            // Textual faces: brace/comment folding, cursor occurrence
            // highlight, expand-selection chains — all local, no RPC.
            code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
            folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
            document_highlight_provider: Some(OneOf::Left(true)),
            selection_range_provider: Some(SelectionRangeProviderCapability::Simple(true)),
            execute_command_provider: Some(ExecuteCommandOptions {
                commands: vec![
                    "mcode.viz".to_string(),
                    "mcode.buildProject".to_string(),
                    "mcode.check".to_string(),
                    "mcode.explain".to_string(),
                ],
                work_done_progress_options: WorkDoneProgressOptions::default(),
            }),
            ..ServerCapabilities::default()
        }
    }
}

/// MCC server initialization task: start subprocess, load project, fetch symbols,
/// retry pending diagnostics. Runs in a background tokio task during initialize.
/// The negotiated kernel capability sheet, pushed to the client once the
/// handshake has produced one (U740 leg 2). The client shows it in the
/// status bar and the output channel — the negotiation is visible, not
/// swallowed by the handshake.
enum KernelCapsNotification {}

impl tower_lsp::lsp_types::notification::Notification for KernelCapsNotification {
    type Params = serde_json::Value;
    const METHOD: &'static str = "mcode/kernelCaps";
}

/// The lock↔store gap the world bootstrap hit: the lock names libraries
/// the store does not hold (or resolve refused). One loud report for the
/// whole bootstrap instead of one swallowed warn per library — an empty
/// library world must never pose as a loaded one (U795, ARC-522 EN5).
enum LibraryGapNotification {}

impl tower_lsp::lsp_types::notification::Notification for LibraryGapNotification {
    type Params = serde_json::Value;
    const METHOD: &'static str = "mcode/libraryGap";
}

async fn run_server_init(
    mcc_server: Arc<tokio::sync::RwLock<Option<MccServer>>>,
    project_root: Option<std::path::PathBuf>,
    system_root: Option<std::path::PathBuf>,
    state: Arc<WorkspaceState>,
    lsp_client: Client,
) {
    // Phase 1: start mcc server, clone RPC client, release write lock
    let rpc_client: Option<crate::rpc::MccRpcClient> = {
        let mut server_guard = mcc_server.write().await;
        let Some(ref mut server) = *server_guard else {
            warn!("mcc_server is None, signalling init done to unblock waiters");
            state.init.signal_done();
            return;
        };
        if let Err(e) = server.start(project_root.as_deref()).await {
            warn!(
                "Failed to start mcc server, falling back to direct mode: {}",
                e
            );
            state.init.signal_done();
            return;
        }
        // Store the system root on the manager so the cold reconnect can
        // replay it without a snapshot from this task.
        server.set_system_root(system_root.clone());
        debug!("mcc server subprocess started");
        server.client().cloned()
    };

    let Some(client) = rpc_client else {
        warn!("mcc server started but RPC client is None");
        state.init.signal_done();
        return;
    };

    warm_up_after_connect(
        client,
        mcc_server.clone(),
        project_root,
        system_root,
        state,
        lsp_client,
    )
    .await;
}

/// Phases 2-5 of the connection warm-up, shared by the initial init and the
/// cold reconnect: roots + init RPCs, dependency/project loading, symbol
/// index warm-up, then a retry of the diagnostics that queued while the
/// world was still loading. `client` is the RPC client cloned from the
/// freshly (re)started [`MccServer`].
async fn warm_up_after_connect(
    client: crate::rpc::MccRpcClient,
    mcc_server: Arc<tokio::sync::RwLock<Option<MccServer>>>,
    project_root: Option<std::path::PathBuf>,
    system_root: Option<std::path::PathBuf>,
    state: Arc<WorkspaceState>,
    lsp_client: Client,
) {
    // Phase 2: basic init (fast) — set roots and init mcc system.
    // parse_and_publish only needs the mcc server connected + init'd to make
    // sem()/diagnostics() RPC calls, so we signal init_done here rather than
    // waiting for the slow load_project below.
    if let Some(ref sys_root) = system_root {
        info!("Setting system root: {}", sys_root.display());
        let _ = client
            .set_system_root(sys_root.to_str().unwrap_or(""))
            .await;
    }

    let _ = client.init().await;

    // The negotiation result must land on a readable face: keep the sheet,
    // log it, and hand it to the client. Before this the handshake verdict
    // decided whether the daemon may be used and the sheet itself was
    // dropped (U740 leg 2).
    {
        let sheet = mcc_server
            .read()
            .await
            .as_ref()
            .and_then(|srv| srv.negotiated().cloned());
        if let Some(sheet) = sheet {
            info!("kernel capability sheet: {}", sheet.summary());
            *state.kernel_caps.write().await = Some(sheet.clone());
            let payload = serde_json::json!({
                "server": sheet.server,
                "protocol": sheet.protocol,
                "cli_contract": sheet.cli_contract,
                "version": sheet.version,
                "build": sheet.build,
                "schema_version": sheet.schema_version,
                "verdict": sheet.verdict,
                "detail": sheet.detail,
                "legacy": sheet.legacy,
                "methods": sheet.methods.len(),
                "capabilities": sheet.capabilities,
                "summary": sheet.summary(),
            });
            lsp_client.send_notification::<KernelCapsNotification>(payload).await;
        } else {
            info!("no kernel capability sheet: the connection carries no caps reply");
        }
    }

    if let Some(ref root) = project_root {
        let root_str = root.to_string_lossy();
        let _ = client.set_project_root(&root_str).await;
    }

    // ★ Signal init complete BEFORE slow project loading.
    // This unblocks parse_and_publish so didOpen files start parsing immediately.
    state.init.signal_done();
    info!("init_done = true — parse_and_publish can now make RPC calls");

    // Phase 3: project loading (slow — may block mcc's single thread for seconds).
    // Each RPC call acquires rpc_lock to serialize with parse_and_publish
    // (mcc server cannot handle concurrent requests without state corruption).
    if let Some(ref root) = project_root {
        if let Some(config) = ProjectConfig::load_from(root) {
            info!(
                "Project manifest names {} dependencies — projecting the lock in one call...",
                config.dependency_names().len()
            );
            let bootstrap = {
                let _rpc_guard = state.rpc_lock.lock().await;
                client.lib_bootstrap().await
            };
            match bootstrap {
                Ok(b) => {
                    info!(
                        "lib.bootstrap: {} loaded, {} gaps, complete={}",
                        b.loaded.len(),
                        b.gaps.len(),
                        b.complete
                    );
                    if !b.complete {
                        let lines: Vec<String> = b
                            .gaps
                            .iter()
                            .map(|g| format!("{}: {}", g.name, g.reason))
                            .collect();
                        let detail = lines.join("\n");
                        error!(
                            "lock↔store gap: {} library/libraries the lock names did not \
                             load — the world is standing on an incomplete library set:\n{}",
                            b.gaps.len(),
                            detail
                        );
                        lsp_client
                            .send_notification::<LibraryGapNotification>(serde_json::json!({
                                "count": b.gaps.len(),
                                "gaps": b.gaps,
                                "detail": detail,
                            }))
                            .await;
                    }
                }
                // Older kernels answer method-not-found: walk the feed loop
                // so the world still loads — the primitive is the forward
                // face, the loop its fallback, not a second authority.
                Err(e) if matches!(e, crate::rpc::RpcError::Server(32601, _) | crate::rpc::RpcError::Http(404, _)) => {
                    info!("lib.bootstrap unavailable on this kernel — falling back to per-library loads");
                    for lib_name in config.dependency_load_names(root) {
                        let _rpc_guard = state.rpc_lock.lock().await;
                        if let Err(e) = client.lib_load(&lib_name).await {
                            warn!("Failed to load lib '{}': {:?}", lib_name, e);
                        }
                    }
                }
                Err(e) => {
                    warn!("lib.bootstrap failed: {:?} — falling back to per-library loads", e);
                    for lib_name in config.dependency_load_names(root) {
                        let _rpc_guard = state.rpc_lock.lock().await;
                        if let Err(e) = client.lib_load(&lib_name).await {
                            warn!("Failed to load lib '{}': {:?}", lib_name, e);
                        }
                    }
                }
            }

            let entry = config.entry_path(root);
            info!("Calling load_project for entry: {}", entry);
            let load_result = {
                let _rpc_guard = state.rpc_lock.lock().await;
                client.load_project(&entry).await
            };
            if let Err(ref e) = load_result {
                warn!("Failed to load project '{}': {:?}", entry, e);
            } else {
                info!("Successfully loaded project entry: {}", entry);
            }
        } else {
            // ★ Non-project mode: no project manifest in the opened folder. Every .mc
            // file is a peer. Preload the first .mc file to warm up the workspace
            // so that later auto_load reuses the active root instead of creating
            // a fresh workspace per sub-directory (mcc-side change 1/2).
            if let Some(first_mc) = find_first_mc_file(root) {
                info!("Non-project mode: preloading first .mc: {}", first_mc);
                let load_result = {
                    let _rpc_guard = state.rpc_lock.lock().await;
                    client.load_project(&first_mc).await
                };
                if let Err(ref e) = load_result {
                    warn!("Failed to preload '{}': {:?}", first_mc, e);
                } else {
                    info!("Successfully preloaded: {}", first_mc);
                }
            }
        }

        // ★ Fetch project symbols for the index (incl. enum values) in both modes:
        // the active workspace holds whatever files have been loaded, and mcc also
        // returns system-library symbols, so completion is not empty.
        info!("Fetching project_symbols for index...");
        let symbols_result = {
            let _rpc_guard = state.rpc_lock.lock().await;
            client.project_symbols().await
        };
        if let Ok(resp) = symbols_result {
            let ec = resp.enums.clone();
            let ev = resp.enum_values.clone();
            if let Ok(mut cache) = state.symbols.project_symbols.lock() {
                cache.components = resp.components;
                cache.interfaces = resp.interfaces;
                cache.enums = ec.clone();
                cache.modules = resp.modules;
                cache.enum_values = ev.clone();
            }
            if let Ok(cache) = state.symbols.project_symbols.lock() {
                let _ = state.project.index.send(
                    crate::index::worker::IndexCommand::UpdateProjectSymbols {
                        components: cache.components.clone(),
                        interfaces: cache.interfaces.clone(),
                        enums: cache.enums.clone(),
                        modules: cache.modules.clone(),
                        enum_values: cache.enum_values.clone(),
                    },
                );
            }
            info!("project_symbols done -> worker updated");
        } else {
            warn!("project_symbols RPC failed");
        }
    } else {
        // No project root at all (no workspace folder and no cwd fallback):
        // nothing to anchor loading to, so skip project warm-up entirely.
        warn!("No project root configured - skipping project loading");
    }

    // ★ Phase 4: Mark libraries as loaded BEFORE retrying pending diagnostics.
    //   parse_and_publish waits for libs_loaded before making RPC calls.
    //   Signalling first avoids a deadlock: if we retried pending diagnostics
    //   while libs_loaded is still false, parse_and_publish would block on
    //   libs_notify for 15s, and we'd never reach signal_libs_loaded() to
    //   wake it — because we're awaiting parse_and_publish synchronously here.
    state.init.signal_libs_loaded();
    info!("libs_loaded = true — interface/component validation is now complete");

    // Phase 5: retry any diagnostics that were queued before load_project completed.
    // After full project load + libs_loaded, re-parse pending files so they get
    // complete symbol resolution (dependencies, project-wide symbols).
    let pending: Vec<(Url, Option<i32>)> = state
        .diags
        .pending
        .iter()
        .map(|entry| (entry.key().clone(), *entry.value()))
        .collect();
    for (uri, _) in &pending {
        state.diags.pending.remove(uri);
    }
    if !pending.is_empty() {
        info!(
            "Retrying {} pending diagnostics after project load complete",
            pending.len()
        );
        for (uri, version) in pending {
            if state.docs.documents.contains_key(&uri) {
                let s = Arc::clone(&state);
                let mc = Arc::clone(&mcc_server);
                let cl = lsp_client.clone();
                parse_and_publish(s, mc, cl, uri, version).await;
            }
        }
    }
}

/// Cold reconnect after a connection-level RPC loss (the daemon died):
/// restart the slot connection under the write lock, then re-run the
/// warm-up so the world behind the new connection is again a deterministic
/// function of the on-disk sources (nothing is salvaged across the crash).
/// Scheduled at most once per loss via [`MccServer::schedule_reconnect`];
/// a failed attempt releases the latch so the next loss retries.
async fn run_cold_reconnect(
    mcc_server: Arc<tokio::sync::RwLock<Option<MccServer>>>,
    state: Arc<WorkspaceState>,
    lsp_client: Client,
) {
    info!("cold reconnect: reviving the mcc slot connection");
    // Phase 1 (same single write-lock site as run_server_init): restart the
    // connection and clone the fresh RPC client.
    let (project_root, system_root, rpc_client) = {
        let mut server_guard = mcc_server.write().await;
        let Some(ref mut server) = *server_guard else {
            return;
        };
        // Initial init still in flight: its own failure handling owns this
        // window; reconnecting here would race the loading RPCs.
        if !state.init.done.load(Ordering::Acquire) {
            server.clear_reconnect_latch();
            return;
        }
        let project_root = server.slot_root().map(Path::to_path_buf);
        let system_root = server.system_root().map(Path::to_path_buf);
        // Drop our Child handle first: a killed daemon is an unreaped zombie,
        // and `kill -0` reports zombies as alive — the reaper (kill_on_drop
        // children) must get a chance before discovery judges the pid record.
        // start_kill on an already-dead child may error — harmless here.
        let _ = server.stop().await;
        server.reset_restarts();
        // Two outer attempts: the first can lose to the zombie window (the
        // stale pid record still reads as alive and the handshake transport
        // fails) — by the second, the reaper has reaped and discovery takes
        // the stale-record path into a fresh spawn.
        let mut start_err = None;
        for attempt in 1..=2 {
            match server.start(project_root.as_deref()).await {
                Ok(()) => {
                    start_err = None;
                    break;
                }
                Err(e) => {
                    warn!("cold reconnect attempt {attempt} failed: {e}");
                    start_err = Some(e);
                    if attempt == 1 {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
            }
        }
        match start_err {
            None => {
                server.clear_dead();
                (
                    project_root,
                    system_root,
                    server.client().cloned(),
                )
            }
            Some(e) => {
                warn!("cold reconnect failed: {e}; the next connection loss retries");
                server.clear_reconnect_latch();
                return;
            }
        }
    };
    let Some(client) = rpc_client else {
        warn!("cold reconnect started but RPC client is None");
        return;
    };
    info!("cold reconnect: connection revived, warming the world back up");
    warm_up_after_connect(
        client,
        mcc_server.clone(),
        project_root,
        system_root,
        state,
        lsp_client,
    )
    .await;
    // Release the latch only now: a daemon that dies again *during* the
    // warm-up is picked up by the next parse_and_publish once this clears.
    if let Some(server) = mcc_server.write().await.as_ref() {
        server.clear_reconnect_latch();
    }
    info!("cold reconnect complete");
}

/// Latch-and-spawn the single cold reconnect when the server reports a
/// connection-level loss. No-op while a reconnect is already in flight or
/// the loss was service-level (HTTP/parse/server errors mean the daemon
/// answered).
fn maybe_spawn_cold_reconnect(
    server: &MccServer,
    mcc_server: &Arc<tokio::sync::RwLock<Option<MccServer>>>,
    state: &Arc<WorkspaceState>,
    lsp_client: &Client,
) {
    if server.connection_lost() && server.schedule_reconnect() {
        info!("mcc connection lost — scheduling one cold reconnect");
        tokio::spawn(run_cold_reconnect(
            mcc_server.clone(),
            state.clone(),
            lsp_client.clone(),
        ));
    }
}

/// Recursively find the first `.mc` file under a folder (non-project mode
/// workspace warm-up). DFS order, any file will do — it only anchors the
/// workspace root.
fn find_first_mc_file(root: &std::path::Path) -> Option<String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().map_or(false, |e| e == "mc") {
                return Some(path.to_string_lossy().to_string());
            }
        }
    }
    None
}

/// Parse + publish diagnostics (executed in debounced task)
async fn parse_and_publish(
    state: Arc<WorkspaceState>,
    mcc_server: Arc<tokio::sync::RwLock<Option<MccServer>>>,
    client: Client,
    uri: Url,
    version: Option<i32>,
) {
    let span = tracing::info_span!("parse_and_publish", uri = %uri.path(), ?version);
    let _guard = span.enter();

    info!("parse_and_publish ENTER: uri={}", uri.path());
    let mc_uri = uri_fs_path(&uri);

    // Guard against mcc SIGABRT/SIGSEGV: validate use paths first (warn only, non-blocking)
    let text = state
        .document_rope(&uri)
        .map(|r| r.to_string())
        .unwrap_or_default();
    if let crate::util::UseCheckResult::Missing {
        use_line,
        candidates,
    } = crate::util::check_use_targets(&uri, &text)
    {
        warn!("use target missing for {uri}: {use_line} (tried: {candidates:?})");
    }

    // Wait for project initialization to complete before making RPC calls.
    // Concurrent RPC calls during init can crash the single-threaded mcc server.
    //
    // Two-phase: AtomicBool for sticky check (fast path after init),
    //            Notify for efficient wakeup (slow path during init).
    if !state.init.done.load(Ordering::Acquire) {
        // Slow path: wait for init_notify.  After waking, MUST re-check
        // init_done because Notify is NOT sticky — if notify_waiters()
        // was already consumed by earlier tasks, notified() would block
        // forever.  The AtomicBool protects against this TOCTOU race.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            state.init.notify.notified(),
        )
        .await;
        if !state.init.done.load(Ordering::Acquire) {
            // Still not done after wake/timeout → truly not ready
            info!("parse_and_publish: init not ready for {uri}, queuing for retry");
            state.diags.pending.insert(uri.clone(), version);
            return;
        }
    }

    // ★ Also wait for project libraries (e.g. mcode) to be loaded before parsing,
    //   so the first mcb_post_parse sees a complete workspace.interfaces set and
    //   does not raise spurious "interface not loaded" warnings.
    if !state.init.libs_loaded.load(Ordering::Acquire) {
        info!("parse_and_publish: waiting for libs_loaded for {uri}");
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            state.init.libs_notify.notified(),
        )
        .await;
        if !state.init.libs_loaded.load(Ordering::Acquire) {
            warn!("parse_and_publish: libs_loaded timeout for {uri}, proceeding anyway");
        } else {
            info!("parse_and_publish: libs_loaded signaled, proceeding with {uri}");
        }
    }

    let server_guard = mcc_server.read().await;
    let Some(server) = server_guard.as_ref() else {
        warn!("mcc server not available for {uri}, queuing for retry");
        state.diags.pending.insert(uri.clone(), version);
        return;
    };

    if !server.is_connected() {
        // Wait briefly for connection (server may have crashed and be restarting)
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if server.is_connected() {
                break;
            }
        }
        if !server.is_connected() {
            warn!("mcc server still not connected for {uri}, queuing for retry");
            state.diags.pending.insert(uri.clone(), version);
            maybe_spawn_cold_reconnect(server, &mcc_server, &state, &client);
            return;
        }
    }

    let uri_str = uri_fs_path(&uri);
    // Serialize RPC access: mcc is single-threaded, concurrent requests crash it.
    let _rpc_guard = state.rpc_lock.lock().await;

    // ── Data source selection ──
    // - Initial did_open: workspace data from load_project is authoritative.
    // - did_change (reparse): content-based sem gives fresh symbols whose
    //   offsets match the current editor text.  No fallback — if it fails,
    //   keep the stale cache rather than overwriting with wrong data.
    let is_reparse = state.symbols.sem_symbols.get(&uri).is_some();

    let (sem, skip_symbols) = if is_reparse {
        info!("sem RPC (content) for {} (reparse)", uri_str);
        match server.sem(&uri_str, Some(&text)).await {
            Ok(s) if !s.tokens.is_empty() && !s.symbols.lapper.is_empty() => {
                info!(
                    "sem RPC (content) OK for {}: {} tokens, {} lapper entries",
                    uri_str,
                    s.tokens.len(),
                    s.symbols.lapper.len(),
                );
                (s, false)
            }
            Ok(s) => {
                warn!(
                    "sem RPC (content) returned tokens={} lapper={} for {} — keeping cached lapper, refreshing diagnostics only",
                    uri_str, s.tokens.len(), s.symbols.lapper.len(),
                );
                // Return the content-based result for TOKENS (semantic highlighting)
                // but mark that we should NOT overwrite the lapper cache.
                (s, true)
            }
            Err(e) => {
                warn!(
                    "sem RPC (content) FAILED for {}: {} — skipping update",
                    uri_str, e
                );
                maybe_spawn_cold_reconnect(server, &mcc_server, &state, &client);
                return;
            }
        }
    } else {
        info!("sem RPC (no-content) for {} (initial)", uri_str);
        match server.sem(&uri_str, None).await {
            Ok(s) if !s.tokens.is_empty() => {
                info!(
                    "sem RPC (no-content) OK for {}: {} tokens, {} lapper entries",
                    uri_str,
                    s.tokens.len(),
                    s.symbols.lapper.len(),
                );
                (s, false)
            }
            Ok(s) => {
                info!(
                    "sem RPC (no-content) empty for {}: tokens={} lapper={} — queuing for retry",
                    uri_str,
                    s.tokens.len(),
                    s.symbols.lapper.len(),
                );
                state.diags.pending.insert(uri.clone(), version);
                return;
            }
            Err(e) => {
                warn!(
                    "sem RPC (no-content) FAILED for {}: {} — queuing for retry",
                    uri_str, e
                );
                state.diags.pending.insert(uri.clone(), version);
                maybe_spawn_cold_reconnect(server, &mcc_server, &state, &client);
                return;
            }
        }
    };

    // Get diagnostics via RPC
    let mut diagnostics = Vec::new();
    match server.diagnostics(&uri_str).await {
        Ok(resp) => {
            info!(
                "diagnostics RPC OK for {}: {} diags",
                uri_str,
                resp.diagnostics.len()
            );
            let Some(rope) = state.document_rope(&uri) else {
                tracing::warn!("document rope missing for {} — skipping diagnostics", uri);
                return;
            };
            for d in &resp.diagnostics {
                debug!(
                    "  diag: code={} line={} col={} pos={} len={} msg={}",
                    d.code,
                    d.location.line,
                    d.location.column,
                    d.location.pos,
                    d.location.len,
                    d.message
                );
            }
            for d in resp.diagnostics {
                // DEBUG: log raw diagnostic data
                // debug!(
                //     "diag: code={} line={} col={} pos={} len={} msg={}",
                //     d.code, d.location.line, d.location.column, d.location.pos, d.location.len, d.message
                // );

                // Prefer RPC-provided line/column (from mcc's Location::new which computes them correctly)
                // Fall back to pos-based conversion if line=0 OR if line=1,col=1 but pos indicates
                // a later position (pos_to_line_col failed silently, returned default)
                let rpc_pos_ok = d.location.line > 1
                    || d.location.column > 1
                    || (d.location.line == 1 && d.location.column == 1 && d.location.pos == 0);
                let start = if rpc_pos_ok && d.location.line > 0 {
                    // RPC provides 1-based line/column, LSP expects 0-based
                    tower_lsp::lsp_types::Position::new(
                        d.location.line - 1,
                        d.location.column.saturating_sub(1),
                    )
                } else {
                    // Fallback: convert pos to position using rope
                    match crate::common::position::offset_to_position(
                        d.location.pos as usize,
                        &rope,
                    ) {
                        Some(s) => s,
                        None => continue,
                    }
                };

                // Prefer the RPC-provided 1-based end position (mcc computes it
                // from pos+len through its own line index, and it may span
                // multiple lines). Fall back to pos+len on the local rope for
                // an mcc whose diagnostics channel predates end_line/end_column.
                let end = if d.end_line > 0 {
                    tower_lsp::lsp_types::Position::new(
                        d.end_line - 1,
                        d.end_column.saturating_sub(1),
                    )
                } else {
                    match crate::common::position::offset_to_position(
                        (d.location.pos + d.location.len) as usize,
                        &rope,
                    ) {
                        Some(e) => e,
                        None => {
                            crate::common::position::line_end_position(start.line, &rope)
                        }
                    }
                };

                // debug!("  -> start=({}, {}) end=({}, {})", start.line, start.character, end.line, end.character);

                let severity = match d.level.as_str() {
                    "error" => tower_lsp::lsp_types::DiagnosticSeverity::ERROR,
                    "warning" => tower_lsp::lsp_types::DiagnosticSeverity::WARNING,
                    "info" => tower_lsp::lsp_types::DiagnosticSeverity::INFORMATION,
                    "hint" => tower_lsp::lsp_types::DiagnosticSeverity::HINT,
                    _ => tower_lsp::lsp_types::DiagnosticSeverity::ERROR,
                };
                // `related` rows carry their own (possibly cross-file) location;
                // a missing or unparseable file drops just that row.
                let related_information: Vec<
                    tower_lsp::lsp_types::DiagnosticRelatedInformation,
                > = d
                    .related
                    .iter()
                    .filter_map(|s| {
                        let loc = s.location.as_ref()?;
                        let target = tower_lsp::lsp_types::Url::from_file_path(&loc.file)
                            .ok()
                            .or_else(|| tower_lsp::lsp_types::Url::parse(&loc.file).ok())?;
                        let line = loc.line.saturating_sub(1);
                        let column = loc.column.saturating_sub(1);
                        Some(tower_lsp::lsp_types::DiagnosticRelatedInformation {
                            location: tower_lsp::lsp_types::Location {
                                uri: target,
                                range: tower_lsp::lsp_types::Range::new(
                                    tower_lsp::lsp_types::Position::new(line, column),
                                    tower_lsp::lsp_types::Position::new(line, column),
                                ),
                            },
                            message: s.message.clone(),
                        })
                    })
                    .collect();
                let related_information = if related_information.is_empty() {
                    None
                } else {
                    Some(related_information)
                };
                // Style-gate QuickFix (U327): pass the rename edit set through
                // in `data` — the codeAction feature reads it back to build
                // the WorkspaceEdit.
                let mut diagnostic = tower_lsp::lsp_types::Diagnostic::new(
                    tower_lsp::lsp_types::Range::new(start, end),
                    Some(severity),
                    Some(tower_lsp::lsp_types::NumberOrString::Number(d.code as i32)),
                    Some("mcc".into()),
                    d.message,
                    related_information,
                    None,
                );
                diagnostic.data = d.fix.as_ref().and_then(|f| serde_json::to_value(f).ok());
                diagnostics.push(diagnostic);
            }
        }
        Err(e) => {
            warn!("diagnostics RPC FAILED for {uri}: {e}");
            maybe_spawn_cold_reconnect(server, &mcc_server, &state, &client);
        }
    }

    // A save-triggered full reparse (version None — only did_save passes it)
    // is also the ERC trigger: workspace-level checks must not ride the
    // per-keystroke path, and the rpc_lock/server guard are already held.
    // The publish below merges whatever the cache holds.
    if version.is_none() {
        let erc_count = crate::features::erc::run_and_cache(&state, server).await;
        let ext_count =
            crate::features::erc::run_external_and_cache(&state, server, Some(&uri)).await;
        info!(
            "erc refresh for {}: {erc_count} violations, {ext_count} external verdicts",
            uri.path()
        );
    }

    drop(server_guard);

    let rpc_tokens = crate::state::RpcSemTokens {
        tokens: sem
            .tokens
            .into_iter()
            .map(|t| crate::state::SemTokenEntry {
                type_: t.token_type,
                position: t.position,
                length: t.length,
            })
            .collect(),
    };
    state
        .symbols
        .sem_tokens
        .insert(uri.clone(), Arc::new(std::sync::Mutex::new(rpc_tokens)));
    state
        .docs
        .registered_uris
        .insert(uri.clone(), mc_uri.clone());

    // ★ §7.6: result_id dedup — skip recompute if mcc data unchanged.
    //   Only for initial load (not reparse), where the data comes from
    //   the stable workspace.  Reparse always updates the cache.
    let mcc_result_id = sem.result_id.clone();
    let should_skip = !is_reparse
        && mcc_result_id
            .as_ref()
            .is_some_and(|rid| state.symbols.tokens.last_result_id(&uri).as_ref() == Some(rid));

    if !should_skip && !skip_symbols {
        // Store sem_symbols for goto_definition and other features
        let rpc_symbols = crate::state::RpcSemSymbols::from(sem.symbols);
        // §7.6: record the doc version this parse reflects and bump the
        // completion content epoch (§7.3) so stale snapshots re-collect.
        state
            .symbols
            .parse_versions
            .insert(uri.clone(), state.docs.version(&uri).unwrap_or(-1));
        state
            .symbols
            .parse_revision
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        state
            .symbols
            .sem_symbols
            .insert(uri.clone(), Arc::new(std::sync::Mutex::new(rpc_symbols)));

        // Store result_id and recompute tokens
        if let Some(rid) = mcc_result_id {
            let lsp_tokens = crate::features::semtok::compute(&state, &uri).unwrap_or_default();
            state
                .symbols
                .tokens
                .store_with_result_id(uri.clone(), rid, lsp_tokens);
        }

        // Trigger semantic tokens refresh so VSCode re-requests after parse
        client.semantic_tokens_refresh().await.ok();

        // ★ §7.6: Mark affected files dirty and trigger re-parse if open
        for affected_uri_str in &sem.affected_uris {
            let affected_url = Url::parse(affected_uri_str)
                .or_else(|_| Url::from_file_path(affected_uri_str))
                .unwrap_or_else(|_| Url::parse("file:///").unwrap());
            if affected_url == uri {
                continue; // skip self
            }
            if let Ok(mut dirty) = state.symbols.sem_dirty.lock() {
                dirty.insert(affected_url.clone());
            }
        }
    }

    // Always publish diagnostics (with current version) so old errors get cleared.
    // The diagnostics vector contains results from the latest mcc parse for this document.
    // Every publish is parse ∪ ERC: remember the parse side, then merge the
    // cached ERC violations for this file so an ERC-bearing file keeps its
    // `mcc-erc` rows across reparses.
    state.erc.last_parse.insert(uri.clone(), diagnostics.clone());
    let diagnostics = state.erc.merged_for(&uri, diagnostics);
    let diag_count = diagnostics.len();
    debug!("publish_diagnostics: {diag_count} diags for {}", uri.path());
    client
        .publish_diagnostics(uri.clone(), diagnostics, state.document_version(&uri))
        .await;

    // Success — remove from pending retry set if it was there
    state.diags.pending.remove(&uri);
    info!(
        "parse_and_publish done for {}: {diag_count} diags",
        uri.path()
    );
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let mut cfg = params
            .initialization_options
            .map(ServerConfig::from_initialization_options)
            .unwrap_or_default();

        // Empty-string roots (Settings UI can persist `mcodels.projectRoot: ""`)
        // would make the project slot's cwd `""` — `chdir("")` fails with
        // ENOENT and every spawn attempt dies before exec. Degrade to None so
        // the workspace folder fallback carries the root instead.
        let project_root = cfg
            .project_root
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| {
                params
                    .workspace_folders
                    .as_ref()
                    .and_then(|f| f.first())
                    .and_then(|f| f.uri.to_file_path().ok())
            })
            .or_else(|| std::env::current_dir().ok());
        info!(
            "initialize: resolved project_root={project_root:?} (initializationOptions project_root={:?})",
            cfg.project_root
        );

        // Background task: start mcc subprocess, load project + dependencies,
        // fetch symbols, build index, signal init-done, retry pending diagnostics.
        // Multi-root (U862 leg 1): every workspace folder gets its own handle —
        // one daemon, one world, per ARCH-283 §3. A single folder (or none)
        // keeps the legacy fields: identical behavior to before, routes empty.
        let folders: Vec<PathBuf> = params
            .workspace_folders
            .as_ref()
            .map(|fs| {
                fs.iter()
                    .filter_map(|f| f.uri.to_file_path().ok())
                    .collect()
            })
            .unwrap_or_default();
        if folders.len() > 1 {
            let mut handles = self.routes.write().unwrap();
            handles.clear();
            for f in &folders {
                let h = RootHandle {
                    root: f.clone(),
                    mcc_server: Arc::new(tokio::sync::RwLock::new(Some(MccServer::new()))),
                    state: Arc::new(WorkspaceState::with_worker()),
                };
                tokio::spawn(run_server_init(
                    h.mcc_server.clone(),
                    Some(f.clone()),
                    cfg.system_root.clone(),
                    h.state.clone(),
                    self.client.clone(),
                ));
                handles.push(h);
            }
            // The legacy slot stays idle in the multi-root shape; the
            // initializeOptions root, if set, still routes it for files
            // outside every folder.
            tokio::spawn(run_server_init(
                self.mcc_server.clone(),
                project_root.clone(),
                cfg.system_root.clone(),
                self.state.clone(),
                self.client.clone(),
            ));
        } else {
            tokio::spawn(run_server_init(
                self.mcc_server.clone(),
                project_root.clone(),
                cfg.system_root.clone(),
                self.state.clone(),
                self.client.clone(),
            ));
        }

        // Parse any documents VS Code already reported as open.
        // (initialized fires before didOpen, so this list is usually empty.)
        let docs: Vec<_> = self
            .state
            .docs
            .documents
            .iter()
            .map(|e| (e.key().clone(), e.value().version))
            .collect();
        for (uri, version) in docs {
            let s = Arc::clone(&self.state);
            let mc = Arc::clone(&self.mcc_server);
            let cl = self.client.clone();
            let u = uri.clone();
            let v = version;
            self.state.project.scheduler.fire_immediately(uri, move || {
                tokio::spawn(parse_and_publish(s, mc, cl, u, Some(v)));
            });
        }

        // Trigger project index scan
        if let Some(root) = &project_root {
            let _ = self
                .state
                .project
                .index
                .send(IndexCommand::ParseAll(root.clone()));
            trace!(
                "server: project index ParseAll triggered: {}",
                root.display()
            );
        }

        // Persist the *resolved* project root (workspace-folder fallback) so that
        // execute_command's mcode.viz can locate the project manifest even when
        // the client doesn't pass initializationOptions.project_root.
        cfg.project_root = project_root.clone();
        // initializationOptions may carry a non-default debounce; the scheduler
        // was built before initialize with the default, so sync it now.
        self.state
            .project
            .scheduler
            .set_debounce_ms(cfg.diagnostics_debounce_ms);
        self.config.insert("current".to_string(), cfg);

        Ok(InitializeResult {
            server_info: None,
            offset_encoding: None,
            capabilities: Self::build_capabilities(),
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        debug!("initialized!");
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        debug!("did_open: {}", uri.path());

        // Store document and schedule parse immediately
        self.on_change_full(
            uri.clone(),
            &params.text_document.text,
            Some(params.text_document.version),
        )
        .await;

        // Notify index worker
        let mc_uri = uri_fs_path(&uri);
        let _ = self
            .state
            .project
            .index
            .send(IndexCommand::AddFile(mc_uri.clone()));

        // Explicitly load the opened file (file + its use closure) so loading is
        // triggered at open time and anchored at the workspace root, instead of
        // relying on auto_load scanning sibling files (non-project mode).
        let (route_state, route_mcc) = self.route(Path::new(&uri_fs_path(&uri)));
        let server_guard = route_mcc.read().await;
        if let Some(server) = server_guard.as_ref() {
            if server.is_connected() {
                if let Some(client) = server.client() {
                    let _rpc_guard = self.state.rpc_lock.lock().await;
                    let _ = client.load_project(&mc_uri).await;
                }
            }
        }
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        debug!("did_change: {}", params.text_document.uri.path());
        let uri = params.text_document.uri.clone();
        // Phase 2: INCREMENTAL processing
        self.on_change_incremental(
            uri.clone(),
            &params.content_changes,
            Some(params.text_document.version),
        )
        .await;
        // Notify index worker
        let mc_uri = uri_fs_path(&uri);
        let _ = self.state.project.index.send(IndexCommand::AddFile(mc_uri));
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        debug!("did_save: {}", params.text_document.uri.path());
        if let Some(text) = params.text {
            self.on_change_full(params.text_document.uri, &text, None)
                .await;
            let _ = self.client.semantic_tokens_refresh().await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        debug!("did_close: {}", params.text_document.uri.path());
        let uri = params.text_document.uri.clone();
        // Publish empty diagnostics so the closed file's entries leave the
        // Problems panel instead of lingering (VSCode keeps the last published
        // set until the server publishes a new one). Capture the version before
        // removing the document so the clear isn't dropped as stale.
        let version = self.state.document_version(&uri);
        self.client
            .publish_diagnostics(uri.clone(), Vec::new(), version)
            .await;
        // Drop the file's ERC rows too — the file is gone from the editor and
        // a reopen must not resurface violations from before it closed.
        self.state.erc.diags.remove(&uri);
        self.state.erc.last_parse.remove(&uri);
        self.state.remove_document(&uri);
        self.state.project.scheduler.remove(&uri);
        let mc_uri = uri_fs_path(&uri);
        let _ = self
            .state
            .project
            .index
            .send(IndexCommand::RemoveFile(mc_uri));
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        debug!("did_change_watched_files: {} changes", params.changes.len());
        for change in &params.changes {
            let mc_uri = uri_fs_path(&change.uri);
            match change.typ {
                FileChangeType::DELETED => {
                    let _ = self
                        .state
                        .project
                        .index
                        .send(IndexCommand::RemoveFile(mc_uri));
                    // Publish empty diagnostics so a deleted file's entries
                    // (e.g. a closed-then-deleted _scratch_*.mc) leave the
                    // Problems panel instead of lingering.
                    let version = self.state.document_version(&change.uri);
                    self.client
                        .publish_diagnostics(change.uri.clone(), Vec::new(), version)
                        .await;
                }
                FileChangeType::CREATED | FileChangeType::CHANGED => {
                    let _ = self.state.project.index.send(IndexCommand::AddFile(mc_uri));
                }
                _ => {}
            }
        }
    }

    // Phase 4: auto-completion
    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let span = tracing::debug_span!("completion", uri = %params.text_document_position.text_document.uri.path());
        let _guard = span.enter();
        // Layered completion via mcc RPC first (§8.1): authoritative P1-P5 +
        // Member layers, 300 ms budget, falls back to the local P1-P4 path
        // when the server is busy or unavailable (§8.4).
        let (route_state, route_mcc) = self.route(Path::new(&uri_fs_path(&params.text_document_position.text_document.uri)));
        let server_guard = route_mcc.read().await;
        if let Some(server) = server_guard.as_ref() {
            if let Some(rpc) = server.client() {
                if let Some(resp) = crate::features::comp::resolve_with_rpc(
                    &self.state,
                    rpc,
                    &params.text_document_position,
                )
                .await
                {
                    return Ok(Some(resp));
                }
            }
        }
        drop(server_guard);
        Ok(crate::features::comp::resolve(
            &self.state,
            &params.text_document_position,
        ))
    }

    // Phase 4: completionItem/resolve — ground documentation via mcc `show.*`
    async fn completion_resolve(&self, params: CompletionItem) -> Result<CompletionItem> {
        let server_guard = self.mcc_server.read().await;
        let Some(server) = server_guard.as_ref() else {
            return Ok(params);
        };
        let Some(rpc) = server.client() else {
            return Ok(params);
        };
        // Same bounded wait as references: a reparse holding the rpc_lock
        // must not stall the completion popup — resolve returns the plain
        // item and the user simply sees no extra documentation.
        let item = if self
            .state
            .init
            .done
            .load(std::sync::atomic::Ordering::Acquire)
        {
            match tokio::time::timeout(
                std::time::Duration::from_millis(800),
                self.state.rpc_lock.lock(),
            )
            .await
            {
                Ok(_guard) => crate::features::comp::ground_item(params, rpc).await,
                Err(_) => {
                    debug!("completion_resolve: rpc_lock timeout — plain item");
                    params
                }
            }
        } else {
            params
        };
        Ok(item)
    }

    // Phase 4.2: full document formatting
    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let uri = params.text_document.uri.clone();
        let span = tracing::debug_span!("formatting", uri = %uri.path());
        let _guard = span.enter();

        let rope = match self.state.document_rope(&uri) {
            Some(r) => r,
            None => return Ok(None),
        };

        let options = self.format_options();
        Ok(crate::features::fmt::format_document(
            &uri,
            &rope,
            Some(options),
        ))
    }

    // Phase 4.2: range formatting
    async fn range_formatting(
        &self,
        params: DocumentRangeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        let uri = params.text_document.uri.clone();
        let span = tracing::debug_span!("range_formatting", uri = %uri.path());
        let _guard = span.enter();

        let rope = match self.state.document_rope(&uri) {
            Some(r) => r,
            None => return Ok(None),
        };

        let options = self.format_options();
        Ok(crate::features::fmt::format_range(
            &uri,
            &rope,
            params.range,
            Some(options),
        ))
    }

    // Inline hints: not declared. The provider used to answer with an empty
    // list — a declared capability that never carried anything. It comes
    // back when the kernel exposes a type face to compute hints from (U738
    // leg 3).

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = params
            .text_document_position_params
            .text_document
            .uri
            .clone();
        let pos = params.text_document_position_params.position;
        let span = tracing::debug_span!("goto_definition", uri = %uri.path(), line = pos.line, col = pos.character);
        let _guard = span.enter();

        // If sem_symbols cache is missing (e.g. file was opened before mcc was
        // ready), do an on-the-fly sem call to populate it.
        // Only do this AFTER init is complete — concurrent RPC during init
        // (e.g. with Phase 2's load_project) will crash the single-threaded mcc.
        //
        // ★ Use a short timeout on rpc_lock acquisition: if parse_and_publish
        //   is holding the lock for a content-based re-parse, we don't want
        //   F12 to hang. Return None and let the user retry.
        if self.state.symbols.sem_symbols.get(&uri).is_none()
            && self
                .state
                .init
                .done
                .load(std::sync::atomic::Ordering::Acquire)
        {
            if let Some(rope) = self.state.document_rope(&uri) {
                let (route_state, route_mcc) = self.route(Path::new(&uri_fs_path(&uri)));
                let server_guard = route_mcc.read().await;
                if let Some(server) = server_guard.as_ref() {
                    if server.is_connected() {
                        let text: String = rope.to_string();
                        // Serialize with other RPC calls, but don't block forever
                        let sem_result = tokio::time::timeout(
                            std::time::Duration::from_millis(500),
                            self.state.rpc_lock.lock(),
                        )
                        .await;
                        let Ok(_rpc_guard) = sem_result else {
                            info!(
                                "goto_definition: rpc_lock timeout for {}, skipping on-the-fly sem",
                                uri.path()
                            );
                            return Ok(crate::features::gotodef::resolve(&self.state, &uri, pos));
                        };
                        if let Ok(sem) = server.sem(&uri_fs_path(&uri), Some(&text)).await {
                            let rpc_symbols = crate::state::RpcSemSymbols::from(sem.symbols);
                            info!(
                                "goto_definition: on-the-fly sem populated for {}",
                                uri.path()
                            );
                            self.state
                                .symbols
                                .sem_symbols
                                .insert(uri.clone(), Arc::new(std::sync::Mutex::new(rpc_symbols)));
                        }
                    }
                }
            }
        }

        Ok(crate::features::gotodef::resolve(&self.state, &uri, pos))
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = params.text_document_position.text_document.uri.clone();
        let pos = params.text_document_position.position;
        let include_decl = params.context.include_declaration;
        let span = tracing::debug_span!("references", uri = %uri.path(), line = pos.line, col = pos.character, include_decl);
        let _guard = span.enter();

        // Primary path: the mcc `refs` RPC answers across every loaded file.
        // Same bounded rpc_lock wait as goto_definition — if a reparse holds
        // the lock, fall through to the local path instead of hanging.
        if self
            .state
            .init
            .done
            .load(std::sync::atomic::Ordering::Acquire)
        {
            let (route_state, route_mcc) = self.route(Path::new(&uri_fs_path(&uri)));
            let server_guard = route_mcc.read().await;
            if let Some(server) = server_guard.as_ref() {
                if server.is_connected() {
                    let lock = tokio::time::timeout(
                        std::time::Duration::from_millis(800),
                        self.state.rpc_lock.lock(),
                    )
                    .await;
                    if let Ok(_rpc_guard) = lock {
                        if let Some(locations) = crate::features::refs::resolve_cross_file(
                            &self.state,
                            server,
                            &uri,
                            pos,
                            include_decl,
                        )
                        .await
                        {
                            return Ok(Some(locations));
                        }
                    } else {
                        debug!("references: rpc_lock timeout — local fallback");
                    }
                }
            }
        }

        // Fallback: current-file lapper + local tables (also covers mcc
        // answering an empty refs list).
        Ok(crate::features::refs::resolve(
            &self.state,
            &uri,
            pos,
            include_decl,
        ))
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = params.text_document.uri;
        let span = tracing::debug_span!("document_symbol", uri = %uri.path());
        let _guard = span.enter();
        let rope = match self.state.document_rope(&uri) {
            Some(r) => r,
            None => return Ok(None),
        };
        let symbols_ref = match self.state.symbols.sem_symbols.get(&uri) {
            Some(s) => s,
            None => return Ok(None),
        };
        let symbols = match symbols_ref.lock().ok() {
            Some(s) => s,
            None => return Ok(None),
        };
        let result = crate::features::docsym::document_symbols(&symbols.lapper, &rope);
        Ok(Some(DocumentSymbolResponse::Nested(result)))
    }

    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<Vec<SymbolInformation>>> {
        let span = tracing::debug_span!("workspace_symbol", query = %params.query);
        let _guard = span.enter();
        let symbols = crate::features::symbols::workspace_symbols(&self.state, &params.query);
        if symbols.is_empty() {
            Ok(None)
        } else {
            Ok(Some(symbols))
        }
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let uri = params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        let new_name = params.new_name;
        let span = tracing::debug_span!("rename", uri = %uri.path(), new_name = %new_name);
        let _guard = span.enter();

        // Primary path: the mcc `refs` RPC answers across every loaded file.
        // Same bounded rpc_lock wait as references.
        if self
            .state
            .init
            .done
            .load(std::sync::atomic::Ordering::Acquire)
        {
            let (route_state, route_mcc) = self.route(Path::new(&uri_fs_path(&uri)));
            let server_guard = route_mcc.read().await;
            if let Some(server) = server_guard.as_ref() {
                if server.is_connected() {
                    let lock = tokio::time::timeout(
                        std::time::Duration::from_millis(800),
                        self.state.rpc_lock.lock(),
                    )
                    .await;
                    if let Ok(_rpc_guard) = lock {
                        if let Some(changes) = crate::features::refs::collect_rename_edits_cross_file(
                            &self.state,
                            server,
                            &uri,
                            pos,
                            &new_name,
                        )
                        .await
                        {
                            return Ok(Some(WorkspaceEdit {
                                changes: Some(changes),
                                ..Default::default()
                            }));
                        }
                    } else {
                        debug!("rename: rpc_lock timeout — local fallback");
                    }
                }
            }
        }

        // Fallback: current-file lapper + local tables.
        let edits = crate::features::refs::collect_rename_edits(&self.state, &uri, pos, &new_name);
        Ok(edits.map(|changes| WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }))
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let span =
            tracing::debug_span!("semantic_tokens_full", uri = %params.text_document.uri.path());
        let _guard = span.enter();
        let uri = params.text_document.uri;

        if !self.current_config().semantic_tokens_enabled {
            return Ok(None);
        }

        let tokens = crate::features::semtok::compute(&self.state, &uri);
        let tokens = tokens.unwrap_or_default();
        let result_id = self.state.symbols.tokens.next_id();
        self.state
            .symbols
            .tokens
            .store(uri.clone(), result_id, tokens.clone());

        Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: Some(result_id.to_string()),
            data: tokens,
        })))
    }

    // Phase 3: semantic_tokens_full_delta handler
    async fn semantic_tokens_full_delta(
        &self,
        params: SemanticTokensDeltaParams,
    ) -> Result<Option<SemanticTokensFullDeltaResult>> {
        let span = tracing::debug_span!("semantic_tokens_full_delta", uri = %params.text_document.uri.path(), prev_id = %params.previous_result_id);
        let _guard = span.enter();
        let uri = params.text_document.uri;

        let curr = crate::features::semtok::compute(&self.state, &uri);
        let curr = curr.unwrap_or_default();

        // Try incremental: check last tokens
        let prev_tokens = self.state.symbols.tokens.get(&uri);
        let prev_id_str: String = params.previous_result_id;
        if let Some((stored_id, prev_tokens)) = prev_tokens {
            if stored_id == prev_id_str {
                // id matches, try diff
                if let Some(delta) = crate::features::semtok::compute_delta(&prev_tokens, &curr) {
                    let new_id = prev_id_str.clone();
                    self.state.symbols.tokens.store_with_result_id(
                        uri.clone(),
                        new_id.clone(),
                        curr,
                    );
                    return Ok(Some(SemanticTokensFullDeltaResult::TokensDelta(
                        tower_lsp::lsp_types::SemanticTokensDelta {
                            result_id: Some(new_id),
                            edits: delta.edits,
                        },
                    )));
                }
            }

            // fallback to full
            let new_id = self.state.symbols.tokens.next_id().to_string();
            self.state.symbols.tokens.store_with_result_id(
                uri.clone(),
                new_id.clone(),
                curr.clone(),
            );
            return Ok(Some(SemanticTokensFullDeltaResult::Tokens(
                SemanticTokens {
                    result_id: Some(new_id),
                    data: curr,
                },
            )));
        }

        // No previous data, return full
        let new_id = self.state.symbols.tokens.next_id().to_string();
        self.state
            .symbols
            .tokens
            .store_with_result_id(uri.clone(), new_id.clone(), curr.clone());
        Ok(Some(SemanticTokensFullDeltaResult::Tokens(
            SemanticTokens {
                result_id: Some(new_id),
                data: curr,
            },
        )))
    }

    async fn semantic_tokens_range(
        &self,
        params: SemanticTokensRangeParams,
    ) -> Result<Option<SemanticTokensRangeResult>> {
        debug!("semantic_tokens_range: {}", params.text_document.uri.path());
        let uri = params.text_document.uri;
        // The range request answers with the tokens of that range only —
        // it used to answer with the whole document.
        let tokens = crate::features::semtok::compute_range(&self.state, &uri, &params.range);
        let tokens = tokens.unwrap_or_default();
        Ok(Some(SemanticTokensRangeResult::Tokens(SemanticTokens {
            result_id: None,
            data: tokens,
        })))
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        debug!("did_change_configuration");
        // The client forwards the `mcodels.*` settings section. Only keys the
        // user actually set are merged — absent keys must not reset live
        // values (serde defaults would clobber the resolved roots).
        let section = params
            .settings
            .get("mcodels")
            .cloned()
            .unwrap_or(params.settings);
        let Some(obj) = section.as_object() else {
            return;
        };
        let mut merged = self
            .config
            .get("current")
            .map(|c| c.clone())
            .unwrap_or_default();
        if let Some(v) = obj.get("systemRoot").and_then(|v| v.as_str()) {
            merged.system_root = Some(PathBuf::from(v));
        }
        if let Some(v) = obj.get("projectRoot").and_then(|v| v.as_str()) {
            merged.project_root = Some(PathBuf::from(v));
        }
        if let Some(v) = obj.get("semanticTokensEnabled").and_then(|v| v.as_bool()) {
            merged.semantic_tokens_enabled = v;
        }
        if let Some(v) = obj.get("diagnosticsDebounceMs").and_then(|v| v.as_u64()) {
            merged.diagnostics_debounce_ms = v;
        }
        if let Some(v) = obj.get("formatTabSize").and_then(|v| v.as_u64()) {
            merged.format_tab_size = v.min(u32::MAX as u64) as u32;
        }
        if let Some(v) = obj.get("formatInsertFinalNewline").and_then(|v| v.as_bool()) {
            merged.format_insert_final_newline = v;
        }
        info!(
            "config updated: tabSize={} semtok={} debounce={}ms",
            merged.format_tab_size,
            merged.semantic_tokens_enabled,
            merged.diagnostics_debounce_ms
        );
        // The scheduler is built once at startup with the default debounce;
        // retune it live so diagnosticsDebounceMs takes effect without a
        // restart (pending sequence numbers stay valid).
        self.state
            .project
            .scheduler
            .set_debounce_ms(merged.diagnostics_debounce_ms);
        self.config.insert("current".to_string(), merged);
    }

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        debug!("did_change_workspace_folders: {:?}", params.event);
        // U862 leg 1 (ARCH-283 §3): each folder owns a handle — added folders
        // get their own daemon + world (spawned exactly as initialize does),
        // removed folders get their handle dropped (the daemon dies with the
        // Arc). No whole-workspace re-index, no single-root switching: the
        // legacy slot keeps serving the fallback shape it was spawned for.
        let cfg = self
            .config
            .get("current")
            .map(|c| c.system_root.clone())
            .flatten();
        let mut handles = self.routes.write().unwrap();
        for added in &params.event.added {
            let Some(root) = added.uri.to_file_path().ok() else {
                continue;
            };
            if handles.iter().any(|h| h.root == root) {
                continue;
            }
            let h = RootHandle {
                root: root.clone(),
                mcc_server: Arc::new(tokio::sync::RwLock::new(Some(MccServer::new()))),
                state: Arc::new(WorkspaceState::with_worker()),
            };
            let sys = cfg.clone();
            tokio::spawn(run_server_init(
                h.mcc_server.clone(),
                Some(root.clone()),
                sys,
                h.state.clone(),
                self.client.clone(),
            ));
            // Auto-load the folder's project dependencies once its daemon is
            // connected (the same warm-up the single-root shape ran inline).
            let mcc = h.mcc_server.clone();
            let st = h.state.clone();
            let rc = root.clone();
            tokio::spawn(async move {
                for _ in 0..50 {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    let g = mcc.read().await;
                    if let Some(server) = g.as_ref() {
                        if server.is_connected() {
                            if let Some(client) = server.client() {
                                if let Some(config) = ProjectConfig::load_from(&rc) {
                                    for lib_name in config.dependency_names() {
                                        let _ = client.lib_load(lib_name).await;
                                    }
                                    let entry = config.entry_path(&rc);
                                    let _ = client.load_project(&entry).await;
                                }
                                break;
                            }
                        }
                    }
                }
                st.init.signal_libs_loaded();
            });
            handles.push(h);
        }
        for removed in &params.event.removed {
            if let Some(root) = removed.uri.to_file_path().ok() {
                handles.retain(|h| h.root != root);
            }
        }
    }

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        debug!("execute_command: {}", params.command);

        if params.command == "mcode.buildProject" {
            return self.execute_build_project(&params).await;
        }
        if params.command == "mcode.check" {
            return self.execute_check(&params).await;
        }
        if params.command == "mcode.explain" {
            return self.execute_explain(&params).await;
        }
        if params.command != "mcode.viz" {
            return Ok(None);
        }

        // arg[0] = entry .mc file path (absolute fsPath from the TS client) — optional.
        let entry_arg = params
            .arguments
            .first()
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        // arg[1] = top module name for no-project viz — optional. When omitted,
        // mcc falls back to the first module of the entry file (usually `main`).
        let top_arg = params
            .arguments
            .get(1)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let (entry, top, libs) = match self.resolve_project_context(
            entry_arg.as_deref(),
            top_arg.as_deref(),
            false, // viz renders a single entry; never batch-parse a folder
        ) {
            Ok(t) => t,
            Err(e) => {
                return Ok(Some(serde_json::json!({
                "ok": false,
                "error": format!("mcode.viz: {e}"),
                })))
            }
        };

        // Route by the entry file's own location (U862 leg 1).
        let (_rs, route_mcc) = self.route(Path::new(&entry));
        let server_guard = route_mcc.read().await;
        let Some(server) = server_guard.as_ref() else {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.viz: mcc server not initialized",
            })));
        };
        if !server.is_connected() {
            return Ok(Some(serde_json::json!({
                "ok": false,
                "error": "mcode.viz: mcc server not connected",
            })));
        }

        info!(
            "mcode.viz: building entry={entry} top={:?} libs={:?}",
            top, libs
        );

        // Serialize with other RPC calls (mcc is single-threaded — see server/mod.rs:445).
        let _rpc_guard = self.state.rpc_lock.lock().await;
        match server.build_viz(&entry, top.as_deref(), &libs, None).await {
            Ok(html) => {
                info!("mcode.viz: ok, html_len={}", html.len());
                Ok(Some(serde_json::json!({"ok": true, "html": html})))
            }
            Err(e) => {
                warn!("mcode.viz: build failed: {e}");
                Ok(Some(
                    serde_json::json!({"ok": false, "error": e.to_string()}),
                ))
            }
        }
    }

    // Document links: not declared. The handler used to answer `None` for
    // every request — a face that never carried anything. Hover and F12
    // (goto_definition) carry the navigation instead (U738 leg 3).

    // Phase 5.1: quick fixes from the request's own diagnostics — the only
    // concrete one is "Explain E…", routed to the `mcode.explain` command.
    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let actions =
            crate::features::codeaction::resolve(&params.context.diagnostics);
        Ok(Some(actions))
    }

    // Phase 5.1: folding — purely textual (brace nesting + comment runs).
    async fn folding_range(&self, params: FoldingRangeParams) -> Result<Option<Vec<FoldingRange>>> {
        let uri = params.text_document.uri;
        let span = tracing::debug_span!("folding_range", uri = %uri.path());
        let _guard = span.enter();
        let Some(rope) = self.state.document_rope(&uri) else {
            return Ok(None);
        };
        Ok(Some(crate::features::folding::compute(&rope)))
    }

    // Phase 5.1: highlight every occurrence of the cursor symbol in this file.
    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let uri = params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        let span = tracing::debug_span!("document_highlight", uri = %uri.path());
        let _guard = span.enter();
        Ok(crate::features::highlight::resolve(&self.state, &uri, pos))
    }

    // Phase 5.1: expand-selection chains from the lapper spans.
    async fn selection_range(
        &self,
        params: SelectionRangeParams,
    ) -> Result<Option<Vec<SelectionRange>>> {
        let uri = params.text_document.uri;
        let span = tracing::debug_span!("selection_range", uri = %uri.path());
        let _guard = span.enter();
        Ok(crate::features::selrange::resolve(
            &self.state,
            &uri,
            params.positions,
        ))
    }

    // Phase 5.1: the identifier range the rename would touch, so the editor
    // shows the inline rename box instead of rejecting the gesture.
    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let uri = params.text_document.uri;
        let span = tracing::debug_span!("prepare_rename", uri = %uri.path());
        let _guard = span.enter();
        let Some(rope) = self.state.document_rope(&uri) else {
            return Ok(None);
        };
        Ok(crate::features::highlight::prepare(&rope, params.position)
            .map(|range| PrepareRenameResponse::Range(range)))
    }

    // Phase 5: hover — local resolution first (definition line + location),
    // then the show.* card appended when the symbol is one of the four named
    // kinds and mcc is reachable. Same bounded-wait contract as
    // completion_resolve: a busy server degrades to the local hover.
    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let span = tracing::debug_span!("hover");
        let _guard = span.enter();
        let (hover, subject) = crate::features::hover::resolve_with_subject(&self.state, &params);
        let uri = params.text_document_position_params.text_document.uri.clone();
        let Some(hover) = hover else {
            return Ok(None);
        };
        let Some(subject) = subject else {
            return Ok(Some(hover));
        };
        if !self.state.init.done.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(Some(hover));
        }
        let (route_state, route_mcc) = self.route(Path::new(&uri_fs_path(&uri)));
        let server_guard = route_mcc.read().await;
        let Some(server) = server_guard.as_ref() else {
            return Ok(Some(hover));
        };
        let Some(rpc) = server.client() else {
            return Ok(Some(hover));
        };
        let grounded = match tokio::time::timeout(
            std::time::Duration::from_millis(800),
            self.state.rpc_lock.lock(),
        )
        .await
        {
            Ok(_guard) => crate::features::hover::ground(hover, &subject, rpc).await,
            Err(_) => {
                debug!("hover: rpc_lock timeout — local hover only");
                hover
            }
        };
        Ok(Some(grounded))
    }
}

/// Strip a `file://` URI prefix so `build.viz` receives a plain filesystem path.
/// The TS client normally passes `Uri.fsPath` already; this is a safety net.
fn normalize_entry_path(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("file://") {
        return rest.to_string();
    }
    raw.to_string()
}
