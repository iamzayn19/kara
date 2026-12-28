//! `kara serve --stdio`: JSON-RPC 2.0 over stdin/stdout for editor clients.
//!
//! Framing: one JSON object per line. No network port is opened. All agent
//! logic stays here; the VS Code extension is only a UI.
//!
//! Nothing in this module may print to stdout except protocol messages.
//! Diagnostics go to stderr, which the extension shows in its output channel.

use crate::app::{App, Options};
use crate::models;
use crate::tui::{no_model_message, NoModel};
use kara_agent::approver::Approver;
use kara_agent::Agent;
use kara_core::permissions::{Mode, PermissionPolicy};
use kara_inference::source::{Consent, InferenceSession, SetupUi};
use kara_inference::InferenceProvider;
use kara_protocol::jsonrpc::{codes, methods, Message, RpcError};
use kara_protocol::{AgentMode, PermissionDecision, PermissionRequest, PROTOCOL_VERSION};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_util::sync::CancellationToken;

type Pending = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

#[derive(Clone)]
struct Peer {
    tx: mpsc::UnboundedSender<Message>,
    pending: Pending,
    next_id: Arc<AtomicU64>,
}

impl Peer {
    fn notify(&self, method: &str, params: Value) {
        let _ = self.tx.send(Message::notification(method, params));
    }

    fn respond(&self, id: Value, result: Result<Value, RpcError>) {
        let _ = self.tx.send(Message::response(id, result));
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (otx, orx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, otx);
        let _ = self.tx.send(Message::request(id, method, params));
        orx.await
            .unwrap_or_else(|_| Err(RpcError::new(codes::INTERNAL_ERROR, "client disconnected")))
    }

    fn log(&self, level: &str, message: impl Into<String>) {
        self.notify(
            methods::LOG,
            json!({"level": level, "message": message.into()}),
        );
    }
}

/// Asks the editor to approve actions.
struct RpcApprover {
    peer: Peer,
}

#[async_trait::async_trait]
impl Approver for RpcApprover {
    async fn decide(&self, r: &PermissionRequest) -> PermissionDecision {
        let params = serde_json::to_value(r).unwrap_or_default();
        match self.peer.request(methods::PERMISSION, params).await {
            Ok(v) => {
                let d = v.get("decision").and_then(Value::as_str).unwrap_or("deny");
                match d {
                    "allow_once" => PermissionDecision::AllowOnce,
                    "allow_session" if r.can_remember => PermissionDecision::AllowSession,
                    "allow_session" => PermissionDecision::AllowOnce,
                    _ => PermissionDecision::Deny,
                }
            }
            Err(_) => PermissionDecision::Deny,
        }
    }
}

struct ServeSession {
    app: App,
    inference: InferenceSession,
    agent: Agent,
    session_id: String,
}

struct Server {
    peer: Peer,
    session: Arc<Mutex<Option<ServeSession>>>,
    /// The workspace root, kept outside `session`: a prompt holds the
    /// session lock for its whole turn, and the editor's file requests
    /// (tree, open, search, save) must not wait for that.
    root: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
    /// The download a running models/select may be doing. Outside
    /// `session` because select_model holds that lock throughout, and
    /// models/cancel must get through.
    download_cancel: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    cancel: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    opts: Options,
}

fn invalid(msg: impl Into<String>) -> RpcError {
    RpcError::new(codes::INVALID_PARAMS, msg)
}

fn internal(e: impl std::fmt::Display) -> RpcError {
    RpcError::new(codes::INTERNAL_ERROR, format!("{e:#}"))
}

fn runtime_json(r: &InferenceSession) -> Value {
    json!({
        "available": r.provider.is_some(),
        "label": r.label,
        "provider": r.kind.as_str(),
        "id": r.local_model.as_ref().map(|s| s.id.clone()),
        "context": r.context,
        "guidance": r.guidance,
    })
}

/// Reports setup progress to the editor as `log` notifications. Consent is
/// decided by the editor before the request (never asked over stdio).
struct RpcUi {
    peer: Peer,
}

impl SetupUi for RpcUi {
    fn confirm_model_download(&self, _: &kara_inference::source::DownloadOffer) -> bool {
        false
    }
    fn confirm_runtime_install(&self, _: &kara_inference::source::RuntimeOffer) -> bool {
        false
    }
    fn progress(&self, label: &str, done: u64, total: Option<u64>) {
        let pct = total
            .filter(|t| *t > 0)
            .map(|t| format!(" ({:.0}%)", done as f64 * 100.0 / t as f64))
            .unwrap_or_default();
        self.peer.notify(
            methods::LOG,
            json!({"level": "progress", "message": format!("{label}: {done} bytes{pct}"), "label": label, "done": done, "total": total}),
        );
    }
    fn progress_done(&self, label: &str, ok: bool) {
        self.peer.log(
            if ok { "info" } else { "error" },
            format!(
                "{label}: {}",
                if ok {
                    "done (sha256 verified)"
                } else {
                    "failed"
                }
            ),
        );
    }
    fn notice(&self, message: &str) {
        self.peer.log("info", message.to_string());
    }
}

