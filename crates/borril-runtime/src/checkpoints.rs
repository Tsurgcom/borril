use async_trait::async_trait;
use borril_kernel::InstanceId;
use serde::{Deserialize, Serialize};

/// Which side of a turn a file checkpoint was taken on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointSide {
    /// Before the turn's first change to the files.
    Before,
    /// When the turn ended.
    After,
}

/// A point in a conversation to restore files to: just before or just after one turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointTarget {
    /// The turn.
    pub turn_id: String,
    /// Before or after it.
    pub side: CheckpointSide,
}

impl CheckpointTarget {
    /// The files as they were before `turn_id` changed them, the point an undo of that turn
    /// returns to.
    pub fn before(turn_id: impl Into<String>) -> Self {
        Self {
            turn_id: turn_id.into(),
            side: CheckpointSide::Before,
        }
    }

    /// The files as `turn_id` left them, the point a redo of that turn returns to.
    pub fn after(turn_id: impl Into<String>) -> Self {
        Self {
            turn_id: turn_id.into(),
            side: CheckpointSide::After,
        }
    }
}

/// What [`BorrilRuntime::restore_files`](crate::BorrilRuntime::restore_files) should do.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreRequest {
    /// Where to restore to. `None` follows the conversation's head: before the first turn
    /// the last undo or edit took back, after the last turn a redo brought back, or else
    /// after the latest turn.
    #[serde(default)]
    pub to: Option<CheckpointTarget>,
    /// Only report what would change and what conflicts, and change nothing.
    #[serde(default)]
    pub dry_run: bool,
    /// Project-relative paths to restore even though they changed outside the agent.
    #[serde(default)]
    pub force: Vec<String>,
}

/// How a restore changes one file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    /// The file's content or mode goes back to the checkpoint's.
    Modify,
    /// The file is created again.
    Create,
    /// The file, which the agent created after the checkpoint, is removed.
    Delete,
}

/// One file a restore changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// Path relative to the project root, with `/` separators.
    pub path: String,
    /// What happens to it.
    pub kind: FileChangeKind,
}

/// Why a restore leaves a path alone that it might otherwise have put back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// A nested git repository or submodule, whose files are not checkpointed.
    NestedRepository,
    /// A file over the size limit, which is left out of snapshots.
    TooLarge,
    /// A file name that is not valid UTF-8, which a restore can't name exactly.
    UnsupportedName,
}

/// A path a restore does not put back, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedPath {
    /// Path relative to the project root, with `/` separators.
    pub path: String,
    /// Why it is left alone.
    pub reason: SkipReason,
}

/// What a restore changed, or would change in a dry run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePlan {
    /// The checkpoint the files are restored to.
    pub target: CheckpointTarget,
    /// Files the agent changed that the restore puts back, forced conflicts included.
    pub changes: Vec<FileChange>,
    /// Files the restore would put back but that changed outside the agent since, and
    /// that were not forced. While there are any, nothing is restored.
    pub conflicts: Vec<String>,
    /// Paths the restore can't cover, such as nested repositories, so a UI can say what
    /// stays as it is.
    #[serde(default)]
    pub skipped: Vec<SkippedPath>,
    /// Whether the files were changed. Always false for a dry run or when there are
    /// conflicts.
    pub applied: bool,
}

/// One turn with file checkpoints, as listed by
/// [`BorrilRuntime::list_checkpoints`](crate::BorrilRuntime::list_checkpoints).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointInfo {
    /// The turn.
    pub turn_id: String,
    /// When the turn's first checkpoint was taken, in milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// Whether the files before the turn are kept.
    pub before: bool,
    /// Whether the files after the turn are kept.
    pub after: bool,
    /// Project-relative paths the turn changed, when both sides are kept.
    pub changed: Vec<String>,
}

/// Why file checkpoints could not be listed or restored.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckpointError {
    /// The agent has no file checkpoints, or they can't work here, for example because
    /// `git` is not installed.
    #[error("file checkpoints are unavailable: {0}")]
    Unavailable(String),
    /// No checkpoint is kept for the turn asked for.
    #[error("no file checkpoint for {0}")]
    NotFound(String),
    /// The checkpoint store failed.
    #[error("file checkpoints failed: {0}")]
    Failed(String),
}

/// Snapshots of a project's files taken around turns, which a plugin provides so the host
/// can put files back after an undo, redo or edit.
///
/// A plugin registers one with
/// [`PluginRegistrar::file_checkpoints`](crate::PluginRegistrar::file_checkpoints) and
/// usually takes the snapshots from its own tools and hooks: before a turn first changes
/// files, from [`HookHandler::after_turn`](crate::HookHandler::after_turn), and it follows
/// the conversation's head through
/// [`HookHandler::after_head_move`](crate::HookHandler::after_head_move). The runtime never
/// restores files on its own; the host calls
/// [`BorrilRuntime::restore_files`](crate::BorrilRuntime::restore_files) once the user agrees.
#[async_trait]
pub trait FileCheckpoints: Send + Sync {
    /// Lists the turns of `instance` that have checkpoints, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`CheckpointError::Unavailable`] when checkpoints can't work here.
    async fn list(&self, instance: &InstanceId) -> Result<Vec<CheckpointInfo>, CheckpointError>;

    /// Restores the files of `instance`, or plans it when `request.dry_run` is set.
    ///
    /// Only files the agent changed are touched. A file that also changed outside the agent
    /// since is a conflict and blocks the restore unless it is forced. A file the agent did
    /// not create is never deleted.
    ///
    /// # Errors
    ///
    /// Returns [`CheckpointError::NotFound`] when the target has no checkpoint, and
    /// [`CheckpointError::Unavailable`] when checkpoints can't work here.
    async fn restore(
        &self,
        instance: &InstanceId,
        request: RestoreRequest,
    ) -> Result<RestorePlan, CheckpointError>;
}
