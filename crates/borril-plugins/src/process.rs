//! Process helpers shared by Borril's plugins and agent.

use rustix::process::{Pid, Signal, kill_process_group};

/// Sends `SIGKILL` to the process group `pgid` when `pgid` is a valid positive process ID.
pub fn kill_group(pgid: i32) {
    if pgid > 0
        && let Some(pid) = Pid::from_raw(pgid)
    {
        let _ = kill_process_group(pid, Signal::KILL);
    }
}