impl Server {
    async fn handle(self: Arc<Self>, id: Value, method: String, params: Value) {
        let result = match method.as_str() {
            methods::INITIALIZE => self.initialize(params).await,
            methods::PROMPT => {
                // Long-running: respond when the turn ends.
                let me = self.clone();
                tokio::spawn(async move {
                    let r = me.prompt(params).await;
                    me.peer.respond(id, r);
                });
                return;
            }
            methods::CANCEL => {
                if let Some(t) = self.cancel.lock().unwrap().as_ref() {
                    t.cancel();
                }
                Ok(json!({"cancelled": true}))
            }
            methods::STATUS => self.status().await,
            methods::CHANGES => self.changes().await,
            methods::UNDO => self.undo().await,
            methods::COMMAND => self.command(params).await,
            methods::NEW_SESSION => self.new_session().await,
            methods::LIST_SESSIONS => self.list_sessions().await,
            methods::RESUME_SESSION => self.resume_session(params).await,
            methods::DOCTOR => self.doctor().await,
            methods::MODELS => self.models().await,
            methods::FS_LIST => self.fs_list(params).await,
            methods::FS_READ => self.fs_read(params).await,
            methods::FS_SEARCH => self.fs_search(params).await,
            methods::FS_WRITE => self.fs_write(params).await,
            methods::FS_FILES => self.fs_files().await,
            methods::FS_CREATE => self.fs_create(params).await,
            methods::FS_RENAME => self.fs_rename(params).await,
            methods::FS_TRASH => self.fs_trash(params).await,
            methods::GIT_INFO => self.git_info().await,
            methods::CANCEL_DOWNLOAD => {
                let cancelled = match self.download_cancel.lock().unwrap().as_ref() {
                    Some(t) => {
                        t.cancel();
                        true
                    }
                    None => false,
                };
                Ok(json!({ "cancelled": cancelled }))
            }
            methods::SELECT_MODEL => {
                let me = self.clone();
                tokio::spawn(async move {
                    let r = me.select_model(params).await;
                    me.peer.respond(id, r);
                });
                return;
            }
            methods::SHUTDOWN => {
                self.stop_runtime().await;
                self.peer.respond(id, Ok(json!(null)));
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                std::process::exit(0);
            }
            other => Err(RpcError::new(
                codes::METHOD_NOT_FOUND,
                format!("unknown method {other}"),
            )),
        };
        self.peer.respond(id, result);
    }

    /// Stops the turn in progress, then the model runtime. A turn holds the
    /// session lock, so it must be cancelled first, and one that won't stop
    /// must not keep gigabytes of model loaded after the editor has gone.
    async fn stop_runtime(&self) {
        if let Some(t) = self.cancel.lock().unwrap().as_ref() {
            t.cancel();
        }
        let wait = std::time::Duration::from_secs(3);
        if let Ok(mut guard) = tokio::time::timeout(wait, self.session.lock()).await {
            if let Some(s) = guard.as_mut() {
                s.inference.shutdown().await;
            }
        }
        kara_inference::local::stop_all_runtimes();
    }

