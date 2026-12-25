//! Messages to the agent of a running job.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Where a message to an agent is. It is delivered at most once and never sent again by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum MessageState {
    /// On its way to the node.
    Sent,
    /// The node has it.
    Received,
    /// The agent has it.
    Delivered,
    /// It did not reach the agent, and will not: it may be sent again.
    Failed,
    /// It may have reached the agent or not: the job ended, or the agent never said.
    Unknown,
}

impl MessageState {
    /// Whether nothing more happens to the message.
    pub fn is_final(self) -> bool {
        !matches!(self, Self::Sent | Self::Received)
    }
}
