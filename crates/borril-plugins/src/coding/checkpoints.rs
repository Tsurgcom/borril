use async_trait::async_trait;
use borril_kernel::InstanceId;
use borril_runtime::{
    AfterTurnInput, CheckpointError, CheckpointInfo, CheckpointSide, CheckpointTarget, FileChange,
    FileChangeKind, FileCheckpoints, HeadMoveInput, HeadMoveKind, HookHandler, RestorePlan,
    RestoreRequest, SkipReason, SkippedPath, SuspendInput,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

const GITLINK: &str = "160000";
const SYMLINK: &str = "120000";
const EXECUTABLE: &str = "100755";
const STALE_LOCK: std::time::Duration = std::time::Duration::from_secs(60);
const NEUTRAL_ATTRIBUTES: &str = "* -text -filter -ident -working-tree-encoding\n";

/// Where and how the `coding` plugin keeps file checkpoints, so the host can put the
/// project's files back after an undo, redo or edit.
///
/// Snapshots live in a git directory of their own under [`new`](Self::new)'s directory, one
/// per project, and never touch the project's own `.git`. The whole working tree is
/// snapshotted, so changes made by `bash` are caught too, except what `.gitignore` excludes
/// and files larger than [`max_file_bytes`](Self::max_file_bytes). A snapshot is taken
/// before a turn's first write, edit or command, and when the turn ends. Without `git` on the
/// host, the tools work as before and listing or restoring checkpoints says why it can't.
#[derive(Clone, Debug)]
pub struct Checkpoints {
    dir: PathBuf,
    git: PathBuf,
    max_turns: usize,
    max_bytes: u64,
    max_file_bytes: u64,
    exclude: Vec<PathBuf>,
}

impl Checkpoints {
    /// Keeps checkpoints under `dir`, in a subdirectory named after a hash of the project
    /// root. Keeps the last 100 turns, up to 2 GiB, and skips files over 10 MiB. A relative
    /// `dir` is resolved against the process's working directory, not the project root.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            git: PathBuf::from("git"),
            max_turns: 100,
            max_bytes: 2 << 30,
            max_file_bytes: 10 << 20,
            exclude: Vec::new(),
        }
    }

    /// Never snapshots or restores `path`, or any path in the project that begins with it,
    /// whatever `.gitignore` says. Give a database file to keep it and its `-wal`, `-shm`,
    /// `-journal` and `.lock` files out, since restoring a live database corrupts it. The
    /// checkpoint directory is always left out.
    pub fn exclude(mut self, path: impl Into<PathBuf>) -> Self {
        self.exclude.push(path.into());
        self
    }

    /// Sets the `git` program to run. Defaults to `git` on `PATH`.
    pub fn git_path(mut self, git: impl Into<PathBuf>) -> Self {
        self.git = git.into();
        self
    }

    /// Sets how many of the latest turns that changed files keep their checkpoints. Older
    /// ones are removed. At least 1.
    pub fn max_turns(mut self, turns: usize) -> Self {
        self.max_turns = turns.max(1);
        self
    }

    /// Sets roughly how many bytes the checkpoints of one project may take. Past it, the
    /// oldest half of the turns are removed.
    pub fn max_bytes(mut self, bytes: u64) -> Self {
        self.max_bytes = bytes;
        self
    }

    /// Sets the size above which a file is left out of snapshots. A restore never changes
    /// a file left out.
    pub fn max_file_bytes(mut self, bytes: u64) -> Self {
        self.max_file_bytes = bytes;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Before,
    After,
    Mark,
    Restore,
    Pause,
    Resume,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Point {
    turn_id: String,
    kind: Kind,
    #[serde(default)]
    tree: Option<String>,
    at_ms: u64,
    #[serde(default)]
    excluded: Vec<String>,
    #[serde(default)]
    nested: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    restored: Vec<String>,
}

impl Point {
    fn taken(turn_id: &str, kind: Kind, snap: Snap) -> Self {
        Self {
            turn_id: turn_id.to_owned(),
            kind,
            tree: Some(snap.tree),
            at_ms: borril_runtime::time::now_epoch_ms(),
            excluded: snap.excluded,
            nested: snap.nested,
            restored: Vec::new(),
        }
    }
}

struct Snap {
    tree: String,
    excluded: Vec<String>,
    nested: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Meta {
    #[serde(default)]
    points: Vec<Point>,
    #[serde(default)]
    head: Option<CheckpointTarget>,
}

struct Entry {
    status: char,
    src_mode: String,
    dst_mode: String,
    dst_sha: String,
    path: String,
    utf8: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Segment {
    Agent,
    User,
    Both,
}

pub(crate) struct Store {
    settings: Checkpoints,
    root: PathBuf,
    repo: PathBuf,
    private: Vec<String>,
    ready: OnceLock<Result<(), String>>,
    lock: Mutex<()>,
}

fn hash16(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn exclude_pattern(path: &[u8]) -> Option<Vec<u8>> {
    if path.contains(&b'\n') {
        return None;
    }
    let mut out = vec![b'/'];
    for &b in path {
        if matches!(b, b'\\' | b'*' | b'?' | b'[' | b'!' | b'#') {
            out.push(b'\\');
        }
        out.push(b);
    }
    if out.ends_with(b" ") {
        out.pop();
        out.extend_from_slice(b"\\ ");
    }
    Some(out)
}

#[cfg(unix)]
fn raw_path(raw: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(raw))
}

#[cfg(not(unix))]
fn raw_path(raw: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(raw).into_owned())
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn relative_prefix(root: &Path, path: &Path) -> Option<String> {
    let absolute = absolute(path);
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let real = match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or(absolute.clone()),
        _ => absolute,
    };
    let rel = real.strip_prefix(&root).ok()?;
    let text = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    (!text.is_empty()).then_some(text)
}

fn nested_from_stderr(stderr: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter_map(|line| {
            line.strip_prefix("error: '")?
                .strip_suffix("' does not have a commit checked out")
                .map(|p| p.trim_end_matches('/').to_owned())
        })
        .collect()
}

fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

impl Store {
    pub(crate) fn new(mut settings: Checkpoints, root: &Path) -> Self {
        settings.dir = absolute(&settings.dir);
        settings.exclude = settings.exclude.iter().map(|p| absolute(p)).collect();
        let repo = settings
            .dir
            .join(hash16(root.as_os_str().as_encoded_bytes()));
        let private = settings
            .exclude
            .iter()
            .chain(std::iter::once(&settings.dir))
            .filter_map(|path| relative_prefix(root, path))
            .collect();
        Self {
            settings,
            root: root.to_path_buf(),
            repo,
            private,
            ready: OnceLock::new(),
            lock: Mutex::new(()),
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.settings.git);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(key);
            }
        }
        cmd.env("GIT_DIR", &self.repo)
            .env("GIT_WORK_TREE", &self.root)
            .env("GIT_INDEX_FILE", self.repo.join("index"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("GIT_OPTIONAL_LOCKS", "0");
        for setting in [
            "core.autocrlf=false",
            "core.safecrlf=false",
            "core.fsmonitor=false",
            "core.hooksPath=/dev/null",
            "core.logAllRefUpdates=false",
            "core.quotePath=false",
            "core.symlinks=true",
            "advice.addEmbeddedRepo=false",
            "gc.auto=0",
            "maintenance.auto=false",
        ] {
            cmd.arg("-c").arg(setting);
        }
        cmd.current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn git(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let out = self.run(args, input)?;
        if !out.status.success() {
            return Err(format!(
                "git {} failed: {}",
                args[0],
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(out.stdout)
    }

    fn add_all(&self) -> Result<Vec<String>, String> {
        let args = ["add", "--all", "--ignore-errors", "--", "."];
        for attempt in 0..2 {
            let out = self.run(&args, None)?;
            if out.status.code() != Some(128) {
                return Ok(nested_from_stderr(&out.stderr));
            }
            let lock = self.repo.join("index.lock");
            let stale = std::fs::metadata(&lock)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > STALE_LOCK);
            if attempt > 0 || !stale || std::fs::remove_file(&lock).is_err() {
                return Err(format!(
                    "git add failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
        Ok(Vec::new())
    }

    fn is_private(&self, path: &str) -> bool {
        self.private.iter().any(|p| path.starts_with(p.as_str()))
    }

    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<std::process::Output, String> {
        let mut cmd = self.command();
        cmd.args(args);
        if input.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("can't run {}: {e}", self.settings.git.display()))?;
        if let Some(input) = input
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin
                .write_all(input)
                .map_err(|e| format!("git {}: {e}", args[0]))?;
        }
        child
            .wait_with_output()
            .map_err(|e| format!("git {}: {e}", args[0]))
    }

    fn ensure_ready(&self) -> Result<(), String> {
        self.ready
            .get_or_init(|| {
                let version = Command::new(&self.settings.git)
                    .arg("--version")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                if !matches!(version, Ok(s) if s.success()) {
                    return Err(format!(
                        "'{}' was not found or does not run, and file checkpoints need git",
                        self.settings.git.display()
                    ));
                }
                std::fs::create_dir_all(self.repo.join("borril"))
                    .map_err(|e| format!("can't create {}: {e}", self.repo.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&self.repo, std::fs::Permissions::from_mode(0o700))
                        .map_err(|e| format!("can't protect {}: {e}", self.repo.display()))?;
                }
                if !self.repo.join("HEAD").exists() {
                    let out = self
                        .command()
                        .env_remove("GIT_WORK_TREE")
                        .env_remove("GIT_INDEX_FILE")
                        .args(["init", "--quiet", "--bare"])
                        .arg(&self.repo)
                        .output()
                        .map_err(|e| format!("can't run git init: {e}"))?;
                    if !out.status.success() {
                        return Err(format!(
                            "git init failed: {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        ));
                    }
                    self.git(&["config", "core.bare", "false"], None)?;
                }
                Ok(())
            })
            .clone()
    }

    fn meta_path(&self, instance: &str) -> PathBuf {
        self.repo
            .join("borril")
            .join(format!("{}.json", hash16(instance.as_bytes())))
    }

    fn load(&self, instance: &str) -> Result<Meta, String> {
        match std::fs::read(self.meta_path(instance)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("checkpoint index is damaged: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Meta::default()),
            Err(e) => Err(format!("can't read the checkpoint index: {e}")),
        }
    }

    fn save(&self, instance: &str, meta: &Meta) -> Result<(), String> {
        let path = self.meta_path(instance);
        let body = serde_json::to_vec(meta).map_err(|e| e.to_string())?;
        crate::fsutil::write_atomic(&path, &body, crate::fsutil::AtomicPermissions::Private)
            .map_err(|e| format!("can't write the checkpoint index: {e}"))?;
        self.sync_refs(instance, meta).map(|_| ())
    }

    fn sync_refs(&self, instance: &str, meta: &Meta) -> Result<bool, String> {
        let prefix = format!("refs/borril/{}/", hash16(instance.as_bytes()));
        let existing: BTreeSet<String> = String::from_utf8_lossy(
            &self.git(&["for-each-ref", "--format=%(refname)", &prefix], None)?,
        )
        .lines()
        .map(str::to_owned)
        .collect();
        let wanted: BTreeSet<String> = meta
            .points
            .iter()
            .filter_map(|p| p.tree.as_ref())
            .map(|tree| format!("{prefix}{tree}"))
            .collect();
        let mut script = String::new();
        for name in wanted.difference(&existing) {
            let tree = &name[prefix.len()..];
            script.push_str(&format!("update {name} {tree}\n"));
        }
        let mut deleted = false;
        for name in existing.difference(&wanted) {
            script.push_str(&format!("delete {name}\n"));
            deleted = true;
        }
        if !script.is_empty() {
            self.git(&["update-ref", "--stdin"], Some(script.as_bytes()))?;
        }
        Ok(deleted)
    }

    fn snapshot(&self) -> Result<Snap, String> {
        let info = self.repo.join("info");
        std::fs::create_dir_all(&info).map_err(|e| e.to_string())?;
        std::fs::write(info.join("attributes"), NEUTRAL_ATTRIBUTES).map_err(|e| e.to_string())?;
        let mut base_exclude =
            std::fs::read(self.root.join(".git/info/exclude")).unwrap_or_default();
        base_exclude.push(b'\n');
        for prefix in &self.private {
            if let Some(pattern) = exclude_pattern(prefix.as_bytes()) {
                base_exclude.extend_from_slice(&pattern);
                base_exclude.extend_from_slice(b"*\n");
            }
        }
        let exclude = info.join("exclude");
        std::fs::write(&exclude, &base_exclude).map_err(|e| e.to_string())?;
        let listed = self.git(
            &[
                "ls-files",
                "-z",
                "--others",
                "--modified",
                "--exclude-standard",
            ],
            None,
        )?;
        let mut large = BTreeSet::new();
        for raw in listed.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            if let Ok(meta) = std::fs::symlink_metadata(self.root.join(raw_path(raw)))
                && meta.is_file()
                && meta.len() > self.settings.max_file_bytes
            {
                large.insert(raw.to_vec());
            }
        }
        let large: Vec<Vec<u8>> = large.into_iter().collect();
        let mut drop: Vec<Vec<u8>> = large.clone();
        if !self.private.is_empty() {
            let staged = self.git(&["ls-files", "-z", "--cached"], None)?;
            drop.extend(
                staged
                    .split(|b| *b == 0)
                    .filter(|p| !p.is_empty())
                    .filter(|p| self.is_private(&String::from_utf8_lossy(p)))
                    .map(<[u8]>::to_vec),
            );
        }
        if !large.is_empty() {
            let mut text = base_exclude;
            for path in &large {
                if let Some(pattern) = exclude_pattern(path) {
                    text.extend_from_slice(&pattern);
                    text.push(b'\n');
                }
            }
            std::fs::write(&exclude, text).map_err(|e| e.to_string())?;
        }
        if !drop.is_empty() {
            let mut list = Vec::new();
            for path in &drop {
                list.extend_from_slice(path);
                list.push(0);
            }
            self.git(
                &[
                    "rm",
                    "--cached",
                    "--quiet",
                    "--ignore-unmatch",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ],
                Some(&list),
            )?;
        }
        let mut nested = self.add_all()?;
        let tree = String::from_utf8_lossy(&self.git(&["write-tree"], None)?)
            .trim()
            .to_owned();
        if tree.is_empty() {
            return Err("git write-tree returned nothing".into());
        }
        let stage = self.git(&["ls-files", "-z", "--stage"], None)?;
        for record in stage.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let record = String::from_utf8_lossy(record);
            if let Some((meta, path)) = record.split_once('\t')
                && meta.starts_with(GITLINK)
            {
                nested.push(path.to_owned());
            }
        }
        nested.sort();
        nested.dedup();
        Ok(Snap {
            tree,
            excluded: large
                .iter()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect(),
            nested,
        })
    }

    pub(crate) fn warm(&self) -> Result<(), String> {
        self.ensure_ready()?;
        let _guard = self.guard();
        self.snapshot().map(|_| ())
    }

    fn diff(&self, from: &str, to: &str) -> Result<Vec<Entry>, String> {
        let out = self.git(
            &["diff-tree", "-r", "-z", "--no-renames", "--raw", from, to],
            None,
        )?;
        let mut entries = Vec::new();
        let mut parts = out.split(|b| *b == 0).filter(|p| !p.is_empty());
        while let Some(header) = parts.next() {
            let header = String::from_utf8_lossy(header);
            let Some(path) = parts.next() else { break };
            let fields: Vec<&str> = header.trim_start_matches(':').split(' ').collect();
            if fields.len() < 5 {
                continue;
            }
            entries.push(Entry {
                src_mode: fields[0].to_owned(),
                dst_mode: fields[1].to_owned(),
                dst_sha: fields[3].to_owned(),
                status: fields[4].chars().next().unwrap_or('M'),
                utf8: std::str::from_utf8(path).is_ok(),
                path: String::from_utf8_lossy(path).into_owned(),
            });
        }
        Ok(entries)
    }

    fn changed_paths(&self, from: &str, to: &str) -> Result<BTreeSet<String>, String> {
        if from == to {
            return Ok(BTreeSet::new());
        }
        Ok(self.diff(from, to)?.into_iter().map(|e| e.path).collect())
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn before(&self, instance: &str, turn_id: &str) -> Result<(), String> {
        self.ensure_ready()?;
        let _guard = self.guard();
        let mut meta = self.load(instance)?;
        if meta
            .points
            .iter()
            .any(|p| p.turn_id == turn_id && p.kind == Kind::Before)
        {
            return Ok(());
        }
        let snap = self.snapshot()?;
        meta.points.push(Point::taken(turn_id, Kind::Before, snap));
        meta.head = None;
        self.save(instance, &meta)
    }

    fn waiting(&self, instance: &str, turn_id: &str, kind: Kind) -> Result<(), String> {
        if !self.meta_path(instance).exists() {
            return Ok(());
        }
        self.ensure_ready()?;
        let _guard = self.guard();
        let mut meta = self.load(instance)?;
        let open = meta
            .points
            .iter()
            .rev()
            .find(|p| p.turn_id == turn_id && p.tree.is_some())
            .is_some_and(|p| match kind {
                Kind::Pause => matches!(p.kind, Kind::Before | Kind::Resume),
                _ => p.kind == Kind::Pause,
            });
        if !open {
            return Ok(());
        }
        let snap = self.snapshot()?;
        meta.points.push(Point::taken(turn_id, kind, snap));
        self.save(instance, &meta)
    }

    pub(crate) fn after(&self, instance: &str, turn_id: &str) -> Result<(), String> {
        self.ensure_ready()?;
        let _guard = self.guard();
        let mut meta = self.load(instance)?;
        let ours = |kind: Kind| {
            meta.points
                .iter()
                .any(|p| p.turn_id == turn_id && p.kind == kind)
        };
        let (has_before, has_after, has_any) = (
            ours(Kind::Before),
            ours(Kind::After),
            meta.points.iter().any(|p| p.turn_id == turn_id),
        );
        if has_before && !has_after {
            let snap = self.snapshot()?;
            meta.points.push(Point::taken(turn_id, Kind::After, snap));
        } else if !has_any {
            meta.points.push(Point {
                turn_id: turn_id.to_owned(),
                kind: Kind::Mark,
                tree: None,
                at_ms: borril_runtime::time::now_epoch_ms(),
                excluded: Vec::new(),
                nested: Vec::new(),
                restored: Vec::new(),
            });
        } else {
            return Ok(());
        }
        meta.head = None;
        let pruned = self.prune_by_count(&mut meta);
        self.save(instance, &meta)?;
        if pruned {
            self.gc()?;
        }
        self.enforce_size(instance, &mut meta)
    }

    fn prune_by_count(&self, meta: &mut Meta) -> bool {
        let max = self.settings.max_turns;
        let befores: Vec<usize> = meta
            .points
            .iter()
            .enumerate()
            .filter(|(_, p)| p.kind == Kind::Before)
            .map(|(i, _)| i)
            .collect();
        let slack = (max / 10).max(1);
        let mut cut = 0;
        if befores.len() > max + slack {
            cut = befores[befores.len() - max];
        }
        let cap = max.saturating_mul(20).max(64);
        if meta.points.len() - cut > cap {
            cut = meta.points.len() - cap;
        }
        if cut == 0 {
            return false;
        }
        let had_tree = meta.points[..cut].iter().any(|p| p.tree.is_some());
        meta.points.drain(..cut);
        had_tree
    }

    fn repo_bytes(&self) -> Result<u64, String> {
        let out = String::from_utf8_lossy(&self.git(&["count-objects", "-v"], None)?).into_owned();
        let mut kib = 0u64;
        for line in out.lines() {
            if let Some(n) = line
                .strip_prefix("size: ")
                .or_else(|| line.strip_prefix("size-pack: "))
            {
                kib += n.trim().parse::<u64>().unwrap_or(0);
            }
        }
        Ok(kib * 1024)
    }

    fn gc(&self) -> Result<(), String> {
        self.git(&["gc", "--prune=now", "--quiet"], None)
            .map(|_| ())
    }

    fn enforce_size(&self, instance: &str, meta: &mut Meta) -> Result<(), String> {
        for _ in 0..4 {
            if self.repo_bytes()? <= self.settings.max_bytes {
                return Ok(());
            }
            self.gc()?;
            if self.repo_bytes()? <= self.settings.max_bytes {
                return Ok(());
            }
            let befores: Vec<usize> = meta
                .points
                .iter()
                .enumerate()
                .filter(|(_, p)| p.kind == Kind::Before)
                .map(|(i, _)| i)
                .collect();
            if befores.len() < 2 {
                return Ok(());
            }
            let cut = befores[befores.len() / 2];
            meta.points.drain(..cut);
            self.save(instance, meta)?;
        }
        Ok(())
    }

    pub(crate) fn head_moved(&self, input: &HeadMoveInput) -> Result<(), String> {
        if !self.meta_path(&input.instance_id).exists() {
            return Ok(());
        }
        let _guard = self.guard();
        let mut meta = self.load(&input.instance_id)?;
        if meta.points.is_empty() {
            return Ok(());
        }
        meta.head = match input.kind {
            HeadMoveKind::Undo | HeadMoveKind::Edit => {
                input.turn_ids.first().map(CheckpointTarget::before)
            }
            HeadMoveKind::Redo => input.turn_ids.last().map(CheckpointTarget::after),
        };
        self.save(&input.instance_id, &meta)
    }

    pub(crate) fn forget(&self, instance: &str) -> Result<(), String> {
        if !self.repo.join("HEAD").exists() {
            return Ok(());
        }
        let _guard = self.guard();
        let deleted = self.sync_refs(instance, &Meta::default())?;
        match std::fs::remove_file(self.meta_path(instance)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        if !deleted {
            return Ok(());
        }
        match std::fs::remove_file(self.repo.join("index")) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        self.gc()
    }

    fn list_blocking(&self, instance: &str) -> Result<Vec<CheckpointInfo>, CheckpointError> {
        self.ensure_ready().map_err(CheckpointError::Unavailable)?;
        let _guard = self.guard();
        let meta = self.load(instance).map_err(CheckpointError::Failed)?;
        let mut out: Vec<CheckpointInfo> = Vec::new();
        for point in &meta.points {
            if !matches!(point.kind, Kind::Before | Kind::After) {
                continue;
            }
            let index = match out.iter().position(|c| c.turn_id == point.turn_id) {
                Some(i) => i,
                None => {
                    out.push(CheckpointInfo {
                        turn_id: point.turn_id.clone(),
                        at_ms: point.at_ms,
                        before: false,
                        after: false,
                        changed: Vec::new(),
                    });
                    out.len() - 1
                }
            };
            match point.kind {
                Kind::Before => out[index].before = true,
                _ => out[index].after = true,
            }
        }
        for info in &mut out {
            let tree = |kind: Kind| {
                meta.points
                    .iter()
                    .find(|p| p.turn_id == info.turn_id && p.kind == kind)
                    .and_then(|p| p.tree.clone())
            };
            if let (Some(before), Some(after)) = (tree(Kind::Before), tree(Kind::After)) {
                info.changed = self
                    .changed_paths(&before, &after)
                    .map_err(CheckpointError::Failed)?
                    .into_iter()
                    .collect();
            }
        }
        Ok(out)
    }

    fn resolve(meta: &Meta, target: &CheckpointTarget) -> Result<usize, CheckpointError> {
        let kind = match target.side {
            CheckpointSide::Before => Kind::Before,
            CheckpointSide::After => Kind::After,
        };
        let not_found = || {
            let side = match target.side {
                CheckpointSide::Before => "before",
                CheckpointSide::After => "after",
            };
            CheckpointError::NotFound(format!("{side} turn '{}'", target.turn_id))
        };
        if let Some(i) = meta
            .points
            .iter()
            .position(|p| p.turn_id == target.turn_id && p.kind == kind && p.tree.is_some())
        {
            return Ok(i);
        }
        let turn_points: Vec<&Point> = meta
            .points
            .iter()
            .filter(|p| p.turn_id == target.turn_id && p.kind != Kind::Restore)
            .collect();
        if turn_points.iter().any(|p| p.tree.is_some()) {
            return Err(not_found());
        }
        let pos = meta
            .points
            .iter()
            .position(|p| p.turn_id == target.turn_id && p.kind == Kind::Mark)
            .ok_or_else(not_found)?;
        if let Some(i) = (0..pos).rev().find(|&i| meta.points[i].tree.is_some()) {
            return Ok(i);
        }
        match (pos..meta.points.len()).find(|&i| meta.points[i].tree.is_some()) {
            Some(i) if meta.points[i].kind == Kind::Before => Ok(i),
            _ => Err(not_found()),
        }
    }

    fn restore_blocking(
        &self,
        instance: &str,
        request: RestoreRequest,
    ) -> Result<RestorePlan, CheckpointError> {
        self.ensure_ready().map_err(CheckpointError::Unavailable)?;
        let failed = CheckpointError::Failed;
        let _guard = self.guard();
        let mut meta = self.load(instance).map_err(failed)?;
        let latest = || {
            meta.points
                .iter()
                .rev()
                .find(|p| matches!(p.kind, Kind::Before | Kind::After))
                .map(|p| CheckpointTarget::after(&p.turn_id))
        };
        let target = request
            .to
            .clone()
            .or_else(|| meta.head.clone())
            .or_else(latest)
            .ok_or_else(|| CheckpointError::NotFound("this conversation, which has none".into()))?;
        let start = Self::resolve(&meta, &target)?;
        let target_tree = meta.points[start].tree.clone().unwrap_or_default();
        let now = self.snapshot().map_err(failed)?;
        let current = now.tree.clone();
        let current_excluded = now.excluded.clone();

        let points: Vec<&Point> = meta.points[start..]
            .iter()
            .filter(|p| p.tree.is_some())
            .collect();
        let mut agent = BTreeSet::new();
        let mut user = BTreeSet::new();
        let mut skip: BTreeSet<String> = current_excluded.into_iter().collect();
        for pair in points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let opens = matches!(a.kind, Kind::Before | Kind::Resume);
            let segment =
                if opens && matches!(b.kind, Kind::After | Kind::Pause) && a.turn_id == b.turn_id {
                    Segment::Agent
                } else if opens {
                    Segment::Both
                } else {
                    Segment::User
                };
            let paths = self
                .changed_paths(
                    a.tree.as_deref().unwrap_or_default(),
                    b.tree.as_deref().unwrap_or_default(),
                )
                .map_err(failed)?;
            if b.kind == Kind::Restore {
                let (restored, rest): (BTreeSet<String>, BTreeSet<String>) =
                    paths.into_iter().partition(|p| b.restored.contains(p));
                agent.extend(restored);
                if segment != Segment::User {
                    agent.extend(rest.iter().cloned());
                }
                user.extend(rest);
                continue;
            }
            if segment != Segment::User {
                agent.extend(paths.iter().cloned());
            }
            if segment != Segment::Agent {
                user.extend(paths);
            }
        }
        for point in &points {
            skip.extend(point.excluded.iter().cloned());
        }
        if let Some(last) = points.last() {
            let paths = self
                .changed_paths(last.tree.as_deref().unwrap_or_default(), &current)
                .map_err(failed)?;
            if matches!(last.kind, Kind::Before | Kind::Resume) {
                agent.extend(paths.iter().cloned());
            }
            user.extend(paths);
        }

        let force: BTreeSet<&str> = request.force.iter().map(String::as_str).collect();
        let mut changes = Vec::new();
        let mut planned = Vec::new();
        let mut conflicts = Vec::new();
        let mut unnamed = BTreeSet::new();
        for entry in self.diff(&current, &target_tree).map_err(failed)? {
            if skip.contains(&entry.path)
                || self.is_private(&entry.path)
                || entry.src_mode == GITLINK
                || entry.dst_mode == GITLINK
                || !agent.contains(&entry.path)
                || !safe_relative(&entry.path)
            {
                continue;
            }
            if !entry.utf8 {
                unnamed.insert(entry.path);
                continue;
            }
            if user.contains(&entry.path) && !force.contains(entry.path.as_str()) {
                conflicts.push(entry.path);
                continue;
            }
            let kind = match entry.status {
                'A' => FileChangeKind::Create,
                'D' => FileChangeKind::Delete,
                _ => FileChangeKind::Modify,
            };
            changes.push(FileChange {
                path: entry.path.clone(),
                kind,
            });
            planned.push(entry);
        }
        let mut skipped: Vec<SkippedPath> = Vec::new();
        let nested: BTreeSet<&String> = points
            .iter()
            .flat_map(|p| p.nested.iter())
            .chain(now.nested.iter())
            .collect();
        for path in nested {
            skipped.push(SkippedPath {
                path: path.clone(),
                reason: SkipReason::NestedRepository,
            });
        }
        for path in &skip {
            if !self.is_private(path) {
                skipped.push(SkippedPath {
                    path: path.clone(),
                    reason: SkipReason::TooLarge,
                });
            }
        }
        for path in unnamed {
            skipped.push(SkippedPath {
                path,
                reason: SkipReason::UnsupportedName,
            });
        }
        let mut plan = RestorePlan {
            target: target.clone(),
            changes,
            conflicts,
            skipped,
            applied: false,
        };
        if request.dry_run || !plan.conflicts.is_empty() || planned.is_empty() {
            return Ok(plan);
        }
        planned.sort_by(|a, b| {
            (b.status == 'D')
                .cmp(&(a.status == 'D'))
                .then_with(|| match a.status {
                    'D' => b.path.cmp(&a.path),
                    _ => a.path.cmp(&b.path),
                })
        });
        let deletes: BTreeSet<&str> = planned
            .iter()
            .filter(|e| e.status == 'D')
            .map(|e| e.path.as_str())
            .collect();
        let blocked: Vec<&str> = planned
            .iter()
            .filter(|e| e.status != 'D' && self.blocked(&e.path, &deletes))
            .map(|e| e.path.as_str())
            .collect();
        if !blocked.is_empty() {
            return Err(CheckpointError::Failed(format!(
                "nothing was restored, because something the restore can't remove is in the way of: {}",
                blocked.join(", ")
            )));
        }
        let mut errors = Vec::new();
        let mut restored = Vec::new();
        for entry in &planned {
            match self.apply(entry) {
                Ok(()) => restored.push(entry.path.clone()),
                Err(e) => errors.push(format!("{}: {e}", entry.path)),
            }
        }
        let snap = self.snapshot().map_err(failed)?;
        let mut point = Point::taken(&target.turn_id, Kind::Restore, snap);
        point.restored = restored;
        meta.points.push(point);
        meta.head = Some(target);
        self.save(instance, &meta).map_err(failed)?;
        if !errors.is_empty() {
            return Err(CheckpointError::Failed(format!(
                "some files could not be restored: {}",
                errors.join("; ")
            )));
        }
        plan.applied = true;
        Ok(plan)
    }

    fn blocked(&self, path: &str, deletes: &BTreeSet<&str>) -> bool {
        let mut prefix = String::new();
        let parts: Vec<&str> = path.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            match std::fs::symlink_metadata(self.root.join(&prefix)) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return !deletes.contains(prefix.as_str()),
                Err(_) => return false,
            }
        }
        let full = self.root.join(path);
        if !std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
            return false;
        }
        let mut stack = vec![full];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                return true;
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    return true;
                };
                let child = entry.path();
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(child);
                    continue;
                }
                let rel = child
                    .strip_prefix(&self.root)
                    .ok()
                    .and_then(|p| p.to_str())
                    .map(|p| p.replace(std::path::MAIN_SEPARATOR, "/"));
                if !rel.is_some_and(|r| deletes.contains(r.as_str())) {
                    return true;
                }
            }
        }
        false
    }

    fn apply(&self, entry: &Entry) -> Result<(), String> {
        let full = self.root.join(&entry.path);
        let existing = std::fs::symlink_metadata(&full).ok();
        if existing.as_ref().is_some_and(|m| m.is_dir()) {
            return Err("a directory is in the way".into());
        }
        if entry.status == 'D' {
            if existing.is_some() {
                std::fs::remove_file(&full).map_err(|e| e.to_string())?;
            }
            let mut dir = full.parent();
            while let Some(d) = dir {
                if d == self.root || std::fs::remove_dir(d).is_err() {
                    break;
                }
                dir = d.parent();
            }
            return Ok(());
        }
        let parent = full.parent().ok_or("no parent directory")?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let real_parent = std::fs::canonicalize(parent).map_err(|e| e.to_string())?;
        if !real_parent.starts_with(&self.root) {
            return Err("its directory leads outside the project".into());
        }
        let content = self.git(&["cat-file", "blob", &entry.dst_sha], None)?;
        let name = full
            .file_name()
            .ok_or("no file name")?
            .to_string_lossy()
            .into_owned();
        let tmp = real_parent.join(format!(".{name}.borril-restore-{}", std::process::id()));
        if entry.dst_mode == SYMLINK {
            let target = String::from_utf8_lossy(&content).into_owned();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &tmp).map_err(|e| e.to_string())?;
            #[cfg(not(unix))]
            std::fs::write(&tmp, target).map_err(|e| e.to_string())?;
        } else {
            std::fs::write(&tmp, &content).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let executable = entry.dst_mode == EXECUTABLE;
                let mode = match existing.as_ref().filter(|m| m.is_file()) {
                    Some(m) if executable => {
                        let mode = m.permissions().mode() & 0o7777;
                        mode | ((mode & 0o444) >> 2)
                    }
                    Some(m) => m.permissions().mode() & 0o7777 & !0o111,
                    None if executable => 0o755,
                    None => 0o644,
                };
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
                    .map_err(|e| e.to_string())?;
            }
        }
        std::fs::rename(&tmp, real_parent.join(&name)).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })
    }
}