    async fn initialize(&self, params: Value) -> Result<Value, RpcError> {
        let mut opts = self.opts.clone();
        if let Some(ws) = params.get("workspace").and_then(Value::as_str) {
            opts.dir = Some(ws.into());
        }
        // Comes from the editor's user-scoped setting (workspace settings
        // cannot provide it); an empty value keeps the user config.
        if let Some(p) = params
            .get("permissionsMode")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        {
            opts.permissions = Some(p.to_string());
        }
        for (key, slot) in [
            ("inferenceProvider", &mut opts.provider),
            ("model", &mut opts.model),
        ] {
            if let Some(v) = params
                .get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                *slot = Some(v.to_string());
            }
        }
        let app = App::load(&opts).map_err(internal)?;
        for w in &app.warnings {
            self.peer.log("warning", w.clone());
        }
        let _ = app.refresh_index_in_background();
        // Never download without explicit consent from the editor UI.
        let ui = RpcUi {
            peer: self.peer.clone(),
        };
        let runtime = match models::start_inference(&app, Consent::Never, None, &ui, None).await {
            Ok(r) => r,
            Err(e) => {
                self.peer.log("warning", format!("{e:#}"));
                InferenceSession::none(format!("{e:#}"))
            }
        };
        let session_id = app
            .sessions
            .create(&app.root, &runtime.label)
            .map_err(internal)?;
        let agent = self.build_agent(&app, &runtime, &session_id)?;
        let reply = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "karaVersion": kara_core::VERSION,
            "workspace": app.root,
            "session": session_id,
            "permissionsMode": app.config.permissions.mode.as_str(),
            "model": runtime_json(&runtime),
            "commands": crate::commands::COMMANDS.iter().map(|(n, d)| json!({"name": n, "description": d})).collect::<Vec<_>>(),
        });
        let mut guard = self.session.lock().await;
        if let Some(old) = guard.as_mut() {
            old.inference.shutdown().await;
        }
        *self.root.lock().unwrap() = Some(app.root.clone());
        *guard = Some(ServeSession {
            app,
            inference: runtime,
            agent,
            session_id,
        });
        Ok(reply)
    }

    fn build_agent(
        &self,
        app: &App,
        runtime: &InferenceSession,
        session_id: &str,
    ) -> Result<Agent, RpcError> {
        let ctx = app.tool_context(session_id).map_err(internal)?;
        let provider: Arc<dyn InferenceProvider> = match &runtime.provider {
            Some(p) => p.clone(),
            None => Arc::new(NoModel(no_model_message())),
        };
        let peer = self.peer.clone();
        Ok(Agent::new(
            provider,
            ctx,
            PermissionPolicy::new(app.config.permissions.mode),
            Arc::new(RpcApprover {
                peer: self.peer.clone(),
            }),
            Arc::new(move |e| {
                peer.notify(methods::EVENT, serde_json::to_value(&e).unwrap_or_default())
            }),
            app.agent_settings(runtime.context),
        ))
    }

    async fn prompt(&self, params: Value) -> Result<Value, RpcError> {
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let mode = match params
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("execute")
        {
            "plan" => AgentMode::Plan,
            "review" => AgentMode::Review,
            _ => AgentMode::Execute,
        };
        let approve = params
            .get("approvePlan")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut task = text.clone();
        if let Some(ctx) = params.get("context") {
            task.push_str(&format_editor_context(ctx));
        }
        if task.is_empty() && mode != AgentMode::Review && !approve {
            return Err(invalid("`text` is required"));
        }
        let mut guard = self
            .session
            .try_lock()
            .map_err(|_| RpcError::new(codes::BUSY, "Kara is already working on a task"))?;
        let s = guard
            .as_mut()
            .ok_or_else(|| invalid("call initialize first"))?;
        if s.inference.provider.is_none() {
            return Err(RpcError::new(
                codes::MODEL_UNAVAILABLE,
                s.inference
                    .guidance
                    .clone()
                    .unwrap_or_else(no_model_message),
            ));
        }
        let token = CancellationToken::new();
        s.agent.ctx.cancel = token.clone();
        *self.cancel.lock().unwrap() = Some(token);
        let started = kara_core::now_rfc3339();
        let result = if approve {
            match s.agent.approve_plan().await {
                Some(r) => r,
                None => return Err(invalid("no plan is awaiting approval")),
            }
        } else {
            let task = if task.is_empty() {
                "Review my current diff.".to_string()
            } else {
                task
            };
            s.agent.run_turn(&task, mode).await
        };
        *self.cancel.lock().unwrap() = None;
        let rec = kara_agent::session::TurnRecord {
            turn: result.turn_id,
            task: text.chars().take(2000).collect(),
            mode: format!("{:?}", result.mode).to_lowercase(),
            outcome: format!("{:?}", result.outcome).to_lowercase(),
            summary: result.summary.chars().take(4000).collect(),
            changed_files: result.changed_files.clone(),
            prompt_tokens: result.stats.usage.prompt_tokens,
            completion_tokens: result.stats.usage.completion_tokens,
            started,
            finished: kara_core::now_rfc3339(),
        };
        let _ = s.app.sessions.record_turn(&s.session_id, &rec);
        let (state, history) = s.agent.snapshot();
        let _ = s.app.sessions.save_state(&s.session_id, &state, &history);
        serde_json::to_value(&result).map_err(internal)
    }

    async fn status(&self) -> Result<Value, RpcError> {
        let guard = self
            .session
            .try_lock()
            .map_err(|_| RpcError::new(codes::BUSY, "busy"))?;
        let s = guard
            .as_ref()
            .ok_or_else(|| invalid("call initialize first"))?;
        let index = s.app.index.stats().ok();
        Ok(json!({
            "workspace": s.app.root,
            "session": s.session_id,
            "model": runtime_json(&s.inference),
            "permissionsMode": s.agent.policy.mode.as_str(),
            "pendingPlan": s.agent.pending_plan().map(|(t, p)| json!({"task": t, "plan": p})),
            "task": s.agent.state.task,
            "plan": s.agent.state.plan,
            "filesRead": s.agent.state.files_read,
            "filesChanged": s.agent.state.files_changed,
            "context": {"historyTokens": s.agent.history_tokens(), "window": s.agent.settings.context_window},
            "usage": s.agent.total_usage,
            "index": index,
        }))
    }

    async fn changes(&self) -> Result<Value, RpcError> {
        let guard = self
            .session
            .try_lock()
            .map_err(|_| RpcError::new(codes::BUSY, "busy"))?;
        let s = guard
            .as_ref()
            .ok_or_else(|| invalid("call initialize first"))?;
        let j = s.agent.ctx.journal();
        let root = &s.app.root;
        let mut files = Vec::new();
        for path in j.kara_changed_paths() {
            let before_bytes = j.original_content(&path).flatten();
            let after_bytes = std::fs::read(root.join(&path)).ok();
            let binary = before_bytes
                .as_deref()
                .map(kara_context::looks_binary)
                .unwrap_or(false)
                || after_bytes
                    .as_deref()
                    .map(kara_context::looks_binary)
                    .unwrap_or(false);
            if binary {
                files.push(json!({"path": path, "binary": true, "before": null, "after": null, "diff": ""}));
                continue;
            }
            let before = before_bytes.map(|b| String::from_utf8_lossy(&b).into_owned());
            let after = after_bytes.map(|b| String::from_utf8_lossy(&b).into_owned());
            let diff = kara_tools::patch::unified_diff(
                &path,
                before.as_deref().unwrap_or(""),
                after.as_deref().unwrap_or(""),
            );
            files.push(json!({"path": path, "before": before, "after": after, "diff": diff}));
        }
        let user: Vec<String> = kara_context::git::dirty_paths(root)
            .into_iter()
            .filter(|p| !j.kara_changed_paths().contains(p))
            .collect();
        Ok(json!({"kara": files, "user": user}))
    }

    async fn undo(&self) -> Result<Value, RpcError> {
        let guard = self
            .session
            .try_lock()
            .map_err(|_| RpcError::new(codes::BUSY, "busy"))?;
        let s = guard
            .as_ref()
            .ok_or_else(|| invalid("call initialize first"))?;
        let report = s.agent.ctx.journal().undo(None).map_err(internal)?;
        serde_json::to_value(report).map_err(internal)
    }

    async fn new_session(&self) -> Result<Value, RpcError> {
        let mut guard = self
            .session
            .try_lock()
            .map_err(|_| RpcError::new(codes::BUSY, "busy"))?;
        let s = guard
            .as_mut()
            .ok_or_else(|| invalid("call initialize first"))?;
        let id = s
            .app
            .sessions
            .create(&s.app.root, &s.inference.label)
            .map_err(internal)?;
        let agent = self.build_agent(&s.app, &s.inference, &id)?;
        s.agent = agent;
        s.session_id = id.clone();
        Ok(json!({"session": id}))
    }

    /// Recent sessions for the current workspace, newest first.
    async fn list_sessions(&self) -> Result<Value, RpcError> {
        let guard = self
            .session
            .try_lock()
            .map_err(|_| RpcError::new(codes::BUSY, "busy"))?;
        let s = guard
            .as_ref()
            .ok_or_else(|| invalid("call initialize first"))?;
        let list = s
            .app
            .sessions
            .list(Some(&s.app.root), 50)
            .map_err(internal)?;
        Ok(json!({
            "current": s.session_id,
            "sessions": list.into_iter().map(|i| json!({
                "id": i.id,
                "updated": i.updated,
                "model": i.model,
                "title": i.title,
                "turns": i.turns,
            })).collect::<Vec<_>>(),
        }))
    }

    /// Switch the live session to a previously saved one, restoring its
    /// conversation state. `{id}`.
    async fn resume_session(&self, params: Value) -> Result<Value, RpcError> {
        let id = params
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("id is required"))?
            .to_string();
        let mut guard = self
            .session
            .try_lock()
            .map_err(|_| RpcError::new(codes::BUSY, "busy"))?;
        let s = guard
            .as_mut()
            .ok_or_else(|| invalid("call initialize first"))?;
        let mut agent = self.build_agent(&s.app, &s.inference, &id)?;
        if let Some((state, history)) = s.app.sessions.load_state(&id).map_err(internal)? {
            agent.restore(state, history);
        }
        s.agent = agent;
        s.session_id = id.clone();
        Ok(json!({"session": id}))
    }

    async fn command(&self, params: Value) -> Result<Value, RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_start_matches('/')
            .to_string();
        let arg = params
            .get("args")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut guard = self
            .session
            .try_lock()
            .map_err(|_| RpcError::new(codes::BUSY, "busy"))?;
        let s = guard
            .as_mut()
            .ok_or_else(|| invalid("call initialize first"))?;
        match name.as_str() {
            "clear" => {
                s.agent.clear();
                Ok(json!({"text": "Conversation cleared."}))
            }
            "compact" => {
                let (a, b) = s.agent.compact_history();
                Ok(json!({"text": format!("Conversation compacted: ~{a} -> ~{b} tokens.")}))
            }
            "permissions" => {
                if !arg.is_empty() {
                    let p = Mode::parse(&arg)
                        .ok_or_else(|| invalid("mode must be ask, workspace or full"))?;
                    s.agent.policy.set_mode(p);
                }
                let rows: Vec<Value> = s
                    .agent
                    .policy
                    .table()
                    .into_iter()
                    .map(|(k, d, g)| json!({"kind": k.label(), "decision": format!("{d:?}").to_lowercase(), "sessionGrant": g, "hardBoundary": k.is_hard_boundary()}))
                    .collect();
                Ok(json!({"permissionsMode": s.agent.policy.mode.as_str(), "rows": rows}))
            }
            "revert" => {
                s.agent.ctx.journal().revert_path(&arg).map_err(internal)?;
                Ok(json!({"reverted": arg}))
            }
            "privacy" => Ok(
                serde_json::to_value(kara_core::privacy::PrivacyReport::from_config(
                    &s.app.config,
                ))
                .map_err(internal)?,
            ),
            "matrix" => {
                let stats = s.app.index.stats().ok();
                let tools: Vec<&str> = s.agent.tools().iter().map(|t| t.name()).collect();
                Ok(json!({
                    "repository": stats,
                    "filesRead": s.agent.state.files_read,
                    "filesChanged": s.agent.state.files_changed,
                    "model": runtime_json(&s.inference),
                    "context": {"historyTokens": s.agent.history_tokens(), "window": s.agent.settings.context_window},
                    "tools": tools,
                    "task": s.agent.state.task,
                    "plan": s.agent.state.plan,
                    "state": if s.agent.pending_plan().is_some() { "awaiting plan approval" } else { "idle" },
                }))
            }
            other => Err(invalid(format!(
                "unsupported command `{other}` over RPC; send natural language via session/prompt"
            ))),
        }
    }

    async fn doctor(&self) -> Result<Value, RpcError> {
        let (config, paths, registry) = self.local_context().await?;
        let locations = json!({
            "config": paths.config_file(),
            "data": paths.data_dir,
            "logs": paths.logs_dir(),
        });
        let status = tokio::task::spawn_blocking(move || {
            kara_inference::local::status(&config, &paths, &registry)
        })
        .await
        .map_err(internal)?;
        Ok(json!({
            "hardware": status.hardware,
            "budget": status.memory_budget,
            "recommendation": status.recommendation,
            "localRuntime": status.runtime,
            "guidance": status.recommendation.model.is_none().then(kara_inference::source::remote_options),
            "paths": locations,
        }))
    }

    /// Resolve a client-given relative path against the workspace root,
    /// refusing anything that would land outside it (`..` escapes, or an
    /// absolute path elsewhere). Used only by the read-only fs/* methods
    /// below — the agent's own file tools go through ToolContext/Workspace
    /// instead, with their own permission checks; this is the editor's
    /// file explorer browsing a project the user already opened on
    /// purpose, a different trust boundary.
    /// A path that doesn't exist yet: its parent must already exist inside
    /// the workspace (checked like safe_join) and its last component must be
    /// a plain name, so nothing can be created outside via `..` or links.
    fn safe_new_path(root: &std::path::Path, rel: &str) -> Result<std::path::PathBuf, RpcError> {
        let rel = rel.trim_end_matches('/');
        let (parent, name) = match rel.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", rel),
        };
        if name.is_empty() || name == "." || name == ".." || name.contains(['\\', ':']) {
            return Err(invalid(format!("not a valid name: {name:?}")));
        }
        let dir = Self::safe_join(root, parent)?;
        if !dir.is_dir() {
            return Err(invalid(format!("{parent} is not a folder")));
        }
        let target = dir.join(name);
        if target.symlink_metadata().is_ok() {
            return Err(invalid(format!("{rel} already exists")));
        }
        Ok(target)
    }

    fn safe_join(root: &std::path::Path, rel: &str) -> Result<std::path::PathBuf, RpcError> {
        let candidate = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let canon = candidate
            .canonicalize()
            .map_err(|e| invalid(format!("{rel}: {e}")))?;
        let root_canon = root.canonicalize().map_err(internal)?;
        if !canon.starts_with(&root_canon) {
            return Err(invalid("path escapes the workspace"));
        }
        Ok(canon)
    }

    /// Immediate children of a directory only (never a recursive walk —
    /// confirmed by actually running an earlier version of this app that
    /// a full-tree scan of a real project is real, sustained CPU, not a
    /// theoretical risk). Gitignore-aware via the same `ignore` crate the
    /// repo indexer uses, so `.git`, `target`, `node_modules` etc. stay
    /// out exactly as they do there.
    fn workspace_root(&self) -> Result<std::path::PathBuf, RpcError> {
        self.root
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| invalid("call initialize first"))
    }

    async fn fs_list(&self, params: Value) -> Result<Value, RpcError> {
        let rel = params.get("path").and_then(Value::as_str).unwrap_or("");
        let root = self.workspace_root()?;
        let dir = Self::safe_join(&root, rel)?;
        if !dir.is_dir() {
            return Err(invalid("not a directory"));
        }
        tokio::task::spawn_blocking(move || {
            let mut entries = Vec::new();
            for entry in ignore::WalkBuilder::new(&dir)
                .max_depth(Some(1))
                .hidden(false)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .build()
                .flatten()
            {
                if entry.path() == dir || entry.file_name() == ".git" {
                    continue;
                }
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                let rel = entry.path().strip_prefix(&root).unwrap_or(entry.path());
                entries.push(json!({
                    "name": entry.file_name().to_string_lossy(),
                    "path": rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/"),
                    "isDir": is_dir,
                }));
            }
            entries.sort_by(|a: &Value, b: &Value| {
                let ad = a["isDir"].as_bool().unwrap_or(false);
                let bd = b["isDir"].as_bool().unwrap_or(false);
                bd.cmp(&ad).then_with(|| {
                    a["name"]
                        .as_str()
                        .unwrap_or("")
                        .to_lowercase()
                        .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
                })
            });
            Ok(json!({ "entries": entries }))
        })
        .await
        .map_err(internal)?
    }

    /// One file's content for the editor's viewer — capped and
    /// binary-checked, not a structured tool call; same trust-boundary
    /// note as fs_list.
    /// Every file in the project (gitignore-aware, sorted, relative paths)
    /// for the desktop app's quick open; matching happens client-side so
    /// typing doesn't round-trip.
    async fn fs_files(&self) -> Result<Value, RpcError> {
        const LIMIT: usize = 20_000;
        let root = self.workspace_root()?;
        let (files, truncated) =
            tokio::task::spawn_blocking(move || kara_context::search::find_files(&root, "", LIMIT))
                .await
                .map_err(internal)?;
        Ok(json!({ "files": files, "truncated": truncated }))
    }

    /// Project-wide text search for the desktop app's search panel. Literal
    /// and case-insensitive by default, like an editor's find-in-files.
    async fn fs_search(&self, params: Value) -> Result<Value, RpcError> {
        let query = params
            .get("query")
            .and_then(Value::as_str)
            .filter(|q| !q.is_empty())
            .ok_or_else(|| invalid("query is required"))?
            .to_string();
        let flag = |k: &str| params.get(k).and_then(Value::as_bool).unwrap_or(false);
        let opts = kara_context::search::GrepOptions {
            regex: flag("regex"),
            case_insensitive: !flag("caseSensitive"),
            whole_word: flag("wholeWord"),
            max_matches: 500,
            ..Default::default()
        };
        let root = self.workspace_root()?;
        let result =
            tokio::task::spawn_blocking(move || kara_context::search::grep(&root, &query, &opts))
                .await
                .map_err(internal)?
                .map_err(|e| invalid(format!("invalid pattern: {e}")))?;
        Ok(json!(result))
    }

    async fn fs_read(&self, params: Value) -> Result<Value, RpcError> {
        const MAX_BYTES: usize = 2_000_000;
        let rel = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("path is required"))?;
        let root = self.workspace_root()?;
        let file = Self::safe_join(&root, rel)?;
        if !file.is_file() {
            return Err(invalid("not a file"));
        }
        // Read at most one byte past the cap: opening a multi-GB log in the
        // editor must not pull the whole file into memory.
        let mut bytes = Vec::new();
        {
            use tokio::io::AsyncReadExt;
            let f = tokio::fs::File::open(&file).await.map_err(internal)?;
            f.take(MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(internal)?;
        }
        let truncated = bytes.len() > MAX_BYTES;
        bytes.truncate(MAX_BYTES);
        // Only a complete read can be saved back, so only it gets a version.
        let version = (!truncated).then(|| Self::content_version(&bytes));
        if kara_context::looks_binary(&bytes) {
            return Ok(
                json!({ "binary": true, "content": null, "truncated": truncated, "version": version }),
            );
        }
        // Not UTF-8 (e.g. Latin-1): shown with replacement characters, so
        // saving that text back would corrupt the file. Editors open it
        // read-only. (A truncated read can end mid-character; it's
        // read-only anyway.)
        let utf8 = truncated || std::str::from_utf8(&bytes).is_ok();
        Ok(json!({
            "binary": false,
            "utf8": utf8,
            "content": String::from_utf8_lossy(&bytes),
            "truncated": truncated,
            "version": version,
        }))
    }

    /// Change-detection fingerprint of a file's bytes. A content hash rather
    /// than mtime: two writes inside the same timestamp tick would otherwise
    /// look identical.
    fn content_version(bytes: &[u8]) -> String {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h);
        format!("{:016x}-{}", h.finish(), bytes.len())
    }

    /// Save from the desktop editor. Only overwrites existing files, and
    /// refuses if the file changed on disk since the editor read it
    /// (`expectedVersion`, from fs/read), so a save can't silently clobber an edit Kara
    /// made in the meantime.
    /// New empty file or folder from the desktop file tree. Never overwrites.
    async fn fs_create(&self, params: Value) -> Result<Value, RpcError> {
        let rel = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("path is required"))?;
        let dir = params.get("kind").and_then(Value::as_str) == Some("dir");
        let target = Self::safe_new_path(&self.workspace_root()?, rel)?;
        if dir {
            tokio::fs::create_dir(&target).await.map_err(internal)?;
        } else {
            // create_new: fails rather than truncating if it appeared meanwhile.
            tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .await
                .map_err(internal)?;
        }
        Ok(json!({ "path": rel.trim_end_matches('/') }))
    }

    /// Branch, short HEAD and changed-file count for the desktop status bar.
    /// Reads only the root, like the fs methods, so it answers mid-turn.
    async fn git_info(&self) -> Result<Value, RpcError> {
        let root = self.workspace_root()?;
        tokio::task::spawn_blocking(move || {
            use kara_context::git;
            if !git::is_repo(&root) {
                return json!({ "repo": false });
            }
            json!({
                "repo": true,
                // rev-parse --abbrev-ref prints "HEAD" when detached.
                "branch": git::branch(&root).filter(|b| b != "HEAD"),
                "head": git::head(&root).map(|h| h.chars().take(7).collect::<String>()),
                "changed": git::dirty_paths(&root).len(),
            })
        })
        .await
        .map_err(internal)
    }

    /// Move a file or folder to the OS trash (Trash, Recycle Bin,
    /// freedesktop trash): deleting from the file tree stays recoverable.
    async fn fs_trash(&self, params: Value) -> Result<Value, RpcError> {
        let rel = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("path is required"))?
            .trim_end_matches('/')
            .to_string();
        let root = self.workspace_root()?;
        // As in fs_rename: resolve the parent so a symlink is trashed
        // itself, not whatever it points to.
        let (parent, name) = rel.rsplit_once('/').unwrap_or(("", rel.as_str()));
        if name.is_empty() || name == "." || name == ".." {
            return Err(invalid("can't delete the workspace itself"));
        }
        let target = Self::safe_join(&root, parent)?.join(name);
        if target.symlink_metadata().is_err() {
            return Err(invalid(format!("{rel} doesn't exist")));
        }
        tokio::task::spawn_blocking(move || {
            #[allow(unused_mut)]
            let mut ctx = trash::TrashContext::default();
            // The crate's macOS default scripts Finder through osascript,
            // which needs an Automation permission prompt; the file
            // manager API moves to the Trash directly.
            #[cfg(target_os = "macos")]
            {
                use trash::macos::{DeleteMethod, TrashContextExtMacos};
                ctx.set_delete_method(DeleteMethod::NsFileManager);
            }
            ctx.delete(&target)
        })
        .await
        .map_err(internal)?
        .map_err(|e| invalid(format!("couldn't move {rel} to the trash: {e}")))?;
        Ok(json!({ "path": rel }))
    }

    /// Rename or move within the workspace. Never replaces an existing path.
    async fn fs_rename(&self, params: Value) -> Result<Value, RpcError> {
        let get = |k: &str| {
            params
                .get(k)
                .and_then(Value::as_str)
                .ok_or_else(|| invalid(format!("{k} is required")))
        };
        let (from, to) = (get("from")?, get("to")?);
        let root = self.workspace_root()?;
        // Resolve the parent, not the entry itself: canonicalizing a
        // symlink would rename the file it points to instead of the link.
        let from = from.trim_end_matches('/');
        let (parent, name) = from.rsplit_once('/').unwrap_or(("", from));
        if name.is_empty() || name == "." || name == ".." {
            return Err(invalid("can't rename the workspace itself"));
        }
        let source = Self::safe_join(&root, parent)?.join(name);
        if source.symlink_metadata().is_err() {
            return Err(invalid(format!("{from} doesn't exist")));
        }
        let target = Self::safe_new_path(&root, to)?;
        tokio::fs::rename(&source, &target)
            .await
            .map_err(internal)?;
        Ok(json!({ "path": to.trim_end_matches('/') }))
    }

    async fn fs_write(&self, params: Value) -> Result<Value, RpcError> {
        let rel = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("path is required"))?;
        let content = params
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("content is required"))?;
        let root = self.workspace_root()?;
        let file = Self::safe_join(&root, rel)?;
        if !file.is_file() {
            return Err(invalid("not a file"));
        }
        if let Some(expected) = params.get("expectedVersion").and_then(Value::as_str) {
            let current = tokio::fs::read(&file).await.map_err(internal)?;
            if Self::content_version(&current) != expected {
                return Err(RpcError::new(
                    -32001,
                    format!("{rel} changed on disk since it was opened; reopen it before saving"),
                ));
            }
        }
        tokio::fs::write(&file, content).await.map_err(internal)?;
        Ok(json!({ "version": Self::content_version(content.as_bytes()) }))
    }

    async fn local_context(
        &self,
    ) -> Result<
        (
            kara_core::Config,
            kara_core::KaraPaths,
            kara_inference::local::registry::Registry,
        ),
        RpcError,
    > {
        let guard = self.session.lock().await;
        let s = guard
            .as_ref()
            .ok_or_else(|| invalid("call initialize first"))?;
        Ok((
            s.app.config.clone(),
            s.app.paths.clone(),
            s.app.models.clone(),
        ))
    }

    async fn models(&self) -> Result<Value, RpcError> {
        let (_, paths, registry) = self.local_context().await?;
        let (entries, summary) =
            tokio::task::spawn_blocking(move || kara_inference::local::catalog(&paths, &registry))
                .await
                .map_err(internal)?;
        let list: Vec<Value> = entries
            .iter()
            .map(|e| {
                let m = &e.spec;
                json!({
                    "id": m.id, "name": m.name, "quantization": m.quantization, "sizeBytes": m.size_bytes,
                    "license": m.license, "source": m.source_url(), "revision": m.revision,
                    "installed": e.installed, "fits": e.fits, "reason": e.reason,
                    "memoryNeeded": e.memory_needed, "recommended": e.recommended,
                })
            })
            .collect();
        Ok(json!({"models": list, "summary": summary}))
    }

    async fn select_model(&self, params: Value) -> Result<Value, RpcError> {
        let id = params
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        let download = params
            .get("download")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut guard = self.session.lock().await;
        let s = guard
            .as_mut()
            .ok_or_else(|| invalid("call initialize first"))?;
        s.inference.shutdown().await;
        self.peer.log(
            "info",
            format!(
                "starting model {id}{}",
                if download {
                    " (downloading if needed)"
                } else {
                    ""
                }
            ),
        );
        let consent = if download {
            Consent::Granted
        } else {
            Consent::Never
        };
        let ui = RpcUi {
            peer: self.peer.clone(),
        };
        let token = CancellationToken::new();
        *self.download_cancel.lock().unwrap() = Some(token.clone());
        let runtime = models::start_inference(&s.app, consent, Some(&id), &ui, Some(&token)).await;
        *self.download_cancel.lock().unwrap() = None;
        let runtime =
            runtime.map_err(|e| RpcError::new(codes::MODEL_UNAVAILABLE, format!("{e:#}")))?;
        let provider: Arc<dyn InferenceProvider> = match &runtime.provider {
            Some(p) => p.clone(),
            None => Arc::new(NoModel(no_model_message())),
        };
        s.agent.set_provider(provider);
        let reply = runtime_json(&runtime);
        s.inference = runtime;
        Ok(reply)
    }
}

