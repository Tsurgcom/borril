#![allow(dead_code)]

use borril_runtime::store::postgres::drop_schema;
use borril_runtime::{PostgresOptions, PostgresStore};

pub fn url() -> Option<String> {
    let url = std::env::var("BORRIL_TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.is_empty());
    if url.is_none() {
        eprintln!("skipped: BORRIL_TEST_POSTGRES_URL is not set");
    }
    url
}

pub struct PgSchema {
    pub url: String,
    pub schema: String,
}

impl PgSchema {
    pub fn new(url: &str) -> Self {
        Self {
            url: url.to_string(),
            schema: format!("borril_t_{}", uuid::Uuid::new_v4().simple()),
        }
    }

    pub async fn open(&self) -> PostgresStore {
        PostgresStore::connect_with_options(
            &self.url,
            PostgresOptions {
                schema: Some(self.schema.clone()),
                max_connections: 4,
                ..PostgresOptions::default()
            },
        )
        .await
        .expect("connect to the test database")
    }
}

impl Drop for PgSchema {
    fn drop(&mut self) {
        let url = self.url.clone();
        let schema = self.schema.clone();
        let _ = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("cleanup runtime");
            if let Err(e) = runtime.block_on(drop_schema(&url, &schema)) {
                eprintln!("could not drop test schema {schema}: {e}");
            }
        })
        .join();
    }
}
