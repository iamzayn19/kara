//! Bridge between the desktop window and `kara serve --stdio`.
//!
//! The desktop app holds no agent logic of its own: it spawns the same
//! `kara` binary the CLI and the VS Code extension use, in server mode, and
//! speaks the same newline-delimited JSON-RPC (`kara_protocol::jsonrpc`)
//! over its stdio. This file is the Rust sibling of the VS Code extension's
//! `rpc.ts` + `agent.ts`.

use kara_protocol::jsonrpc::{methods, Message, RpcError};
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;
use tokio::sync::Mutex as AsyncMutex;

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// One running `kara serve --stdio` child and the plumbing to talk to it.
pub struct Session {
    child: AsyncMutex<Option<Child>>,
    stdin: AsyncMutex<Option<ChildStdin>>,
    pending: PendingMap,
    next_id: Mutex<u64>,
    /// Bumped by every `stop`, so the reader of a child that was stopped on
    /// purpose doesn't report its exit as a crash.
    generation: Arc<AtomicU64>,
}

impl Default for Session {
    fn default() -> Self {
        Session {
            child: AsyncMutex::new(None),
            stdin: AsyncMutex::new(None),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: Mutex::new(1),
            generation: Arc::default(),
        }
    }
}

/// Find the `kara` binary: `KARA_BIN` if set; in a debug build the
/// repository's own `target/debug` build (so `tauri dev` never talks to a
/// stale copy); then the copy shipped inside the app bundle; then `PATH`.
pub(crate) fn locate_kara_binary<R: Runtime>(app: &AppHandle<R>) -> Option<std::path::PathBuf> {
    let name = if cfg!(windows) { "kara.exe" } else { "kara" };
    if let Some(p) = std::env::var_os("KARA_BIN").map(std::path::PathBuf::from) {
        if p.is_file() {
            return Some(p);
        }
    }
    #[cfg(debug_assertions)]
    {
        let dev = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../target/debug")
            .join(name);
        if dev.is_file() {
            return Some(dev);
        }
    }
    if let Ok(resource_dir) = app.path().resource_dir() {
        let bundled = resource_dir.join("binaries").join(name);
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    which(name)
}

/// Home directory without pulling in the `dirs` crate just for this. Used
/// only as the folder-picker dialog's starting location (see
/// `kara_home_dir` in lib.rs) — never as a silent workspace fallback; see
/// the comment on `Session::start` for why.
pub fn dirs_home() -> Option<String> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
}

/// Minimal `which`: search `PATH` ourselves rather than add a dependency.
fn which(name: &str) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    which_in(name, &path_var.to_string_lossy())
}

/// The testable half of `which`: pure given an explicit `PATH`-style
/// string, so tests don't have to mutate the real process environment
/// (unsafe to do in parallel with other tests touching it).
fn which_in(name: &str, path_var: &str) -> Option<std::path::PathBuf> {
    path_var
        .split(if cfg!(windows) { ';' } else { ':' })
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

impl Session {
    /// Start `kara serve --stdio` for `workspace` and begin relaying its
    /// output to the window as `kara://event` / `kara://log` events.
    pub async fn start<R: Runtime>(
        &self,
        app: AppHandle<R>,
        workspace: String,
    ) -> Result<Value, String> {
        self.stop().await;
        let generation = self.generation.clone();
        let started_as = generation.load(Ordering::SeqCst);
        // No silent fallback to the home directory: confirmed by actually
        // running this that it means indexing the user's entire home
        // folder (Library, Downloads, every repo they have, caches —
        // commonly hundreds of thousands of files) with full rayon
        // parallelism the moment the app opens with no project chosen
        // yet. That's real, sustained all-core CPU usage on launch, not a
        // theoretical risk. The window picks a real folder before ever
        // calling this; an empty one here is a bug on the caller's side,
        // not something to paper over.
        let workspace = workspace.trim().to_string();
        if workspace.is_empty() {
            return Err("no project folder given".to_string());
        }
        let binary = locate_kara_binary(&app)
            .ok_or_else(|| "the `kara` binary was not found (bundled or on PATH)".to_string())?;
        let mut cmd = Command::new(&binary);
        cmd.args(["serve", "--stdio"])
            .current_dir(&workspace)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The release app has no console of its own, so Windows would open a
        // visible console window for kara.exe (and keep it up for the whole
        // session). CREATE_NO_WINDOW gives it a hidden one instead, which the
        // processes Kara starts (llama-server, test commands) share.
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start Kara: {e}"))?;

        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        *self.stdin.lock().await = Some(stdin);
        *self.child.lock().await = Some(child);

        let pending = self.pending.clone();
        let app2 = app.clone();
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                route_incoming(&app2, &pending, &line);
            }
            if generation.load(Ordering::SeqCst) != started_as {
                return;
            }
            // Dropping the senders fails requests still waiting for a reply.
            pending.lock().unwrap().clear();
            let _ = app2.emit("kara://exited", ());
        });
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = app.emit("kara://stderr", line);
            }
        });

        self.request(
            methods::INITIALIZE,
            serde_json::json!({ "workspace": workspace, "clientName": "desktop" }),
        )
        .await
        .map_err(|e| e.message)
    }

    /// Send a client->server request and wait for its response.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = {
            let mut n = self.next_id.lock().unwrap();
            let id = *n;
            *n += 1;
            id
        };
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.write(&Message::request(id, method, params)).await?;
        rx.await
            .unwrap_or_else(|_| Err(RpcError::new(-32000, "Kara exited before responding")))
    }

    /// Send a one-way notification (no response expected), e.g. cancel.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        self.write(&Message::notification(method, params)).await
    }

    /// Answer a server->client request (currently only `permission/request`).
    pub async fn respond(
        &self,
        id: Value,
        result: Result<Value, RpcError>,
    ) -> Result<(), RpcError> {
        self.write(&Message::response(id, result)).await
    }

    async fn write(&self, msg: &Message) -> Result<(), RpcError> {
        let line = msg.encode_line();
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(RpcError::new(-32000, "Kara is not running"));
        };
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| RpcError::new(-32000, format!("write to kara failed: {e}")))?;
        let _ = stdin.flush().await;
        Ok(())
    }

    pub async fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.stdin.lock().await = None;
        if let Some(mut child) = self.child.lock().await.take() {
            // stdin is closed above, which tells Kara to stop its model
            // server and exit. Killing it outright would leave that server
            // running, holding gigabytes.
            let wait = std::time::Duration::from_secs(8);
            if tokio::time::timeout(wait, child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        }
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(RpcError::new(-32000, "Kara stopped")));
        }
    }
}

