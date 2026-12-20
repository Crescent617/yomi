use crate::args::GlobalArgs;
use anyhow::Result;
use kernel::config::Config;
use std::path::PathBuf;
use std::sync::LazyLock;

/// Global debug mode flag, initialized from DEBUG=1 environment variable
pub static DEBUG_MODE: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("DEBUG").is_ok_and(|v| v == "1" || v.to_lowercase().contains('t'))
});

/// Load configuration from the specified path or discover default locations.
///
/// Resolution order:
/// 1. Explicit `config_path` (from `--config` / `-c` CLI arg)
/// 2. `YOMI_CONFIG` environment variable
/// 3. `~/.yomi/config.toml`
/// 4. Environment variables only
pub fn load_config(config_path: Option<&PathBuf>) -> Result<Config> {
    let mut config = if let Some(path) = config_path {
        Config::from_file(path)?
    } else {
        Config::discover_file()
            .map(|path| Config::from_file(&path))
            .transpose()?
            .unwrap_or_default()
    };

    config.inject_env()?;
    config.apply_env_overrides();
    config.finalize();
    config.validate()?;
    Ok(config)
}

/// Get a value from a JSON value by dot path (e.g., "`agent.default_model`", "`models.0.max_tokens`").
pub fn get_nested_value<'a>(
    value: &'a serde_json::Value,
    key: &str,
) -> Option<&'a serde_json::Value> {
    let mut current = value;

    for part in key.split('.') {
        current = match current {
            serde_json::Value::Array(arr) => part.parse::<usize>().ok().and_then(|i| arr.get(i))?,
            _ => current.get(part)?,
        };
    }

    Some(current)
}

/// Set a value in a TOML document by dot path (e.g., "`agent.max_iterations`",
/// "`models.0.max_tokens`"), preserving decor/comments of existing entries.
pub fn set_nested_value(doc: &mut toml_edit::DocumentMut, key: &str, value: &str) -> Result<()> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.iter().any(|p| p.is_empty()) {
        anyhow::bail!("Empty config key segment in '{key}'");
    }

    let parsed_value = if let Ok(b) = value.parse::<bool>() {
        toml_edit::Value::from(b)
    } else if let Ok(n) = value.parse::<i64>() {
        toml_edit::Value::from(n)
    } else if let Ok(f) = value.parse::<f64>() {
        toml_edit::Value::from(f)
    } else {
        toml_edit::Value::from(value)
    };

    set_table_like_path(doc.as_table_mut(), &parts, parsed_value)
}

fn set_item_path(
    item: &mut toml_edit::Item,
    parts: &[&str],
    value: toml_edit::Value,
) -> Result<()> {
    if let Some(aot) = item.as_array_of_tables_mut() {
        let (first, rest) = parts
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("Missing key after array index"))?;
        let idx: usize = first
            .parse()
            .map_err(|_| anyhow::anyhow!("Expected numeric array index, got '{first}'"))?;
        let len = aot.len();
        let table = aot
            .get_mut(idx)
            .ok_or_else(|| anyhow::anyhow!("Array index {idx} out of bounds (len {len})"))?;
        if rest.is_empty() {
            anyhow::bail!(
                "Cannot replace [[table]] element without a field (got index {idx}); specify a field after the index"
            );
        }
        return set_table_like_path(table, rest, value);
    }
    if let Some(arr) = item.as_array_mut() {
        let (first, rest) = parts
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("Missing key after array index"))?;
        let idx: usize = first
            .parse()
            .map_err(|_| anyhow::anyhow!("Expected numeric array index, got '{first}'"))?;
        let len = arr.len();
        if rest.is_empty() {
            if idx >= len {
                anyhow::bail!("Array index {idx} out of bounds (len {len})");
            }
            arr.replace(idx, value);
            return Ok(());
        }
        let elem = arr
            .get_mut(idx)
            .ok_or_else(|| anyhow::anyhow!("Array index {idx} out of bounds (len {len})"))?;
        let inline = elem.as_inline_table_mut().ok_or_else(|| {
            anyhow::anyhow!(
                "Array element {idx} is not a table (cannot set nested key in non-table element)"
            )
        })?;
        return set_table_like_path(inline, rest, value);
    }
    if item.is_none() {
        *item = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let table = item
        .as_table_like_mut()
        .ok_or_else(|| anyhow::anyhow!("Cannot set nested value in non-table"))?;
    set_table_like_path(table, parts, value)
}

