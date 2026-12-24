use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::views::NodeView;
use crate::ids::NodeName;

/// `POST /api/v1/nodes` (API token only): register a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AddNodeRequest {
    /// The new node's name. A name in use is `409 conflict`, as is `local` (the hub's own
    /// machine); the name of a node that was forgotten can be registered again.
    pub name: NodeName,
}

/// The answer to registering a node (`201 Created`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AddNodeResponse {
    /// The node.
    pub node: NodeName,
    /// Its token (`cnode1.<id>.<secret>`), a credential. The hub keeps only the key derived
    /// from it, so this is the only time it can be read. `Debug` leaves it out.
    pub token: String,
}

impl fmt::Debug for AddNodeResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddNodeResponse")
            .field("node", &self.node)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// The body of `POST /api/v1/nodes/{name}/drain`, `/resume` and `/forget`: an empty object,
/// or no body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeActionRequest {}

/// The answer to `drain` and `resume`. A caller that waits for the node's jobs polls the node
/// until `node.running` is 0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeActionResponse {
    /// The node after the request.
    pub node: NodeView,
    /// Whether the request changed anything (`false` if the node was already draining, or
    /// not draining).
    pub changed: bool,
}

/// The answer to `forget`: the node's token no longer works and it gets no more jobs. Its
/// history stays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ForgetNodeResponse {
    /// The node.
    pub node: NodeName,
    /// Whether the request changed anything (`false` if the node was already forgotten).
    pub changed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_token_is_not_logged() {
        let answer = AddNodeResponse {
            node: NodeName::new("mac-mini"),
            token: "cnode1.0123456789abcdef.secret".into(),
        };
        let text = format!("{answer:?}");
        assert!(
            text.contains("mac-mini") && !text.contains("secret"),
            "{text}"
        );
    }
}
