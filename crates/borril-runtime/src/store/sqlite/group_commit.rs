use crate::store::StoreError;
use rusqlite::Connection;
use std::fs::File;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use tokio::sync::oneshot;

type Release = Box<dyn FnOnce(Result<(), StoreError>) + Send>;
type Job = Box<dyn FnOnce(Result<&mut Connection, StoreError>) -> Release + Send>;

const SYNC_FAILED: &str =
    "the write-ahead log could not be synced to disk; reopen the database to continue";

#[derive(Default)]
struct Progress {
    committed: AtomicU64,
    synced: AtomicU64,
    failed: AtomicBool,
}

struct Pending {
    commit: u64,
    release: Release,
}

pub(super) struct Executor {
    jobs: Option<mpsc::Sender<Job>>,
    thread: Option<JoinHandle<()>>,
}

impl Executor {
    pub(super) fn start(conn: Connection, sync_wal: Option<PathBuf>) -> Result<Self, StoreError> {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let thread = std::thread::Builder::new()
            .name("borril-sqlite".into())
            .spawn(move || match sync_wal {
                Some(wal) => run_grouped(conn, inbox, wal),
                None => run_direct(conn, inbox),
            })
            .map_err(|e| StoreError::Db(format!("could not start the sqlite thread: {e}")))?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
        })
    }

    pub(super) async fn run<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let (reply, result) = oneshot::channel();
        let job: Job = Box::new(move |conn| {
            let outcome = conn.and_then(|conn| {
                catch_unwind(AssertUnwindSafe(|| f(conn)))
                    .unwrap_or_else(|_| Err(StoreError::Db("sqlite call panicked".into())))
            });
            Box::new(move |durable| {
                let _ = reply.send(durable.and(outcome));
            })
        });
        let stopped = || StoreError::Db("the sqlite thread stopped".into());
        self.jobs
            .as_ref()
            .ok_or_else(stopped)?
            .send(job)
            .map_err(|_| stopped())?;
        result.await.map_err(|_| stopped())?
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_direct(mut conn: Connection, inbox: mpsc::Receiver<Job>) {
    for job in inbox {
        job(Ok(&mut conn))(Ok(()));
    }
}

fn run_grouped(mut conn: Connection, inbox: mpsc::Receiver<Job>, wal: PathBuf) {
    let progress = Arc::new(Progress::default());
    let (to_sync, pending) = mpsc::channel::<Pending>();
    let syncer = {
        let progress = progress.clone();
        std::thread::Builder::new()
            .name("borril-wal-sync".into())
            .spawn(move || {
                let mut file = None;
                sync_commits(pending, &progress, || sync_wal(&wal, &mut file));
            })
    };
    let Ok(syncer) = syncer else {
        return;
    };
    for job in inbox {
        let before = conn.total_changes();
        let release = if progress.failed.load(Ordering::Acquire) {
            job(Err(sync_failed()))
        } else {
            job(Ok(&mut conn))
        };
        let mut commit = progress.committed.load(Ordering::Acquire);
        if conn.total_changes() != before {
            commit += 1;
            progress.committed.store(commit, Ordering::Release);
        }
        let durable = progress.synced.load(Ordering::Acquire) >= commit;
        if durable && !progress.failed.load(Ordering::Acquire) {
            release(Ok(()));
        } else if to_sync.send(Pending { commit, release }).is_err() {
            break;
        }
    }
    drop(to_sync);
    let _ = syncer.join();
}

fn sync_failed() -> StoreError {
    StoreError::Db(SYNC_FAILED.into())
}

fn sync_wal(path: &Path, file: &mut Option<File>) -> std::io::Result<()> {
    let opened = match file.take() {
        Some(opened) => opened,
        None => File::options().read(true).write(true).open(path)?,
    };
    opened.sync_data()?;
    *file = Some(opened);
    Ok(())
}

