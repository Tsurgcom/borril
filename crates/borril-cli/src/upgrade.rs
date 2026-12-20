use borril_cli::sanitize::clean_line;
use borril_runtime::SqliteStore;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, ExitCode};

#[derive(Default)]
struct Summary {
    upgraded: usize,
    unchanged: usize,
    errors: usize,
}

impl Summary {
    fn error(&mut self, path: &Path, message: impl std::fmt::Display) {
        self.errors += 1;
        eprintln!(
            "borril: {}",
            clean_line(&format!("{}: {message}", path.display()))
        );
    }

    fn scan(&mut self, root: &Path, daemon: &Path) {
        match fs::symlink_metadata(root) {
            Err(e) if e.kind() == ErrorKind::NotFound => return,
            Err(e) => return self.error(root, e),
            Ok(meta) if !meta.is_dir() => {
                return self.error(root, "expected a directory, refusing links");
            }
            Ok(_) => {}
        }
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(e) => return self.error(root, e),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    self.error(root, e);
                    continue;
                }
            };
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => {}
                Ok(_) => continue,
                Err(e) => {
                    self.error(&entry.path(), e);
                    continue;
                }
            }
            let path = entry.path().join("agent.borril.db");
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => self.error(&path, e),
                Ok(meta) if !meta.is_file() => {
                    self.error(&path, "expected a regular file, refusing links")
                }
                Ok(_) => match migrate(&path, daemon) {
                    Ok(true) => self.upgraded += 1,
                    Ok(false) => self.unchanged += 1,
                    Err(e) => self.error(&path, e),
                },
            }
        }
    }
}

fn migrate(path: &Path, daemon: &Path) -> Result<bool, String> {
    let schema = || {
        SqliteStore::schema_status(path)
            .map(|s| s.current)
            .map_err(|e| e.to_string())
    };
    let before = schema()?;
    let output = Command::new(daemon)
        .args(["upgrade", "--profile", "development", "--db"])
        .arg(path)
        .env("TOKIO_WORKER_THREADS", "1")
        .env_remove("BORRIL_CONFIG")
        .output()
        .map_err(|e| format!("cannot run {}: {e}", daemon.display()))?;
    if !output.status.success() {
        return Err(format!(
            "borrild upgrade ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let after = schema()?;
    if after > before {
        println!(
            "{}: schema {before} -> {after}",
            clean_line(&path.display().to_string())
        );
    }
    Ok(after > before)
}

pub(super) fn projects(daemon: &Path) -> ExitCode {
    let Some(data) = borril_runtime::paths::data_dir(super::env_var) else {
        eprintln!("borril: cannot find project databases. Set BORRIL_HOME.");
        return ExitCode::FAILURE;
    };
    let root = data.join("projects");
    let mut summary = Summary::default();
    summary.scan(&root, daemon);
    println!(
        "Agent databases in {}: {} upgraded, {} unchanged, {} errors",
        clean_line(&root.display().to_string()),
        summary.upgraded,
        summary.unchanged,
        summary.errors
    );
    if summary.errors == 0 {
        ExitCode::SUCCESS
    } else {
        eprintln!("Resolve the errors and rerun borril upgrade --databases-only.");
        ExitCode::FAILURE
    }
}
