//! Requests an agent makes while it runs (approvals, questions) and how they are
//! answered: from the definition, immediately, never by waiting for a human
//! (architecture §4). Anything beyond the definition is denied and recorded as a step.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use colonyctl_platform::paths;
use colonyctl_protocol::domain::Permissions;

use crate::job::JobSpec;

/// Something the agent asks for during a turn.
///
/// Runtimes map their vendor's requests onto these kinds (Codex server requests such as
/// `item/commandExecution/requestApproval`, Claude Code permission prompts, ACP
/// `session/request_permission`) and keep the original in the raw archive.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentRequest {
    /// Run a command outside the sandbox, or with more rights than the sandbox gives.
    Command {
        /// The command line, for the record.
        command: String,
        /// Its working directory, if given.
        cwd: Option<PathBuf>,
        /// The agent's reason, if given. Untrusted text.
        reason: Option<String>,
    },
    /// Change specific files. A request that names no files (for example one that only
    /// refers to an item id) is mapped with an empty list and denied; a request for a
    /// writable root or broader write access is [`AgentRequest::Permissions`].
    FileChange {
        /// The files, absolute or relative to the working directory.
        paths: Vec<PathBuf>,
        /// The agent's reason, if given. Untrusted text.
        reason: Option<String>,
    },
    /// Call a tool of an MCP server.
    McpToolCall {
        /// The server's name.
        server: String,
        /// The tool's name.
        tool: String,
    },
    /// Broader permissions for the rest of the turn or session (network access, more
    /// paths, an additional writable root).
    Permissions {
        /// What is asked for, for the record.
        description: String,
    },
    /// A question for the user (a Codex user-input request, an MCP elicitation).
    Question {
        /// The question, for the record. Untrusted text.
        prompt: String,
    },
    /// A request this version does not know.
    Other {
        /// The vendor's method or request type.
        method: String,
    },
}

/// The answer to an [`AgentRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Decision {
    /// Allowed by the definition.
    Allow,
    /// Not covered by the definition; the agent continues without it.
    Deny {
        /// Why, for the step that records it.
        reason: String,
    },
}

impl Decision {
    /// Whether the request is allowed.
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }

    fn deny(reason: &str) -> Self {
        Self::Deny {
            reason: reason.to_owned(),
        }
    }
}

/// Answers requests from what the definition allows.
///
/// | Request | Allowed when |
/// |---|---|
/// | `command` | permissions are `full-access` |
/// | `file_change` | `full-access`, or `workspace-write` and at least one path, every one of them inside the working directory once resolved (symbolic links, junctions and case followed) |
/// | `mcp_tool_call` | the server is one of the job's MCP servers |
/// | `permissions` | `full-access` |
/// | `question`, `other` | never: nobody is there to answer |
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalPolicy {
    permissions: Permissions,
    working_dir: PathBuf,
    mcp_servers: BTreeSet<String>,
}

