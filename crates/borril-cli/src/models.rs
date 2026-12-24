//! `borril models`: updating the list of models and prices between releases.

use crate::cli::ModelsCommand;
use crate::sanitize::clean_line;
use crate::status::per_million;
use borril_plugins::fsutil::{AtomicPermissions, create_private_dir, write_atomic};
use borril_providers::models_dev::{download_models_dev, models_dev_update};
use borril_providers::{ModelCatalog, ModelInfo};
use borril_runtime::paths::models_update_path;
use borril_runtime::time::{now_epoch_ms, utc_date};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;

const SHOWN_PER_PROVIDER: usize = 10;

/// Runs a `borril models` command and returns what to print.
///
/// # Errors
///
/// Returns why the list could not be downloaded, read or written.
pub async fn command(command: ModelsCommand) -> Result<String, String> {
    let path = models_update_path(|name| std::env::var(name).ok())
        .ok_or("no home directory; set HOME or BORRIL_HOME")?;
    match command {
        ModelsCommand::Reset => match std::fs::remove_file(&path) {
            Ok(()) => Ok("Back to the built-in model list.\n".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok("Already using the built-in model list.\n".into())
            }
            Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
        },
        ModelsCommand::Update { dry_run, from } => {
            let raw = match &from {
                Some(file) => std::fs::read_to_string(file)
                    .map_err(|e| format!("cannot read {}: {e}", file.display()))?,
                None => download_models_dev()
                    .await
                    .map_err(|e| format!("cannot download the model list: {e}"))?,
            };
            update(&raw, &utc_date(now_epoch_ms()), &path, dry_run)
        }
    }
}

fn update(raw: &str, today: &str, path: &Path, dry_run: bool) -> Result<String, String> {
    let before = ModelCatalog::with_builtin_defaults();
    let _ = before.merge_update_file(path);
    let document = models_dev_update(raw, today).map_err(|e| e.to_string())?;
    let after = ModelCatalog::with_builtin_defaults();
    after.merge_document(&document);
    let report = changes(&before, &after);
    if dry_run {
        return Ok(match report.is_empty() {
            true => "The model list is up to date.\n".into(),
            false => format!("{report}\nNothing was changed.\n"),
        });
    }
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            create_private_dir(dir)?;
        }
        let bytes = serde_json::to_vec(&document)?;
        write_atomic(path, &bytes, AtomicPermissions::Private)
    };
    write().map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(match report.is_empty() {
        true => "The model list is up to date.\n".into(),
        false => format!(
            "{report}\nSaved. Sessions and daemons that are already running keep the old list \
             until they restart.\n"
        ),
    })
}

#[derive(PartialEq)]
struct Prices {
    normal: [f64; 4],
    long_prompt: Option<(u32, [f64; 4])>,
}

fn prices(model: &ModelInfo) -> Option<Prices> {
    model.pricing.map(|p| Prices {
        normal: [
            p.input_per_mtok_usd,
            p.output_per_mtok_usd,
            p.cached_read_per_mtok_usd,
            p.cache_write_per_mtok_usd,
        ],
        long_prompt: p.long_prompt.map(|long| {
            let prices = [
                long.input_per_mtok_usd,
                long.output_per_mtok_usd,
                long.cached_read_per_mtok_usd,
                long.cache_write_per_mtok_usd,
            ];
            (long.above_input_tokens, prices)
        }),
    })
}

fn describe(prices: Option<Prices>) -> String {
    let list = |prices: [f64; 4]| {
        let [input, output, read, write] = prices.map(per_million);
        format!("{input} in, {output} out, {read} cache read, {write} cache write")
    };
    match prices {
        Some(prices) => {
            let mut text = list(prices.normal);
            if let Some((tokens, long)) = prices.long_prompt {
                let _ = write!(text, "; {} above {tokens} prompt tokens", list(long));
            }
            text
        }
        None => "no price".into(),
    }
}

fn section(out: &mut String, title: &str, groups: BTreeMap<String, Vec<String>>) {
    if groups.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    let _ = writeln!(out, "{title}");
    for rows in groups.values() {
        for row in rows.iter().take(SHOWN_PER_PROVIDER) {
            let _ = writeln!(out, "  {row}");
        }
    }
    for (provider, rows) in &groups {
        if let Some(more) = rows
            .len()
            .checked_sub(SHOWN_PER_PROVIDER)
            .filter(|n| *n > 0)
        {
            let _ = writeln!(out, "  and {more} more from {provider}");
        }
    }
}

