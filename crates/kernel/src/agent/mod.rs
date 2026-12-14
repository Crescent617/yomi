#[allow(clippy::module_inception)]
mod agent;
mod bg_task;
mod cancel;
mod interceptor;
mod loop_detect;
mod message_buffer;
mod stream_collector;
mod turn;
mod types;

pub use turn::Turn;

pub use agent::{Agent, AgentInput};
pub use bg_task::{BackgroundShellTask, BackgroundTaskKind, BgTaskGuard, BgTaskTracker};
pub use cancel::{is_cancelled_error, CancelToken};
pub use interceptor::{InterceptCtx, Interceptors, TodoReminderInterceptor, UserMsgInterceptor};
pub use loop_detect::{LoopGuard, LoopSignal};
pub use message_buffer::MessageBuffer;
pub use stream_collector::{StreamCollectionResult, StreamCollectorState};
pub(crate) use types::DEFAULT_SYSTEM_PROMPT;
pub use types::{
    ActiveTurn, AgentConfig, AgentError, AgentExecutionContext, AgentShared, AgentSpawnArgs,
    AgentState, SubAgentMode,
};
