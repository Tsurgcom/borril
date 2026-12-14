use std::path::PathBuf;

use async_trait::async_trait;
use borril_runtime::SqliteStore;
use borril_runtime::store::conformance::{ConformanceBackend, run_conformance};

struct InMemory;

#[async_trait]
impl ConformanceBackend for InMemory {
    type Store = SqliteStore;
    type Location = ();

    async fn create(&self) -> (SqliteStore, ()) {
        (SqliteStore::open_in_memory().unwrap(), ())
    }

    async fn reopen(&self, _location: &()) -> Option<SqliteStore> {
        None
    }

    fn durable(&self) -> bool {
        false
    }
}

struct TempDb(PathBuf);

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let mut path = self.0.clone().into_os_string();
            path.push(suffix);
            let _ = std::fs::remove_file(path);
        }
    }
}

struct FileBacked;

#[async_trait]
impl ConformanceBackend for FileBacked {
    type Store = SqliteStore;
    type Location = TempDb;

    async fn create(&self) -> (SqliteStore, TempDb) {
        let path = std::env::temp_dir().join(format!(
            "borril-conformance-{}.db",
            uuid::Uuid::new_v4().simple()
        ));
        (SqliteStore::open_file(&path).unwrap(), TempDb(path))
    }

    async fn reopen(&self, location: &TempDb) -> Option<SqliteStore> {
        Some(SqliteStore::open_file(&location.0).unwrap())
    }

    fn durable(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn in_memory_sqlite_conforms() {
    run_conformance(&InMemory).await;
}

#[tokio::test]
async fn file_backed_sqlite_conforms() {
    run_conformance(&FileBacked).await;
}