fn sync_commits(
    pending: mpsc::Receiver<Pending>,
    progress: &Progress,
    mut sync: impl FnMut() -> std::io::Result<()>,
) {
    let mut batch = Vec::new();
    while let Ok(first) = pending.recv() {
        batch.push(first);
        batch.extend(pending.try_iter());
        let target = progress.committed.load(Ordering::Acquire);
        if progress.synced.load(Ordering::Acquire) < target
            && !progress.failed.load(Ordering::Acquire)
        {
            match sync() {
                Ok(()) => progress.synced.store(target, Ordering::Release),
                Err(error) => {
                    tracing::error!(%error, "could not sync the write-ahead log");
                    progress.failed.store(true, Ordering::Release);
                }
            }
        }
        let synced = progress.synced.load(Ordering::Acquire);
        let failed = progress.failed.load(Ordering::Acquire);
        for item in batch.drain(..) {
            debug_assert!(failed || item.commit <= synced);
            (item.release)(if failed { Err(sync_failed()) } else { Ok(()) });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn pending(commit: u64) -> (Pending, oneshot::Receiver<Result<(), StoreError>>) {
        let (tx, rx) = oneshot::channel();
        let release: Release = Box::new(move |durable| {
            let _ = tx.send(durable);
        });
        (Pending { commit, release }, rx)
    }

    #[test]
    fn commits_waiting_together_share_one_sync() {
        let progress = Progress::default();
        progress.committed.store(3, Ordering::Release);
        let (tx, rx) = mpsc::channel();
        let mut results = Vec::new();
        for commit in 1..=3 {
            let (item, result) = pending(commit);
            tx.send(item).unwrap();
            results.push(result);
        }
        drop(tx);
        let mut syncs = 0;
        sync_commits(rx, &progress, || {
            syncs += 1;
            Ok(())
        });
        assert_eq!(syncs, 1);
        for mut result in results {
            assert!(result.try_recv().unwrap().is_ok());
        }
    }

    #[test]
    fn nothing_is_released_before_its_sync_ends() {
        let progress = Progress::default();
        progress.committed.store(1, Ordering::Release);
        let (tx, rx) = mpsc::channel();
        let (item, mut result) = pending(1);
        tx.send(item).unwrap();
        drop(tx);
        sync_commits(rx, &progress, || {
            assert!(result.try_recv().is_err());
            Ok(())
        });
        assert!(result.try_recv().unwrap().is_ok());
    }

    #[test]
    fn a_failed_sync_fails_every_waiting_commit_and_is_never_retried() {
        let progress = Progress::default();
        progress.committed.store(1, Ordering::Release);
        let (tx, rx) = mpsc::channel();
        let (first, mut first_result) = pending(1);
        tx.send(first).unwrap();
        let mut late = Some(tx);
        let mut late_result = None;
        let mut syncs = 0;
        sync_commits(rx, &progress, || {
            syncs += 1;
            let (item, result) = pending(2);
            progress.committed.store(2, Ordering::Release);
            late.take().unwrap().send(item).unwrap();
            late_result = Some(result);
            Err(std::io::Error::other("disk gone"))
        });
        assert_eq!(syncs, 1);
        assert!(first_result.try_recv().unwrap().is_err());
        assert!(late_result.unwrap().try_recv().unwrap().is_err());
    }

    #[tokio::test]
    async fn a_panicking_call_rolls_back_and_the_store_keeps_working() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (v INTEGER)").unwrap();
        let executor = Executor::start(conn, None).unwrap();
        let panicked: Result<(), StoreError> = executor
            .run(|conn| {
                let tx = conn.transaction().unwrap();
                tx.execute("INSERT INTO t VALUES (1)", []).unwrap();
                panic!("boom")
            })
            .await;
        assert!(panicked.is_err());
        let rows = tokio::time::timeout(
            Duration::from_secs(5),
            executor.run(|conn| {
                conn.query_row("SELECT COUNT(*) FROM t", [], |r| r.get::<_, i64>(0))
                    .map_err(|e| StoreError::Db(e.to_string()))
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(rows, 0);
    }
}
