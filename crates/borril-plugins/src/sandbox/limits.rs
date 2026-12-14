use borril_runtime::ToolError;
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub(crate) const LIMITS_FAILED: &str = "borril-sandbox: cannot apply resource limits";
pub(crate) const CGROUP_FAILED: &str = "borril-sandbox: cannot join the command cgroup";
pub(crate) const SETUP_FAILED_EXIT: i32 = 125;

const SIGXCPU: i32 = 24;
const SIGXFSZ: i32 = 25;

/// Resource limits for each command `bash` runs.
///
/// `None` leaves a resource unlimited, apart from limits the daemon process itself has. The
/// defaults are 60 seconds of CPU time, 1 GiB of memory, 256 processes, files of up to
/// 100 MiB and 1024 open files.
///
/// Without a cgroup ([`SandboxPlugin::cgroup`](crate::SandboxPlugin::cgroup)) the limits are
/// resource limits (`setrlimit`), which apply to each process separately: a command that
/// starts several processes can use the CPU time and memory limit once per process, up to
/// the process limit. With a cgroup, memory and the process count are limited for the
/// command as a whole.
///
/// # Examples
///
/// ```
/// use borril_plugins::{SandboxLimits, SandboxPlugin};
/// use std::time::Duration;
///
/// let sandbox = SandboxPlugin::new("/var/lib/my-app/sandbox").limits(SandboxLimits {
///     cpu_time: Some(Duration::from_secs(120)),
///     memory: Some(4 << 30),
///     ..SandboxLimits::default()
/// });
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SandboxLimits {
    /// CPU time each process may use. A process that reaches it gets `SIGXCPU`, and
    /// `SIGKILL` one second later if it is still running.
    pub cpu_time: Option<Duration>,
    /// Bytes of memory. Each process's private writable memory (`RLIMIT_DATA`) is limited to
    /// it, and so is each of the in-memory `/tmp` and `/dev/shm` file systems when bubblewrap
    /// supports `--size`. `RLIMIT_DATA` doesn't count shared memory mappings. With a cgroup
    /// it is also the command's total, shared memory included, and a command that exceeds it
    /// is killed.
    pub memory: Option<u64>,
    /// Processes and threads that may exist at once.
    pub processes: Option<u32>,
    /// Size in bytes of the largest file a process may write. Writing past it fails with
    /// `SIGXFSZ` or "File too large".
    pub file_size: Option<u64>,
    /// Files each process may have open at once.
    pub open_files: Option<u32>,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            cpu_time: Some(Duration::from_secs(60)),
            memory: Some(1 << 30),
            processes: Some(256),
            file_size: Some(100 << 20),
            open_files: Some(1024),
        }
    }
}

impl SandboxLimits {
    /// Returns limits that leave every resource unlimited.
    pub fn unlimited() -> Self {
        Self {
            cpu_time: None,
            memory: None,
            processes: None,
            file_size: None,
            open_files: None,
        }
    }

    pub(crate) fn describe(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(cpu) = self.cpu_time {
            parts.push(format!(
                "{} seconds of CPU time per process",
                cpu_seconds(cpu)
            ));
        }
        if let Some(memory) = self.memory {
            parts.push(format!("{} of memory", format_bytes(memory)));
        }
        if let Some(processes) = self.processes {
            parts.push(format!("{processes} processes"));
        }
        if let Some(size) = self.file_size {
            parts.push(format!("files of up to {}", format_bytes(size)));
        }
        if let Some(files) = self.open_files {
            parts.push(format!("{files} open files"));
        }
        match parts.len() {
            0 => None,
            1 => Some(parts.remove(0)),
            _ => {
                let last = parts.pop().unwrap_or_default();
                Some(format!("{} and {last}", parts.join(", ")))
            }
        }
    }
}

