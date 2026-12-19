//! Tool projection wire helpers.

use super::tool_mode::ToolProjectionPlan;
use crate::types::ToolDefinition;
use std::collections::HashMap;
use std::sync::Arc;

/// Map `flush_after_index` to delta bucket.
pub fn deltas_by_index(plan: &ToolProjectionPlan) -> HashMap<usize, &[Arc<ToolDefinition>]> {
    plan.deltas
        .iter()
        .map(|(idx, tools)| (*idx, tools.as_slice()))
        .collect()
}

/// Sorted tool names.
pub fn sorted_tool_names(tools: &[Arc<ToolDefinition>]) -> Vec<String> {
    let mut names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
    names.sort();
    names
}

/// Deterministic `tool_search_call` id.
pub fn tool_search_call_id(flush_after_index: usize, names: &[String]) -> String {
    let seed = format!("yomi_tool_load:{flush_after_index}:{}", names.join(","));
    let hash = blake3::hash(seed.as_bytes()).to_hex();
    format!("yomi_tool_load_{}", &hash.as_str()[..16])
}

#[cfg(test)]
#[path = "tool_wire_test.rs"]
mod tests;