/// Render editor context (selection, file, diagnostics) into the task.
fn format_editor_context(ctx: &Value) -> String {
    let mut s = String::new();
    if let Some(file) = ctx.get("file").and_then(Value::as_str) {
        s.push_str(&format!("\n\nCurrent file in the editor: {file}"));
    }
    if let Some(sel) = ctx.get("selection") {
        if let Some(text) = sel
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.trim().is_empty())
        {
            let start = sel.get("startLine").and_then(Value::as_u64).unwrap_or(0);
            let end = sel.get("endLine").and_then(Value::as_u64).unwrap_or(0);
            let clipped: String = text.chars().take(12_000).collect();
            s.push_str(&format!(
                "\nSelected code (lines {start}-{end}):\n```\n{clipped}\n```"
            ));
        }
    }
    if let Some(diags) = ctx.get("diagnostics").and_then(Value::as_array) {
        if !diags.is_empty() {
            s.push_str("\nEditor diagnostics:\n");
            for d in diags.iter().take(30) {
                s.push_str(&format!(
                    "- {}:{}: {}: {}\n",
                    d.get("file").and_then(Value::as_str).unwrap_or(""),
                    d.get("line").and_then(Value::as_u64).unwrap_or(0),
                    d.get("severity").and_then(Value::as_str).unwrap_or("error"),
                    d.get("message").and_then(Value::as_str).unwrap_or("")
                ));
            }
        }
    }
    s
}