fn cpu_seconds(cpu: Duration) -> u64 {
    cpu.as_secs_f64().ceil().max(1.0) as u64
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [(&str, u32); 4] = [("TiB", 40), ("GiB", 30), ("MiB", 20), ("KiB", 10)];
    for (unit, shift) in UNITS {
        let size = 1u64 << shift;
        if bytes >= size {
            let whole = bytes / size;
            let tenths = (bytes % size) * 10 / size;
            return if tenths == 0 {
                format!("{whole} {unit}")
            } else {
                format!("{whole}.{tenths} {unit}")
            };
        }
    }
    format!("{bytes} bytes")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HostLimits {
    cpu: Option<u64>,
    data: Option<u64>,
    processes: Option<u64>,
    file_size: Option<u64>,
    open_files: Option<u64>,
}

impl HostLimits {
    pub(crate) fn read() -> Self {
        std::fs::read_to_string("/proc/self/limits")
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    fn parse(text: &str) -> Self {
        let hard = |name: &str| -> Option<u64> {
            text.lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|rest| rest.split_whitespace().nth(1))
                .and_then(|value| value.parse().ok())
        };
        Self {
            cpu: hard("Max cpu time"),
            data: hard("Max data size"),
            processes: hard("Max processes"),
            file_size: hard("Max file size"),
            open_files: hard("Max open files"),
        }
    }
}

fn clamp(value: u64, host: Option<u64>) -> u64 {
    host.map_or(value, |host| value.min(host))
}

pub(crate) fn preamble(limits: &SandboxLimits, host: &HostLimits) -> String {
    let mut steps: Vec<String> = Vec::new();
    if let Some(cpu) = limits.cpu_time {
        let soft = cpu_seconds(cpu);
        let hard = clamp(soft + 1, host.cpu);
        steps.push(format!("ulimit -t {hard}"));
        steps.push(format!("ulimit -S -t {}", soft.min(hard)));
    }
    if let Some(memory) = limits.memory {
        steps.push(format!(
            "ulimit -d {}",
            clamp(memory, host.data).div_ceil(1024).max(1)
        ));
    }
    if let Some(processes) = limits.processes {
        steps.push(format!(
            "ulimit -u {}",
            clamp(u64::from(processes), host.processes).max(1)
        ));
    }
    if let Some(size) = limits.file_size {
        steps.push(format!(
            "ulimit -f {}",
            (clamp(size, host.file_size) / 1024).max(1)
        ));
    }
    if let Some(files) = limits.open_files {
        steps.push(format!(
            "ulimit -n {}",
            clamp(u64::from(files), host.open_files).max(16)
        ));
    }
    let apply = if steps.is_empty() {
        String::new()
    } else {
        format!(
            "{{ {}; }} 2>/dev/null || {{ echo '{LIMITS_FAILED}' >&2; exit {SETUP_FAILED_EXIT}; }}; ",
            steps.join(" && ")
        )
    };
    format!("{apply}exec /bin/bash -lc \"$1\"")
}

pub(crate) fn cgroup_join_script() -> String {
    format!(
        "echo 0 > \"$1\" || {{ echo '{CGROUP_FAILED}' >&2; exit {SETUP_FAILED_EXIT}; }}; shift; exec \"$@\""
    )
}

pub(crate) fn check_cgroup_parent(parent: &Path, limits: &SandboxLimits) -> Result<(), ToolError> {
    let controllers = std::fs::read_to_string(parent.join("cgroup.subtree_control")).map_err(|e| {
        ToolError::model(format!(
            "sandbox unavailable: cannot read the cgroup '{}' ({e}). Configure a cgroup v2 \
             directory delegated to the daemon's user. Commands are never run without their limits.",
            parent.display()
        ))
    })?;
    let enabled: Vec<&str> = controllers.split_whitespace().collect();
    let mut missing = Vec::new();
    if limits.memory.is_some() && !enabled.contains(&"memory") {
        missing.push("+memory");
    }
    if limits.processes.is_some() && !enabled.contains(&"pids") {
        missing.push("+pids");
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(ToolError::model(format!(
        "sandbox unavailable: the cgroup '{}' does not enable the {} controller for its \
         children. Write '{}' to its cgroup.subtree_control; it must hold no processes itself. \
         Commands are never run without their limits.",
        parent.display(),
        missing
            .iter()
            .map(|c| c.trim_start_matches('+'))
            .collect::<Vec<_>>()
            .join(" and "),
        missing.join(" ")
    )))
}

pub(crate) struct CommandCgroup {
    dir: PathBuf,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CgroupEvents {
    pub(crate) oom_kills: u64,
    pub(crate) pids_refused: u64,
}

impl CommandCgroup {
    pub(crate) fn create(
        parent: &Path,
        limits: &SandboxLimits,
        counter: &AtomicU64,
    ) -> Result<Self, ToolError> {
        let unavailable = |what: &str, e: io::Error| {
            ToolError::model(format!(
                "sandbox unavailable: cannot {what} under the cgroup '{}' ({e}). Commands are \
                 never run without their limits.",
                parent.display()
            ))
        };
        let dir = loop {
            let n = counter.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("borril-{}-{n}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(unavailable("create a cgroup", e)),
            }
        };
        let cgroup = Self { dir };
        let mut settings: Vec<(&str, String, bool)> = Vec::new();
        if let Some(memory) = limits.memory {
            settings.push(("memory.max", memory.to_string(), true));
            settings.push(("memory.swap.max", "0".into(), false));
            settings.push(("memory.oom.group", "1".into(), false));
        }
        if let Some(processes) = limits.processes {
            settings.push(("pids.max", processes.to_string(), true));
        }
        for (file, value, required) in settings {
            match std::fs::write(cgroup.dir.join(file), value) {
                Ok(()) => {}
                Err(e) if !required && e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    let _ = std::fs::remove_dir(&cgroup.dir);
                    return Err(unavailable(&format!("set {file}"), e));
                }
            }
        }
        Ok(cgroup)
    }

    pub(crate) fn procs(&self) -> PathBuf {
        self.dir.join("cgroup.procs")
    }

    pub(crate) fn kill(&self) {
        let _ = std::fs::write(self.dir.join("cgroup.kill"), "1");
    }

    pub(crate) fn events(&self) -> CgroupEvents {
        let counter = |file: &str, key: &str| -> u64 {
            std::fs::read_to_string(self.dir.join(file))
                .ok()
                .and_then(|text| {
                    text.lines().find_map(|line| {
                        let (name, value) = line.split_once(' ')?;
                        (name == key).then(|| value.trim().parse().ok()).flatten()
                    })
                })
                .unwrap_or(0)
        };
        CgroupEvents {
            oom_kills: counter("memory.events", "oom_kill"),
            pids_refused: counter("pids.events", "max"),
        }
    }

    fn populated(&self) -> bool {
        std::fs::read_to_string(self.dir.join("cgroup.events"))
            .map(|text| text.lines().any(|line| line.trim() == "populated 1"))
            .unwrap_or(false)
    }

    pub(crate) async fn remove(self) {
        for attempt in 0..100 {
            if !self.populated() && std::fs::remove_dir(&self.dir).is_ok() {
                return;
            }
            if attempt == 10 {
                self.kill();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for CommandCgroup {
    fn drop(&mut self) {
        if self.dir.exists() {
            self.kill();
            let _ = std::fs::remove_dir(&self.dir);
        }
    }
}

pub(crate) struct Diagnosis {
    pub(crate) limit: &'static str,
    pub(crate) message: String,
}

pub(crate) fn diagnose(
    limits: &SandboxLimits,
    exit_code: Option<i32>,
    output: &str,
    cgroup: Option<CgroupEvents>,
) -> Vec<Diagnosis> {
    let mut found: Vec<Diagnosis> = Vec::new();
    let mut add = |limit: &'static str, message: String| {
        if !found.iter().any(|d| d.limit == limit) {
            found.push(Diagnosis { limit, message });
        }
    };
    let signal = exit_code.filter(|code| *code > 128).map(|code| code - 128);
    if let (Some(events), Some(memory)) = (cgroup, limits.memory)
        && events.oom_kills > 0
    {
        add(
            "memory",
            format!(
                "the command was killed because it used more than its {} memory limit",
                format_bytes(memory)
            ),
        );
    }
    if let (Some(events), Some(processes)) = (cgroup, limits.processes)
        && events.pids_refused > 0
    {
        add(
            "processes",
            format!(
                "the command tried to run more than {processes} processes or threads at once, \
                 so starting more failed"
            ),
        );
    }
    if let Some(cpu) = limits.cpu_time
        && signal == Some(SIGXCPU)
    {
        add(
            "cpu_time",
            format!(
                "exit code {} likely means a process was killed by SIGXCPU after using its {} \
                 seconds of CPU time",
                exit_code.unwrap_or_default(),
                cpu_seconds(cpu)
            ),
        );
    }
    if let Some(size) = limits.file_size
        && (signal == Some(SIGXFSZ)
            || output.contains("File too large")
            || output.contains("File size limit exceeded"))
    {
        add(
            "file_size",
            format!(
                "a process likely tried to write a file larger than the {} limit",
                format_bytes(size)
            ),
        );
    }
    if let Some(memory) = limits.memory
        && cgroup.is_none()
        && [
            "Cannot allocate memory",
            "MemoryError",
            "out of memory",
            "Out of memory",
            "bad_alloc",
        ]
        .iter()
        .any(|needle| output.contains(needle))
    {
        add(
            "memory",
            format!(
                "the output suggests a process ran out of memory; each process may use {}",
                format_bytes(memory)
            ),
        );
    }
    if let Some(processes) = limits.processes
        && (output.contains("fork: retry")
            || output.contains("fork: Resource temporarily unavailable")
            || output.contains("Cannot fork"))
    {
        add(
            "processes",
            format!(
                "the output suggests starting a process failed; at most {processes} processes \
                 or threads may run at once"
            ),
        );
    }
    if let Some(files) = limits.open_files
        && output.contains("Too many open files")
    {
        add(
            "open_files",
            format!("the output suggests a process reached its limit of {files} open files"),
        );
    }
    found
}

pub(crate) fn diagnoses_json(found: &[Diagnosis]) -> Value {
    Value::Array(
        found
            .iter()
            .map(|d| json!({"limit": d.limit, "message": d.message}))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_limits_parse_hard_values() {
        let text = "Limit                     Soft Limit           Hard Limit           Units     \n\
                    Max cpu time              unlimited            unlimited            seconds   \n\
                    Max file size             unlimited            unlimited            bytes     \n\
                    Max data size             unlimited            unlimited            bytes     \n\
                    Max processes             63438                63438                processes \n\
                    Max open files            1024                 4096                 files     \n";
        let host = HostLimits::parse(text);
        assert_eq!(host.cpu, None);
        assert_eq!(host.processes, Some(63438));
        assert_eq!(host.open_files, Some(4096));
    }

    #[test]
    fn preamble_clamps_to_the_host_and_fails_closed() {
        let host = HostLimits {
            open_files: Some(512),
            ..HostLimits::default()
        };
        let script = preamble(&SandboxLimits::default(), &host);
        assert!(
            script.contains("ulimit -t 61 && ulimit -S -t 60"),
            "{script}"
        );
        assert!(script.contains("ulimit -d 1048576"), "{script}");
        assert!(script.contains("ulimit -u 256"), "{script}");
        assert!(script.contains("ulimit -f 102400"), "{script}");
        assert!(script.contains("ulimit -n 512"), "{script}");
        assert!(
            script.contains(&format!("exit {SETUP_FAILED_EXIT}")),
            "{script}"
        );
        assert!(script.ends_with("exec /bin/bash -lc \"$1\""), "{script}");
        assert_eq!(
            preamble(&SandboxLimits::unlimited(), &host),
            "exec /bin/bash -lc \"$1\""
        );
    }

    #[test]
    fn limits_describe_themselves() {
        assert_eq!(
            SandboxLimits::default().describe().unwrap(),
            "60 seconds of CPU time per process, 1 GiB of memory, 256 processes, files of up \
             to 100 MiB and 1024 open files"
        );
        assert_eq!(SandboxLimits::unlimited().describe(), None);
        assert_eq!(format_bytes(1536 << 20), "1.5 GiB");
        assert_eq!(format_bytes(100), "100 bytes");
    }

    #[test]
    fn diagnosis_names_the_limit() {
        let limits = SandboxLimits::default();
        let cpu = diagnose(&limits, Some(152), "", None);
        assert_eq!(cpu[0].limit, "cpu_time");
        let size = diagnose(&limits, Some(1), "OSError: [Errno 27] File too large", None);
        assert_eq!(size[0].limit, "file_size");
        let oom = diagnose(
            &limits,
            Some(137),
            "",
            Some(CgroupEvents {
                oom_kills: 1,
                pids_refused: 0,
            }),
        );
        assert_eq!(oom.len(), 1);
        assert_eq!(oom[0].limit, "memory");
        assert!(diagnose(&limits, Some(0), "all good", None).is_empty());
        assert!(diagnose(&limits, Some(137), "", None).is_empty());
        assert!(diagnose(&SandboxLimits::unlimited(), Some(152), "MemoryError", None).is_empty());
    }
}