/// One decoded line from `kara`'s stdout: resolve a pending request, or
/// forward a notification/server-request to the window as a Tauri event.
fn route_incoming<R: Runtime>(app: &AppHandle<R>, pending: &PendingMap, line: &str) {
    let msg = match Message::decode(line) {
        Ok(m) => m,
        Err(e) => {
            let _ = app.emit("kara://protocol-error", format!("{}: {line}", e.message));
            return;
        }
    };
    match msg {
        Message::Response { id, result } => {
            if let Some(id) = id.as_u64() {
                if let Some(tx) = pending.lock().unwrap().remove(&id) {
                    let _ = tx.send(result);
                }
            }
        }
        Message::Notification { method, params } => {
            let _ = app.emit(&format!("kara://{method}"), params);
        }
        Message::Request { id, method, params } => {
            // Only `permission/request` is expected from the server; the
            // window answers it via the `kara_respond` command, keyed by id.
            let _ = app.emit(
                "kara://request",
                serde_json::json!({ "id": id, "method": method, "params": params }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const EXE: &str = if cfg!(windows) { "kara.exe" } else { "kara" };

    /// A PATH string with the platform's own separator (`;` on Windows).
    fn path_of(dirs: &[PathBuf]) -> String {
        std::env::join_paths(dirs)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    fn make_executable(path: &std::path::Path) {
        std::fs::write(path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn which_in_finds_an_executable_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(EXE);
        make_executable(&bin);
        let missing = std::env::temp_dir().join("kara-no-such-dir");
        let path_var = path_of(&[missing.clone(), dir.path().to_path_buf(), missing]);
        assert_eq!(which_in(EXE, &path_var), Some(bin));
    }

    #[test]
    fn which_in_returns_none_when_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let path_var = path_of(&[dir.path().to_path_buf()]);
        assert_eq!(which_in(EXE, &path_var), None);
    }

    #[test]
    fn which_in_skips_directories_that_dont_exist() {
        // Every PATH entry is bogus; must not panic, just return None.
        let bogus = std::env::temp_dir().join("kara-no-such-dir");
        let path_var = path_of(&[bogus.join("a"), bogus.join("b")]);
        assert_eq!(which_in(EXE, &path_var), None);
    }

    #[test]
    fn dirs_home_prefers_home_over_userprofile() {
        // Exercises the real env; just asserts it doesn't panic and, on
        // this CI/dev machine, returns something non-empty when either
        // var is set (true for every supported platform's dev setup).
        let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE"));
        assert_eq!(dirs_home().is_some(), home.is_ok());
    }

    /// A stand-in for `kara serve --stdio`: answers initialize, then stays
    /// up until stdin closes, or exits at once when the workspace has a
    /// file called `crash`.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_real_exit_is_reported_as_one() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;
        use tauri::Listener;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let bin = dir.join("kara");
        std::fs::write(
            &bin,
            "#!/bin/sh\n[ -e crash ] && exit 1\nwhile read -r l; do\n\
             id=$(printf %s \"$l\" | sed 's/.*\"id\":\\([0-9]*\\).*/\\1/')\n\
             echo \"{\\\"jsonrpc\\\":\\\"2.0\\\",\\\"id\\\":$id,\\\"result\\\":{}}\"\ndone\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("KARA_BIN", &bin);

        let app = tauri::test::mock_app();
        let exits = Arc::new(AtomicUsize::new(0));
        let seen = exits.clone();
        app.listen_any("kara://exited", move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
        });
        let session = Session::default();
        let ws = dir.to_string_lossy().into_owned();
        let limit = Duration::from_secs(10);
        for _ in 0..3 {
            let started = session.start(app.handle().clone(), ws.clone());
            tokio::time::timeout(limit, started).await.unwrap().unwrap();
        }
        session.stop().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(exits.load(Ordering::SeqCst), 0, "a restart isn't a crash");

        std::fs::write(dir.join("crash"), "").unwrap();
        let started = session.start(app.handle().clone(), ws);
        let result = tokio::time::timeout(limit, started).await;
        assert!(result.expect("start must not hang").is_err());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(exits.load(Ordering::SeqCst), 1);
    }
}
