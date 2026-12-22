//! Files the interface writes for the user: an export, and a draft for an external editor.

use crate::screen::Output;
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};

pub(super) fn write_export(
    dir: &Path,
    key: &str,
    stamp: u64,
    export: &Value,
) -> std::io::Result<Option<PathBuf>> {
    use std::os::unix::fs::OpenOptionsExt;
    if export.is_null() {
        return Ok(None);
    }
    let safe: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let path = dir.join(format!("borril-export-{safe}-{stamp}.json"));
    let body = serde_json::to_string_pretty(export).map_err(std::io::Error::other)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(body.as_bytes())?;
    Ok(Some(path))
}

pub(super) async fn external_edit(
    text: &str,
    output: Output,
    state: &crate::terminal::ScreenState,
) -> Result<String, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let stamp = borril_runtime::time::now_epoch_ms();
    let path =
        std::env::temp_dir().join(format!("borril-message-{}-{stamp}.md", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    drop(file);
    crate::terminal::restore(output, state);
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());
    let status = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(&path)
        .status()
        .await;
    let resumed = crate::terminal::resume(output);
    let edited = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    resumed.map_err(|e| e.to_string())?;
    match status {
        Ok(status) if status.success() => edited
            .map(|t| t.trim_end_matches('\n').to_string())
            .map_err(|e| e.to_string()),
        Ok(status) => Err(format!("{editor} exited with {status}")),
        Err(e) => Err(format!("{editor}: {e}")),
    }
}