fn changes(before: &ModelCatalog, after: &ModelCatalog) -> String {
    let models = |catalog: &ModelCatalog| -> BTreeMap<(String, String), ModelInfo> {
        catalog
            .all_models()
            .into_iter()
            .map(|m| ((m.provider.clone(), m.id.clone()), m))
            .collect()
    };
    let (old, new) = (models(before), models(after));
    let name = |(provider, id): &(String, String)| clean_line(&format!("{provider}/{id}"));
    let mut added: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut priced = added.clone();
    let mut gone = added.clone();
    for (key, model) in &new {
        let Some(known) = old.get(key) else {
            added.entry(key.0.clone()).or_default().push(name(key));
            continue;
        };
        let (was, now) = (prices(known), prices(model));
        if was != now {
            let rows = priced.entry(key.0.clone()).or_default();
            rows.push(format!("{}\n    was {}", name(key), describe(was)));
            if let Some(row) = rows.last_mut() {
                let _ = write!(row, "\n    now {}", describe(now));
            }
        }
    }
    for key in old.keys().filter(|key| !new.contains_key(*key)) {
        gone.entry(key.0.clone()).or_default().push(name(key));
    }
    let mut out = String::new();
    section(&mut out, "New models:", added);
    section(&mut out, "New prices, per million tokens:", priced);
    section(&mut out, "No longer listed:", gone);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list(input: f64) -> String {
        let model = |family: &str| {
            json!({
                "name": "New", "family": family, "tool_call": true,
                "modalities": {"input": ["text"], "output": ["text"]},
                "limit": {"context": 1_000_000, "output": 128_000},
                "cost": {"input": input, "output": 20, "cache_read": 0.2, "cache_write": 5},
            })
        };
        json!({"anthropic": {"models": {
            "claude-opus-5-5": model("claude-opus"),
            "claude-opus-9": model("claude-opus"),
        }}})
        .to_string()
    }

    #[test]
    fn an_update_reports_a_new_price_for_long_prompts() {
        let dir = std::env::temp_dir().join(format!("borril-models-{}", uuid::Uuid::new_v4()));
        let mut tiered: serde_json::Value = serde_json::from_str(&list(4.0)).unwrap();
        tiered["anthropic"]["models"]["claude-opus-5-5"]["cost"]["tiers"] = json!([{
            "input": 8, "output": 30, "cache_read": 0.4, "cache_write": 10,
            "tier": {"type": "context", "size": 200_000},
        }]);
        let path = dir.join("models-update.json");
        let preview = update(&tiered.to_string(), "2999-01-01", &path, true).unwrap();
        assert!(
            preview.contains(
                "$5 cache write; $8 in, $30 out, $0.4 cache read, $10 cache write above 200000 \
                 prompt tokens"
            ),
            "{preview}"
        );
    }

    #[test]
    fn an_update_reports_what_changed_and_is_kept_unless_it_is_a_dry_run() {
        let dir = std::env::temp_dir().join(format!("borril-models-{}", uuid::Uuid::new_v4()));
        let path = dir.join("data").join("models-update.json");

        let preview = update(&list(6.0), "2999-01-01", &path, true).unwrap();
        assert!(preview.contains("  anthropic/claude-opus-9\n"), "{preview}");
        assert!(preview.contains("was $4 in, $20 out"), "{preview}");
        assert!(preview.contains("now $6 in, $20 out"), "{preview}");
        assert!(preview.ends_with("Nothing was changed.\n"), "{preview}");
        assert!(!path.exists());

        let saved = update(&list(6.0), "2999-01-01", &path, false).unwrap();
        assert!(saved.contains("Saved."), "{saved}");
        assert!(path.exists());
        assert_eq!(
            update(&list(6.0), "2999-01-02", &path, false).unwrap(),
            "The model list is up to date.\n"
        );

        assert!(update("not json", "2999-01-03", &path, false).is_err());
        assert!(path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
