//! How a store's schema is upgraded, shared by SQLite and PostgreSQL.

use super::sqlite::SCHEMA_VERSION;
use std::path::PathBuf;

/// What each schema version added, for `borrild upgrade --check` and its report.
pub const SCHEMA_STEPS: &[(i32, &str)] = &[
    (16, "per-instance permission mode and cleared-taint marker"),
    (
        17,
        "per-user daily spend caps, and indexes for spend by user and by subagent root",
    ),
    (
        18,
        "whether each artifact's source was trusted, and the model and reasoning effort the host or the user chose for each instance, and log entries that hold the session context frozen for each context epoch",
    ),
];

/// The schema version this build reads and writes.
pub const CURRENT_SCHEMA_VERSION: i32 = SCHEMA_VERSION;

/// The steps that take a store from version `from` to `to`, oldest first.
pub fn steps_between(from: i32, to: i32) -> Vec<String> {
    ((from + 1)..=to)
        .map(|version| {
            let what = SCHEMA_STEPS
                .iter()
                .find(|(v, _)| *v == version)
                .map_or("earlier schema changes", |(_, what)| what);
            format!("v{version}: {what}")
        })
        .collect()
}

pub(crate) fn newer_message(what: &str, version: i32) -> String {
    format!(
        "{what} has schema version {version}, newer than this build's {SCHEMA_VERSION}: it was written by a newer Borril, so upgrade Borril to use it"
    )
}

pub(crate) fn older_message(what: &str, version: i32) -> String {
    format!(
        "{what} has schema version {version} and needs upgrading to {SCHEMA_VERSION}: run borrild upgrade --db {what}, or open it once with a development borrild or borril repl, which back it up and upgrade it"
    )
}

pub(crate) fn explicit_message(what: &str, version: i32) -> String {
    format!(
        "{what} has schema version {version} and this build uses {SCHEMA_VERSION}; it is not upgraded on open here: run borrild upgrade --db {what} (add --check to see the steps first), then start again"
    )
}

/// Where a store stands against this build's schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaStatus {
    /// The database's schema version; 0 for a file with no Borril tables yet.
    pub current: i32,
    /// The schema version this build uses.
    pub target: i32,
}

/// What an upgrade did: [`SqliteStore::upgrade_file`] or `PostgresStore::upgrade`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpgradeReport {
    /// The version before the upgrade.
    pub from: i32,
    /// The version after it.
    pub to: i32,
    /// The verified copy a SQLite upgrade took first; `None` for PostgreSQL or when nothing
    /// changed.
    pub backup: Option<PathBuf>,
    /// The upgrade steps that ran, oldest first.
    pub steps: Vec<String>,
}