pub(crate) struct CheckpointHooks {
    pub(crate) store: Arc<Store>,
}

#[async_trait]
impl HookHandler for CheckpointHooks {
    async fn after_turn(&self, input: AfterTurnInput) {
        let store = self.store.clone();
        let result =
            tokio::task::spawn_blocking(move || store.after(&input.instance_id, &input.turn_id))
                .await;
        if let Ok(Err(e)) = result {
            tracing::warn!(error = %e, "file checkpoint after the turn was not taken");
        }
    }

    async fn after_suspend(&self, input: SuspendInput) {
        let store = self.store.clone();
        let result = tokio::task::spawn_blocking(move || {
            store.waiting(&input.instance_id, &input.turn_id, Kind::Pause)
        })
        .await;
        if let Ok(Err(e)) = result {
            tracing::warn!(error = %e, "file checkpoint at the suspension was not taken");
        }
    }

    async fn before_resume(&self, input: SuspendInput) {
        let store = self.store.clone();
        let result = tokio::task::spawn_blocking(move || {
            store.waiting(&input.instance_id, &input.turn_id, Kind::Resume)
        })
        .await;
        if let Ok(Err(e)) = result {
            tracing::warn!(error = %e, "file checkpoint at the resumption was not taken");
        }
    }

    async fn after_head_move(&self, input: HeadMoveInput) {
        let store = self.store.clone();
        let result = tokio::task::spawn_blocking(move || store.head_moved(&input)).await;
        if let Ok(Err(e)) = result {
            tracing::warn!(error = %e, "file checkpoints did not follow the head move");
        }
    }
}