pub fn serve_stdio(rt: &tokio::runtime::Runtime, opts: &Options) -> anyhow::Result<i32> {
    rt.block_on(async {
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let writer = tokio::spawn(async move {
            let mut out = tokio::io::stdout();
            while let Some(m) = rx.recv().await {
                if out.write_all(m.encode_line().as_bytes()).await.is_err() {
                    break;
                }
                let _ = out.flush().await;
            }
        });
        let peer = Peer {
            tx,
            pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
        };
        let server = Arc::new(Server {
            peer: peer.clone(),
            session: Arc::new(Mutex::new(None)),
            root: Arc::new(std::sync::Mutex::new(None)),
            download_cancel: Arc::new(std::sync::Mutex::new(None)),
            cancel: Arc::new(std::sync::Mutex::new(None)),
            opts: opts.clone(),
        });
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            match Message::decode(&line) {
                Ok(Message::Request { id, method, params }) => {
                    let s = server.clone();
                    tokio::spawn(s.handle(id, method, params));
                }
                Ok(Message::Notification { method, .. }) => {
                    if method == methods::CANCEL {
                        if let Some(t) = server.cancel.lock().unwrap().as_ref() {
                            t.cancel();
                        }
                    }
                }
                Ok(Message::Response { id, result }) => {
                    if let Some(n) = id.as_u64() {
                        if let Some(tx) = peer.pending.lock().unwrap().remove(&n) {
                            let _ = tx.send(result);
                        }
                    }
                }
                Err(e) => peer.respond(Value::Null, Err(e)),
            }
        }
        // stdin closed: the editor went away. Stop the model runtime.
        server.stop_runtime().await;
        drop(peer);
        drop(server);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), writer).await;
        Ok(0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_join_allows_paths_inside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.ts"), "x").unwrap();
        let got = Server::safe_join(dir.path(), "src/a.ts").unwrap();
        assert_eq!(got, dir.path().join("src/a.ts").canonicalize().unwrap());
        // Empty path means the root itself.
        assert_eq!(
            Server::safe_join(dir.path(), "").unwrap(),
            dir.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn safe_join_refuses_escaping_the_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("inside")).unwrap();
        // A real file one level above the workspace root (`inside`), via `..`.
        let outside = dir.path().join("kara-safe-join-test-victim");
        std::fs::write(&outside, "secret").unwrap();
        let root = dir.path().join("inside");
        let err = Server::safe_join(&root, "../kara-safe-join-test-victim").unwrap_err();
        assert!(err.message.contains("escapes"), "{}", err.message);
    }

    #[test]
    fn editor_context_is_rendered() {
        let s = format_editor_context(&json!({
            "file": "src/a.ts",
            "selection": {"text": "const x = 1;", "startLine": 3, "endLine": 3},
            "diagnostics": [{"file": "src/a.ts", "line": 3, "severity": "error", "message": "x is unused"}]
        }));
        assert!(s.contains("src/a.ts"));
        assert!(s.contains("lines 3-3"));
        assert!(s.contains("x is unused"));
    }
}