fn set_table_like_path(
    table: &mut dyn toml_edit::TableLike,
    parts: &[&str],
    value: toml_edit::Value,
) -> Result<()> {
    let (first, rest) = parts
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("Empty config key"))?;
    if rest.is_empty() {
        if let Some(existing) = table.get_mut(first) {
            let decor = existing.as_value().map(|v| v.decor().clone());
            let mut nv = value;
            if let Some(d) = decor {
                *nv.decor_mut() = d;
            }
            *existing = toml_edit::Item::Value(nv);
        } else {
            table.insert(first, toml_edit::Item::Value(value));
        }
        return Ok(());
    }
    let child = table
        .entry(first)
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
    set_item_path(child, rest, value)
}

/// Get the data directory from global args
pub fn data_dir(global: &GlobalArgs) -> Result<PathBuf> {
    let config = load_config(global.config.as_ref())?;
    Ok(config.data_dir)
}

/// Open storage with configuration from global args
pub async fn open_storage(global: &GlobalArgs) -> Result<kernel::StorageSet> {
    let config = load_config(global.config.as_ref())?;
    kernel::StorageSet::open_with_config(&config.data_dir, &config)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to open storage: {e}"))
}

/// Resolve working directory from global args
/// Uses the provided dir or falls back to current directory
pub fn resolve_working_dir(global: &GlobalArgs) -> Result<PathBuf> {
    let dir = match global.dir.clone() {
        Some(d) => d,
        None => std::env::current_dir()?,
    };
    Ok(dir.canonicalize()?)
}

/// Maximum stdin size to prevent OOM (400KB)
const MAX_STDIN_SIZE: u64 = 400 * 1024;

/// Combine prompt and piped stdin: both present wraps stdin in a code fence.
pub fn combine_prompt_stdin(prompt: Option<String>, stdin: Option<String>) -> Option<String> {
    match (prompt, stdin) {
        (Some(p), Some(s)) => Some(format!("{p}\n\n```\n{s}\n```")),
        (Some(p), None) => Some(p),
        (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

/// Read piped stdin (non-TTY only), capped at 400KB. Returns None on TTY,
/// empty input, or read failure (logged).
pub async fn read_piped_stdin() -> Option<String> {
    use std::io::{IsTerminal, Read as _};

    if std::io::stdin().is_terminal() {
        return None;
    }
    // Read stdin in a blocking thread to avoid blocking the async runtime.
    match tokio::task::spawn_blocking(move || {
        let mut buffer = String::with_capacity((MAX_STDIN_SIZE as usize).min(8192));
        let mut stdin = std::io::stdin().take(MAX_STDIN_SIZE);
        match stdin.read_to_string(&mut buffer) {
            Ok(0) => None,
            Ok(n) => {
                // Only warn if we actually hit the limit (more data waiting).
                if n >= MAX_STDIN_SIZE as usize {
                    let mut extra = [0u8; 1];
                    if std::io::stdin().read(&mut extra).is_ok_and(|n| n > 0) {
                        tracing::warn!("Stdin truncated at {}KB limit", MAX_STDIN_SIZE / 1024);
                    }
                }
                let trimmed = buffer.trim_end().to_string();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            }
            Err(e) => {
                tracing::warn!("Failed to read stdin: {e}");
                None
            }
        }
    })
    .await
    {
        Ok(content) => content,
        Err(e) => {
            tracing::warn!("Stdin reading task panicked: {e}");
            None
        }
    }
}
