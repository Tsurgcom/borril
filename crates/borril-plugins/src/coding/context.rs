use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

pub(crate) const INSTRUCTION_FILE_LIMIT: usize = 32 * 1024;
const INSTRUCTION_NAMES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
const GIT_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct InstructionFile {
    pub(crate) source: String,
    pub(crate) text: String,
}

pub(crate) fn default_user_file() -> Option<PathBuf> {
    borril_runtime::paths::config_dir(|name| std::env::var(name).ok())
        .map(|config| config.join("AGENTS.md"))
}

pub(crate) fn instruction_files(root: &Path, user_file: Option<&Path>) -> Vec<InstructionFile> {
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut files = Vec::new();
    let mut add = |path: &Path, files: &mut Vec<InstructionFile>| {
        let Ok(real) = path.canonicalize() else {
            return;
        };
        if seen.contains(&real) || !real.is_file() {
            return;
        }
        seen.push(real.clone());
        if let Some(text) = read_capped(&real) {
            files.push(InstructionFile {
                source: display_path(root, path),
                text,
            });
        }
    };
    if let Some(user) = user_file {
        add(user, &mut files);
    }
    let dirs = project_dirs(root);
    let top = dirs.first().and_then(|d| d.canonicalize().ok());
    for dir in &dirs {
        if let Some(path) = INSTRUCTION_NAMES
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file())
            .filter(|path| {
                path.canonicalize()
                    .is_ok_and(|real| top.as_ref().is_some_and(|top| real.starts_with(top)))
            })
        {
            add(&path, &mut files);
        }
    }
    files
}

fn project_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in root.ancestors() {
        dirs.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            dirs.reverse();
            return dirs;
        }
    }
    vec![root.to_path_buf()]
}

fn read_capped(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    if text.trim().is_empty() {
        return None;
    }
    if bytes.len() <= INSTRUCTION_FILE_LIMIT {
        return Some(text.into_owned());
    }
    let mut cut = INSTRUCTION_FILE_LIMIT.min(text.len());
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    Some(format!(
        "{}\n\n[Truncated: the file is {} bytes and only the first {} are shown. Read the file for the rest.]",
        text[..cut].trim_end(),
        bytes.len(),
        cut
    ))
}

fn display_path(root: &Path, path: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(root) {
        return relative.display().to_string();
    }
    if let Some(home) = borril_runtime::paths::home_dir(|name| std::env::var(name).ok())
        && let Ok(relative) = path.strip_prefix(&home)
    {
        return format!("~/{}", relative.display());
    }
    path.display().to_string()
}

pub(crate) fn environment(root: &Path) -> String {
    format!(
        "Working directory: {}\nPlatform: {} ({})\nShell: bash",
        root.display().to_string().replace('<', "&lt;"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

pub(crate) fn git_snapshot(root: &Path) -> String {
    let summary = match git_status(root) {
        Some(GitStatus::NotARepository) => return "Git: not a git repository.".into(),
        Some(GitStatus::Repository { head, output }) => {
            let (mut changed, mut untracked) = (0usize, 0usize);
            for line in output.lines().filter(|l| !l.starts_with("## ")) {
                if line.starts_with("??") {
                    untracked += 1;
                } else if !line.trim().is_empty() {
                    changed += 1;
                }
            }
            let state = match (changed, untracked) {
                (0, 0) => "a clean working tree".to_string(),
                (c, 0) => count(c, "changed file"),
                (0, u) => count(u, "untracked file"),
                (c, u) => format!(
                    "{} and {}",
                    count(c, "changed file"),
                    count(u, "untracked file")
                ),
            };
            format!("{head}, {state}")
        }
        None => return "Git: unknown, because git could not be run.".into(),
    };
    format!(
        "Git: {}. Run git for the current state.",
        summary.replace('<', "&lt;")
    )
}

fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

enum GitStatus {
    NotARepository,
    Repository { head: String, output: String },
}

fn git_status(root: &Path) -> Option<GitStatus> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "core.hooksPath=/dev/null",
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--branch",
            "--untracked-files=normal",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let pid = child.id();
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut output = String::new();
        let _ = stdout.read_to_string(&mut output);
        let status = child.wait();
        let _ = tx.send((status, output));
    });
    let (status, output) = match rx.recv_timeout(GIT_TIMEOUT) {
        Ok(result) => result,
        Err(_) => {
            if let Some(pid) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
            return None;
        }
    };
    if !status.ok()?.success() {
        return Some(GitStatus::NotARepository);
    }
    let first = output.lines().next().unwrap_or_default();
    let branch = first.strip_prefix("## ").unwrap_or_default();
    let head = if let Some(name) = branch.strip_prefix("No commits yet on ") {
        format!("on branch {name} with no commits yet")
    } else if branch.starts_with("HEAD (no branch)") {
        "on a detached HEAD".to_string()
    } else {
        let name = branch.split("...").next().unwrap_or(branch);
        let name = name.split(" [").next().unwrap_or(name);
        format!("on branch {name}")
    };
    Some(GitStatus::Repository { head, output })
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    #[test]
    fn the_git_snapshot_never_runs_the_projects_fsmonitor() {
        let dir = std::env::temp_dir().join(format!("borril-context-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("fsmonitor-ran");
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        let monitor = format!("touch '{}'; false", marker.display());
        if !(git(&["init", "-q"]) && git(&["config", "core.fsmonitor", &monitor])) {
            eprintln!("skipped: git is not available");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let snapshot = super::git_snapshot(&dir);
        assert!(snapshot.starts_with("Git: on branch"), "{snapshot}");
        assert!(!marker.exists(), "git status ran core.fsmonitor");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