pub(crate) struct StoreCheckpoints {
    pub(crate) store: Arc<Store>,
}

#[async_trait]
impl FileCheckpoints for StoreCheckpoints {
    async fn list(&self, instance: &InstanceId) -> Result<Vec<CheckpointInfo>, CheckpointError> {
        let store = self.store.clone();
        let key = instance.canonical();
        crate::blocking::spawn_blocking(move || store.list_blocking(&key), CheckpointError::Failed)
            .await
    }

    async fn restore(
        &self,
        instance: &InstanceId,
        request: RestoreRequest,
    ) -> Result<RestorePlan, CheckpointError> {
        let store = self.store.clone();
        let key = instance.canonical();
        crate::blocking::spawn_blocking(
            move || store.restore_blocking(&key, request),
            CheckpointError::Failed,
        )
        .await
    }
}

pub(crate) async fn before_change(
    store: &Option<Arc<Store>>,
    instance: &InstanceId,
    turn_id: &str,
) {
    let Some(store) = store.clone() else {
        return;
    };
    let key = instance.canonical();
    let turn = turn_id.to_owned();
    let result = tokio::task::spawn_blocking(move || store.before(&key, &turn)).await;
    if let Ok(Err(e)) = result {
        tracing::warn!(error = %e, "file checkpoint before the change was not taken");
    }
}
