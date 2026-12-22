//! Who dispatches: the dispatcher identity the CLI and the MCP server send with dispatch,
//! stop and cancel requests (`docs/api.md` §6), and the refusal to dispatch from inside a
//! job.

use colonyctl_protocol::api::{CLAUDE_CODE_SESSION_ENV_VAR, CODEX_TURN_METADATA_KEY, JOB_ENV_VAR};
use colonyctl_protocol::domain::{Dispatcher, DispatcherKind};
use colonyctl_protocol::ids::{SessionId, TurnId};
use serde_json::{Map, Value};

use crate::failure::Failure;

/// The environment variables that decide the identity, read once at start-up. Empty
/// values count as unset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Environment {
    /// `CLAUDE_CODE_SESSION_ID`: set by Claude Code for the commands it runs.
    pub claude_code_session: Option<String>,
    /// `COLONYCTL_JOB_ID`: set by the node in every agent process.
    pub job_id: Option<String>,
}

impl Environment {
    /// Reads the variables from this process's environment.
    pub fn capture() -> Self {
        let read = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        Self {
            claude_code_session: read(CLAUDE_CODE_SESSION_ENV_VAR),
            job_id: read(JOB_ENV_VAR),
        }
    }

    /// Fails with `dispatch_inside_job` when this process runs inside a job. Not a
    /// security boundary: it only prevents agents from dispatching by accident.
    pub fn refuse_inside_job(&self) -> Result<(), Failure> {
        match &self.job_id {
            Some(job) => Err(Failure::inside_job(job)),
            None => Ok(()),
        }
    }

    /// The identity of the CLI: the Claude Code session that runs it, otherwise `cli`.
    pub fn cli_dispatcher(&self) -> Dispatcher {
        self.claude_code_dispatcher().unwrap_or(Dispatcher {
            kind: DispatcherKind::Cli,
            session_id: None,
            turn_id: None,
        })
    }

    /// The identity of an MCP tool call with request `_meta` `meta`: the Codex thread
    /// and turn from `x-codex-turn-metadata`, otherwise the Claude Code session that
    /// started the server, otherwise `other`.
    pub fn mcp_dispatcher(&self, meta: &Map<String, Value>) -> Dispatcher {
        codex_dispatcher(meta)
            .or_else(|| self.claude_code_dispatcher())
            .unwrap_or(Dispatcher {
                kind: DispatcherKind::Other,
                session_id: None,
                turn_id: None,
            })
    }

    fn claude_code_dispatcher(&self) -> Option<Dispatcher> {
        self.claude_code_session.as_ref().map(|session| Dispatcher {
            kind: DispatcherKind::ClaudeCode,
            session_id: Some(SessionId::new(session.clone())),
            turn_id: None,
        })
    }
}

/// The Codex identity from `_meta["x-codex-turn-metadata"]`: an object with `thread_id`
/// and `turn_id` (spike S1), also accepted when sent as a JSON string.
fn codex_dispatcher(meta: &Map<String, Value>) -> Option<Dispatcher> {
    let metadata = match meta.get(CODEX_TURN_METADATA_KEY)? {
        Value::String(text) => serde_json::from_str::<Value>(text).ok()?,
        other => other.clone(),
    };
    let text = |key: &str| {
        metadata
            .get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let thread = text("thread_id")?;
    Some(Dispatcher {
        kind: DispatcherKind::Codex,
        session_id: Some(SessionId::new(thread)),
        turn_id: text("turn_id").map(TurnId::new),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn meta(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }

    #[test]
    fn cli_identity() {
        let env = Environment::default();
        assert_eq!(env.cli_dispatcher().kind, DispatcherKind::Cli);
        assert_eq!(env.cli_dispatcher().session_id, None);
        let env = Environment {
            claude_code_session: Some("8f2c".into()),
            job_id: None,
        };
        let dispatcher = env.cli_dispatcher();
        assert_eq!(dispatcher.kind, DispatcherKind::ClaudeCode);
        assert_eq!(dispatcher.session_id, Some(SessionId::new("8f2c")));
        assert_eq!(dispatcher.turn_id, None);
    }

    #[test]
    fn mcp_identity_prefers_the_codex_turn() {
        let env = Environment {
            claude_code_session: Some("8f2c".into()),
            job_id: None,
        };
        let codex = meta(json!({
            "x-codex-turn-metadata": {"thread_id": "th-1", "turn_id": "tu-2", "other": 1}
        }));
        let dispatcher = env.mcp_dispatcher(&codex);
        assert_eq!(dispatcher.kind, DispatcherKind::Codex);
        assert_eq!(dispatcher.session_id, Some(SessionId::new("th-1")));
        assert_eq!(dispatcher.turn_id, Some(TurnId::new("tu-2")));

        let as_text = meta(json!({
            "x-codex-turn-metadata": "{\"thread_id\":\"th-3\",\"turn_id\":\"tu-4\"}"
        }));
        assert_eq!(
            env.mcp_dispatcher(&as_text).session_id,
            Some(SessionId::new("th-3"))
        );

        // No thread id: fall back to the server's environment.
        let broken = meta(json!({"x-codex-turn-metadata": {"turn_id": "tu"}}));
        assert_eq!(env.mcp_dispatcher(&broken).kind, DispatcherKind::ClaudeCode);
        let none = Environment::default().mcp_dispatcher(&Map::new());
        assert_eq!(none.kind, DispatcherKind::Other);
        assert_eq!(none.session_id, None);
    }

    #[test]
    fn inside_a_job() {
        assert!(Environment::default().refuse_inside_job().is_ok());
        let env = Environment {
            claude_code_session: None,
            job_id: Some("12".into()),
        };
        let failure = env.refuse_inside_job().err().unwrap_or_else(|| panic!());
        assert_eq!(failure.code(), "dispatch_inside_job");
        assert_eq!(failure.exit_code(), 7);
    }
}
