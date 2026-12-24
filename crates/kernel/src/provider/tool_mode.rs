//! Mid-conversation tool declaration modes and projection planning.
//!
//! `tools` passed to `Provider::stream` is always the caller's current `declared`
//! set. Non-`TopLevel` modes split it into an unchanging `baseline` plus deltas
//! anchored at positions derived from `_meta["tool_additions"]`.

use super::ModelConfig;
use crate::config::ModelProvider;
use crate::tools::exposure::added_tool_names;
use crate::types::{Message, Role, ToolDefinition};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

/// User-configurable `models[].tool_support` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolSupportConfig {
    /// Pick a verified wire format by provider, endpoint and model id.
    Auto,
    /// Always send the full active tool list in top-level `tools`.
    None,
    /// Chat Completions: emit `{"role":"system","tools":[...]}` additions (Kimi).
    SystemTools,
    /// Responses: declare every active tool via `additional_tools` input items.
    AdditionalTools,
    /// Responses: synthetic `tool_search_call`/`tool_search_output` deltas.
    ToolSearch,
    /// Anthropic: inline `tool_addition` blocks plus `inline-tools` beta header.
    InlineTools,
}

impl Default for ToolSupportConfig {
    fn default() -> Self {
        Self::Auto
    }
}

/// Resolved wire-level tool declaration mode (never `Auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolWireMode {
    TopLevel,
    SystemTools,
    AdditionalTools,
    ToolSearch,
    InlineTools,
}

impl ToolWireMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TopLevel => "top_level",
            Self::SystemTools => "system_tools",
            Self::AdditionalTools => "additional_tools",
            Self::ToolSearch => "tool_search",
            Self::InlineTools => "inline_tools",
        }
    }
}

/// OpenAI Responses model ids from pi `OPENAI_TOOL_SEARCH_MODEL_IDS` (pi prefers
/// `additional_tools` over `tool_search` for these via `getResponsesToolSupport`).
const OPENAI_ADDITIONAL_TOOLS_MODEL_IDS: &[&str] = &[
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
    "gpt-6.2-astra",
    "gpt-6.2-sol",
    "gpt-6.3-astra",
];

static CLAUDE_MID_CONVO_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"^claude-opus-(?:4[.-]8|5(?:[.-]5)?)(?:-\d{8})?$",
        r"^claude-(?:sonnet|haiku)-5[.-]5(?:-\d{8})?$",
        r"^claude-(?:fable|mythos)-5(?:[.-][12])?(?:-\d{8})?$",
    ]
    .into_iter()
    .map(|p| Regex::new(p).expect("valid static regex"))
    .collect()
});

fn endpoint_host(endpoint: &str) -> Option<String> {
    let ep = if endpoint.is_empty() {
        "https://api.openai.com/v1"
    } else {
        endpoint
    };
    reqwest::Url::parse(ep)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
}

fn is_kimi_host(host: Option<&str>) -> bool {
    host.is_some_and(|h| {
        h == "api.kimi.com"
            || h.ends_with(".kimi.com")
            || h == "api.moonshot.ai"
            || h == "api.moonshot.cn"
    })
}

fn is_kimi_system_tools_model(model_id: &str) -> bool {
    let id = model_id.to_ascii_lowercase();
    id.starts_with("kimi-k3") || id == "kimi-for-coding"
}

fn supports_claude_mid_convo_changes(model_id: &str) -> bool {
    let mut id = model_id.to_ascii_lowercase();
    if let Some(rest) = id
        .strip_prefix("~anthropic/")
        .or_else(|| id.strip_prefix("anthropic/"))
    {
        id = rest.to_string();
    }
    CLAUDE_MID_CONVO_RES.iter().any(|re| re.is_match(&id))
}

/// Effective `tool_support` for a session: `auto` only opts into incremental
/// wire formats when deferred tools are active; without defer it stays TopLevel.
pub fn session_tool_support(
    configured: ToolSupportConfig,
    defer_active: bool,
) -> ToolSupportConfig {
    if matches!(configured, ToolSupportConfig::Auto) && !defer_active {
        ToolSupportConfig::None
    } else {
        configured
    }
}