impl ApprovalPolicy {
    /// A policy with explicit inputs.
    pub fn new(
        permissions: Permissions,
        working_dir: PathBuf,
        mcp_servers: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            permissions,
            working_dir,
            mcp_servers: mcp_servers.into_iter().collect(),
        }
    }

    /// The policy for a job: its permission level, working directory and MCP servers.
    pub fn for_job(job: &JobSpec) -> Self {
        let definition = job.definition();
        Self::new(
            definition.permissions,
            job.working_dir.clone(),
            definition.mcp.keys().cloned(),
        )
    }

    /// The permission level.
    pub fn permissions(&self) -> Permissions {
        self.permissions
    }

    /// Answers a request.
    pub fn decide(&self, request: &AgentRequest) -> Decision {
        let full = self.permissions == Permissions::FullAccess;
        match request {
            AgentRequest::Command { .. } if full => Decision::Allow,
            AgentRequest::Command { .. } => {
                Decision::deny("commands outside the sandbox need `full-access` permissions")
            }
            AgentRequest::FileChange { .. } if full => Decision::Allow,
            AgentRequest::FileChange { paths, .. }
                if self.permissions == Permissions::WorkspaceWrite
                    && !paths.is_empty()
                    && paths.iter().all(|p| self.inside_working_dir(p)) =>
            {
                Decision::Allow
            }
            AgentRequest::FileChange { .. } => Decision::deny(
                "file changes need `workspace-write` (inside the working directory) or `full-access`",
            ),
            AgentRequest::McpToolCall { server, .. } if self.mcp_servers.contains(server) => {
                Decision::Allow
            }
            AgentRequest::McpToolCall { .. } => {
                Decision::deny("the MCP server is not part of the job's definition")
            }
            AgentRequest::Permissions { .. } if full => Decision::Allow,
            AgentRequest::Permissions { .. } => {
                Decision::deny("broader permissions need `full-access`")
            }
            AgentRequest::Question { .. } => {
                Decision::deny("the job runs unattended; nobody can answer questions")
            }
            AgentRequest::Other { .. } => Decision::deny("unknown request"),
        }
    }

    /// Whether the path, taken relative to the working directory, lies inside it once both
    /// are resolved ([`paths::resolve`]: symbolic links and junctions followed, `.` and
    /// `..` refused, case ignored on Windows and macOS). Anything that cannot be resolved
    /// is outside.
    fn inside_working_dir(&self, path: &Path) -> bool {
        let full = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.working_dir.join(path)
        };
        match (paths::resolve(&self.working_dir), paths::resolve(&full)) {
            (Ok(root), Ok(target)) => paths::is_within(&target, &root),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_out_of_the_working_directory_are_outside() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let work = dir.path().join("work");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&work).unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir_all(&outside).unwrap_or_else(|e| panic!("{e}"));
        let policy = ApprovalPolicy::new(Permissions::WorkspaceWrite, work.clone(), []);
        let request = |path: PathBuf| AgentRequest::FileChange {
            paths: vec![path],
            reason: None,
        };
        assert!(policy.decide(&request("new/file.txt".into())).is_allowed());
        assert!(!policy.decide(&request("a/../../x".into())).is_allowed());
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, work.join("link")).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, work.join("link")).is_ok();
        if linked {
            assert!(!policy.decide(&request("link/x".into())).is_allowed());
            assert!(
                !policy
                    .decide(&request(work.join("link").join("x")))
                    .is_allowed()
            );
        }
    }

    fn policy(permissions: Permissions) -> ApprovalPolicy {
        let root = std::env::temp_dir().join("work");
        ApprovalPolicy::new(permissions, root, ["mobile".to_owned()])
    }

    #[test]
    fn decisions_follow_the_definition() {
        let command = AgentRequest::Command {
            command: "rm -rf /".into(),
            cwd: None,
            reason: None,
        };
        assert!(
            !policy(Permissions::WorkspaceWrite)
                .decide(&command)
                .is_allowed()
        );
        assert!(
            policy(Permissions::FullAccess)
                .decide(&command)
                .is_allowed()
        );

        let inside = AgentRequest::FileChange {
            paths: vec!["src/main.rs".into()],
            reason: None,
        };
        let outside = AgentRequest::FileChange {
            paths: vec!["../other/file".into()],
            reason: None,
        };
        assert!(
            policy(Permissions::WorkspaceWrite)
                .decide(&inside)
                .is_allowed()
        );
        assert!(
            !policy(Permissions::WorkspaceWrite)
                .decide(&outside)
                .is_allowed()
        );
        assert!(!policy(Permissions::ReadOnly).decide(&inside).is_allowed());
        let unnamed = AgentRequest::FileChange {
            paths: vec![],
            reason: None,
        };
        assert!(
            !policy(Permissions::WorkspaceWrite)
                .decide(&unnamed)
                .is_allowed()
        );

        let own = AgentRequest::McpToolCall {
            server: "mobile".into(),
            tool: "tap".into(),
        };
        let foreign = AgentRequest::McpToolCall {
            server: "payments".into(),
            tool: "pay".into(),
        };
        assert!(policy(Permissions::ReadOnly).decide(&own).is_allowed());
        assert!(
            !policy(Permissions::FullAccess)
                .decide(&foreign)
                .is_allowed()
        );

        let question = AgentRequest::Question {
            prompt: "Which one?".into(),
        };
        assert!(
            !policy(Permissions::FullAccess)
                .decide(&question)
                .is_allowed()
        );
    }
}
