#![cfg(feature = "postgres")]

mod pg_support;

use async_trait::async_trait;
use borril_runtime::PostgresStore;
use borril_runtime::store::conformance::{ConformanceBackend, run_conformance};
use pg_support::PgSchema;

struct Postgres(String);

#[async_trait]
impl ConformanceBackend for Postgres {
    type Store = PostgresStore;
    type Location = PgSchema;

    async fn create(&self) -> (PostgresStore, PgSchema) {
        let schema = PgSchema::new(&self.0);
        (schema.open().await, schema)
    }

    async fn reopen(&self, store: PostgresStore, location: &PgSchema) -> PostgresStore {
        drop(store);
        location.open().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_conforms() {
    let Some(url) = pg_support::url() else {
        return;
    };
    run_conformance(&Postgres(url)).await;
}