/// Resolve `ToolSupportConfig` into a concrete `ToolWireMode`. Explicit modes
/// that do not match `config.provider` fall back to `TopLevel` safely. Agent and
/// `btw` sessions pass `tool_support` through `session_tool_support` first so
/// `Auto` only selects incremental formats when deferred tools are active.
pub fn resolve_tool_wire_mode(config: &ModelConfig) -> ToolWireMode {
    match config.tool_support {
        ToolSupportConfig::None => return ToolWireMode::TopLevel,
        ToolSupportConfig::SystemTools => {
            return if config.provider == ModelProvider::OpenAI {
                ToolWireMode::SystemTools
            } else {
                ToolWireMode::TopLevel
            };
        }
        ToolSupportConfig::AdditionalTools => {
            return if config.provider == ModelProvider::OpenAIResponse {
                ToolWireMode::AdditionalTools
            } else {
                ToolWireMode::TopLevel
            };
        }
        ToolSupportConfig::ToolSearch => {
            return if config.provider == ModelProvider::OpenAIResponse {
                ToolWireMode::ToolSearch
            } else {
                ToolWireMode::TopLevel
            };
        }
        ToolSupportConfig::InlineTools => {
            return if config.provider == ModelProvider::Anthropic {
                ToolWireMode::InlineTools
            } else {
                ToolWireMode::TopLevel
            };
        }
        ToolSupportConfig::Auto => {}
    }

    let host = endpoint_host(&config.endpoint);
    match config.provider {
        ModelProvider::OpenAI => {
            if is_kimi_host(host.as_deref()) && is_kimi_system_tools_model(&config.model_id) {
                ToolWireMode::SystemTools
            } else {
                ToolWireMode::TopLevel
            }
        }
        ModelProvider::OpenAIResponse => {
            let is_openai_host = host.as_deref().is_some_and(|h| h == "api.openai.com");
            if is_openai_host
                && OPENAI_ADDITIONAL_TOOLS_MODEL_IDS.contains(&config.model_id.as_str())
            {
                ToolWireMode::AdditionalTools
            } else if host.as_deref() == Some("api.kimi.com")
                && config.model_id == "kimi-for-coding"
            {
                ToolWireMode::AdditionalTools
            } else {
                ToolWireMode::TopLevel
            }
        }
        ModelProvider::Anthropic => {
            if host.as_deref() == Some("api.anthropic.com")
                && supports_claude_mid_convo_changes(&config.model_id)
            {
                ToolWireMode::InlineTools
            } else {
                ToolWireMode::TopLevel
            }
        }
        // Gemini only supports top-level `tools` declarations.
        ModelProvider::Gemini => ToolWireMode::TopLevel,
    }
}

/// Baseline + position-anchored deltas derived from `messages` and `tools`.
#[derive(Debug, Clone)]
pub struct ToolProjectionPlan {
    /// Active tools never unlocked via `_meta`, sorted by name.
    pub baseline: Vec<Arc<ToolDefinition>>,
    /// `(flush_after_index, tools)` in increasing `flush_after_index` order.
    /// Emit items right after converting `messages[flush_after_index]`.
    pub deltas: Vec<(usize, Vec<Arc<ToolDefinition>>)>,
    /// Non-additive history (an `_meta` unlock is missing from `tools`): caller
    /// must emit `TopLevel` (body and headers), ignoring incremental modes.
    pub force_top_level: bool,
}

/// Boundary rule: never emit between an assistant tool-call batch and its tool
/// results, nor inside a contiguous tool-result run. Skip `System`/`Internal`
/// when checking what follows so hidden messages don't create split points.
fn is_flush_boundary(messages: &[Arc<Message>], i: usize) -> bool {
    !messages[i + 1..]
        .iter()
        .find(|m| !matches!(m.role, Role::System | Role::Internal))
        .is_some_and(|m| m.role == Role::Tool)
}

