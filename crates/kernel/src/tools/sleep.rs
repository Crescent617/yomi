//! Sleep tool for synchronous waiting.
//!
//! This tool allows the agent to pause execution for a specified duration.
//! Unlike the reminder tool, this blocks synchronously and returns when the
//! delay has elapsed.
//!
//! When an input bus is available, the sleep wakes up early if a steer
//! message (e.g. a background shell result, reminder, or subagent message)
//! arrives for the current session, so the agent can react promptly instead
//! of sleeping through it.

use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

use crate::agent::AgentInput;
use crate::comms::InputBus;
use crate::tools::{Tool, ToolExecCtx};
use crate::types::{Result, SessionId, ToolOutput};

pub const SLEEP_TOOL_NAME: &str = "sleep";

/// Tool for synchronous sleeping / waiting.
pub struct SleepTool {
    /// Input bus used to wake the sleep early when new input arrives for the
    /// current session. `None` in contexts without a bus (e.g. subagents).
    input_bus: Option<Arc<InputBus>>,
}

impl SleepTool {
    /// Create a new sleep tool.
    pub fn new(input_bus: Option<Arc<InputBus>>) -> Self {
        Self { input_bus }
    }
}

/// Only steer messages that the current turn can actually consume before its next
/// model call wake a sleeping agent early: plain steer (background shell output,
/// reminders, subagent messages, human steer) and same-source task steer. Steer
/// belonging to a different task (or a `TaskNotice` not merged into this turn)
/// would stay queued in `DuringTurn` — waking for it used to tell the model
/// "a message arrived" while nothing was injected. User input and control signals
/// are left queued and `Cancel` still works via the cancel token.
fn should_wake(input: &AgentInput, current_origin: Option<&crate::types::InputOrigin>) -> bool {
    match input {
        AgentInput::Steer { origin, .. } => {
            crate::comms::steer_accepted_during_turn(origin.as_ref(), current_origin)
        }
        _ => false,
    }
}

#[async_trait]
impl Tool for SleepTool {
    fn name(&self) -> &'static str {
        SLEEP_TOOL_NAME
    }

    fn desc(&self) -> &'static str {
        "Sleep for a specified number of seconds. Use when an external process needs time to settle or requires waiting. Wakes up early when a steer message the current turn can handle arrives (background shell results, reminders, or steers for this task), not for unrelated tasks' steers."
    }

    fn schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                    "seconds": {
                        "type": "integer",
                        "description": "Number of seconds to sleep. Keep reasonable (1 - 3600).",
                        "minimum": 1,
                        "maximum": 3600
                    }
            },
            "required": ["seconds"]
        })
    }

    async fn exec(&self, args: Value, ctx: ToolExecCtx<'_>) -> Result<ToolOutput> {
        let delay = args["seconds"]
            .as_u64()
            .ok_or_else(|| crate::types::KernelError::tool("seconds must be a positive integer"))?;

        if delay > 3600 {
            return Err(crate::types::KernelError::tool(
                "seconds must be between 1 and 3600 (inclusive)",
            ));
        }

        // Subscribe BEFORE starting the timer: registration is synchronous,
        // so any steer published after this point is seen by `recv_wake`.
        // The subscription is a fan-out peek: messages are still queued to
        // the session mailbox by the conductor and processed after we return.
        let current_origin = ctx.turn_origin.clone();
        let mut subscriber = self.input_bus.as_ref().map(|bus| {
            bus.subscribe_filtered(SessionId::from(ctx.session_id.clone()), move |input| {
                should_wake(input, current_origin.as_ref())
            })
        });

        let start = tokio::time::Instant::now();
        tokio::select! {
            () = sleep(Duration::from_secs(delay)) => {
                Ok(ToolOutput::text(format!("Slept for {delay} seconds")))
            }
            () = ctx.cancelled() => {
                let elapsed = start.elapsed().as_secs();
                Ok(ToolOutput::text(format!(
                    "Sleep cancelled after {elapsed} seconds (planned {delay} seconds, not completed)"
                )))
            }
            _input = recv_wake(&mut subscriber) => {
                let elapsed = start.elapsed().as_secs();
                Ok(ToolOutput::text(format!(
                    "Sleep interrupted after {elapsed} seconds (planned {delay} seconds): a steer message arrived for this session. It will be processed next."
                )))
            }
        }
    }
}

/// Wait for a wake-worthy input. Pends forever when there is no subscriber
/// or the bus closes, so the timer/cancel branches decide the outcome.
async fn recv_wake(subscriber: &mut Option<crate::comms::InputBusSubscriber>) -> AgentInput {
    match subscriber {
        Some(sub) => match sub.recv().await {
            Some((_, input)) => input,
            // Bus closed; never resolve so the timer/cancel branches decide.
            None => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

#[cfg(test)]
#[path = "sleep_test.rs"]
mod tests;
