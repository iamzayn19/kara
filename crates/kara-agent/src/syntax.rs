//! Does a file still parse? Asked before and after each edit, so an edit
//! that breaks a file is reported to the model at once. Only the language's
//! own syntax check runs; the file is never executed.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum Syntax {
    Ok,
    Broken(String),
    /// Unsupported language, no interpreter on PATH, or no such file.
    Unknown,
}

/// The interpreter itself rather than a version manager's shim (asdf, rbenv,
/// pyenv): a shim can take seconds per call, and this runs around each edit.
fn interpreter(cmd: &str) -> PathBuf {
    let exe = format!("{cmd}{}", std::env::consts::EXE_SUFFIX);
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .filter(|d| d.is_absolute() && !d.ends_with("shims"))
        .map(|d| d.join(&exe))
        .find(|p| p.is_file())
        .unwrap_or_else(|| cmd.into())
}

pub async fn check(file: &Path) -> Syntax {
    let (cmd, args): (&str, &[&str]) = match file.extension().and_then(|e| e.to_str()) {
        Some("rb") => ("ruby", &["-c"]),
        Some("py") => (
            "python3",
            &[
                "-I",
                "-c",
                "import ast,sys; ast.parse(open(sys.argv[1], 'rb').read())",
            ],
        ),
        Some("js" | "mjs" | "cjs") => ("node", &["--check"]),
        _ => return Syntax::Unknown,
    };
    if !file.is_file() {
        return Syntax::Unknown;
    }
    let mut c = tokio::process::Command::new(interpreter(cmd));
    c.args(args)
        .arg(file)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    match tokio::time::timeout(Duration::from_secs(5), c.output()).await {
        Ok(Ok(o)) if o.status.success() => Syntax::Ok,
        Ok(Ok(o)) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let lines: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
            // Python and Node put the message last, Ruby first.
            let from = if cmd == "ruby" {
                0
            } else {
                lines.len().saturating_sub(4)
            };
            let end = lines.len().min(from + 4);
            Syntax::Broken(lines[from..end].join("\n").chars().take(500).collect())
        }
        _ => Syntax::Unknown,
    }
}