/// Build a deterministic projection plan. Guarantees `baseline ∪ all deltas`
/// equals `tools` (deduplicated by name) and buckets are non-overlapping.
/// `Role::Internal` messages never anchor or carry buckets. If `_meta` unlocks a
/// name absent from `tools` (blocklist/reload/unload shrink), returns a
/// `TopLevel` plan with `force_top_level = true` (`deltas` empty, all `tools` in
/// `baseline`).
#[must_use]
pub fn plan_tool_projection(
    messages: &[Arc<Message>],
    tools: &[Arc<ToolDefinition>],
) -> ToolProjectionPlan {
    let mut sorted_tools = tools.to_vec();
    sorted_tools.sort_by(|a, b| a.name.cmp(&b.name));
    sorted_tools.dedup_by(|a, b| a.name == b.name);

    let by_name: HashMap<&str, &Arc<ToolDefinition>> =
        sorted_tools.iter().map(|t| (t.name.as_str(), t)).collect();

    let mut first_anchor: HashMap<String, usize> = HashMap::new();
    let mut has_missing = false;
    for (i, m) in messages.iter().enumerate() {
        if m.role == Role::Internal {
            continue;
        }
        for name in added_tool_names(m) {
            if by_name.contains_key(name.as_str()) {
                first_anchor.entry(name).or_insert(i);
            } else {
                has_missing = true;
            }
        }
    }
    if has_missing {
        return ToolProjectionPlan {
            baseline: sorted_tools,
            deltas: Vec::new(),
            force_top_level: true,
        };
    }

    let baseline: Vec<Arc<ToolDefinition>> = sorted_tools
        .iter()
        .filter(|t| !first_anchor.contains_key(t.name.as_str()))
        .cloned()
        .collect();

    let mut grouped: BTreeMap<usize, Vec<Arc<ToolDefinition>>> = BTreeMap::new();
    let mut flush_cache: HashMap<usize, usize> = HashMap::new();
    for (name, idx) in first_anchor {
        let flush_idx = *flush_cache.entry(idx).or_insert_with(|| {
            (idx..messages.len())
                .find(|j| messages[*j].role != Role::Internal && is_flush_boundary(messages, *j))
                .unwrap_or_else(|| messages.len().saturating_sub(1))
        });
        if let Some(def) = by_name.get(name.as_str()) {
            grouped.entry(flush_idx).or_default().push((*def).clone());
        }
    }
    let deltas = grouped
        .into_iter()
        .map(|(idx, mut list)| {
            list.sort_by(|a, b| a.name.cmp(&b.name));
            (idx, list)
        })
        .collect();

    ToolProjectionPlan {
        baseline,
        deltas,
        force_top_level: false,
    }
}

/// Cache of `(endpoint, model_id, mode)` that failed with HTTP 400 and succeeded
/// on a `TopLevel` retry. `new()` is isolated per instance; `shared()` is the
/// process-wide cache used by `create_provider_for_model` across providers.
#[derive(Debug, Clone)]
pub struct ToolProjectionFallback {
    degraded: Arc<Mutex<HashSet<(String, String, ToolWireMode)>>>,
}

static SHARED: LazyLock<ToolProjectionFallback> = LazyLock::new(ToolProjectionFallback::new);

impl Default for ToolProjectionFallback {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolProjectionFallback {
    pub fn new() -> Self {
        Self {
            degraded: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Process-wide shared fallback cache.
    pub fn shared() -> Self {
        SHARED.clone()
    }

    fn key(config: &ModelConfig, mode: ToolWireMode) -> (String, String, ToolWireMode) {
        (config.endpoint.clone(), config.model_id.clone(), mode)
    }

    /// Effective mode for this request after applying remembered 400 degrades.
    pub fn effective_mode(&self, config: &ModelConfig, requested: ToolWireMode) -> ToolWireMode {
        if requested == ToolWireMode::TopLevel {
            return ToolWireMode::TopLevel;
        }
        let Ok(guard) = self.degraded.lock() else {
            return requested;
        };
        if guard.contains(&Self::key(config, requested)) {
            ToolWireMode::TopLevel
        } else {
            requested
        }
    }

    /// Record a confirmed degrade (incremental 400 followed by `TopLevel` 2xx);
    /// returns true only on the first mark (safe to log once).
    pub fn mark_degraded(&self, config: &ModelConfig, mode: ToolWireMode) -> bool {
        if mode == ToolWireMode::TopLevel {
            return false;
        }
        let Ok(mut guard) = self.degraded.lock() else {
            return false;
        };
        let inserted = guard.insert(Self::key(config, mode));
        if inserted {
            tracing::info!(
                model = %config.model_id,
                endpoint = %config.endpoint,
                mode = mode.as_str(),
                "tool projection retry with top-level tools succeeded after HTTP 400; caching degrade"
            );
        }
        inserted
    }
}

#[cfg(test)]
#[path = "tool_mode_test.rs"]
mod tests;
