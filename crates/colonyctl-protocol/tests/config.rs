//! Parsing `colonyctl.toml` and `node.toml`.

use std::collections::BTreeMap;

use colonyctl_protocol::config::{
    ConfigError, HubConfig, McpCommandRule, McpRefusal, NodeConfig, mcp_url_allowed,
};
use colonyctl_protocol::domain::{
    Permissions, RuntimeId, SnapshotMcpServer, VerdictMode, node_secret_refs,
};
use colonyctl_protocol::ids::{AgentName, NodeName, RepoName, ResourceName};

/// The example from `docs/architecture.md` §4, verbatim.
const ARCHITECTURE_EXAMPLE: &str = r#"
[agents.android-tester]
runtime = "codex"                          # or "claude-code", or "acp:gemini"
model = "gpt-6.2-sol"
effort = "medium"
instructions = "prompts/android-tester.md"
skills = ["api-test-kit"]
mcp = ["mobile"]
permissions = "workspace-write"
requires = { resources = ["phone"] }
verdict = "structured"                     # the agent must report its verdict in a fixed format

[mcp.mobile]
command = "npx"
args = ["-y", "some-mobile-mcp"]
env = { TOKEN = "${node:MOBILE_TOKEN}" }   # resolved on the node from the OS credential store
"#;

#[test]
fn parses_the_architecture_example() {
    let config = HubConfig::from_toml_str(ARCHITECTURE_EXAMPLE).unwrap_or_else(|e| panic!("{e}"));
    let agent = &config.agents[&AgentName::new("android-tester")];
    assert_eq!(agent.runtime, RuntimeId::Codex);
    assert_eq!(agent.model.as_deref(), Some("gpt-6.2-sol"));
    assert_eq!(agent.effort.as_ref().map(|e| e.as_str()), Some("medium"));
    assert_eq!(
        agent.instructions.as_deref(),
        Some("prompts/android-tester.md")
    );
    assert_eq!(agent.skills, vec!["api-test-kit".to_owned()]);
    assert_eq!(agent.mcp, vec!["mobile".to_owned()]);
    assert_eq!(agent.permissions, Permissions::WorkspaceWrite);
    assert_eq!(agent.requires.resources, vec![ResourceName::new("phone")]);
    assert_eq!(agent.verdict, VerdictMode::Structured);
    let mobile = &config.mcp["mobile"];
    assert_eq!(mobile.command.as_deref(), Some("npx"));
    assert_eq!(
        mobile.args,
        vec!["-y".to_owned(), "some-mobile-mcp".to_owned()]
    );
    assert_eq!(
        node_secret_refs(&mobile.env["TOKEN"]),
        Ok(vec!["MOBILE_TOKEN"])
    );
    assert_eq!(config.hub.api_port, 7600);
    assert_eq!(config.hub.node_port, 7601);
}

#[test]
fn parses_hub_and_node_sections() {
    let text = r#"
[hub]
api_port = 7700
node_port = 7701
default_timeout_s = 3600

[agents.web-reviewer]
runtime = "acp:gemini"

[nodes.win-laptop]
priority = 20
labels = ["android"]

[nodes.local]
priority = 0
"#;
    let config = HubConfig::from_toml_str(text).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(config.hub.api_port, 7700);
    assert_eq!(config.hub.default_timeout_s, Some(3600));
    assert_eq!(
        config.agents[&AgentName::new("web-reviewer")].runtime,
        RuntimeId::Acp("gemini".into())
    );
    assert_eq!(config.nodes[&NodeName::new("win-laptop")].priority, 20);
    assert_eq!(
        config.agents[&AgentName::new("web-reviewer")].permissions,
        Permissions::ReadOnly
    );
}

/// The user's own plugins are for Codex with `full-access` only: Codex refuses plugin calls
/// that need an approval at lower levels.
#[test]
fn user_plugins_need_codex_with_full_access() {
    let agent = |runtime: &str, permissions: &str| {
        HubConfig::from_toml_str(&format!(
            "[agents.gui]\nruntime = \"{runtime}\"\npermissions = \"{permissions}\"\nuser_plugins = true\n"
        ))
    };
    let config = agent("codex", "full-access").unwrap_or_else(|e| panic!("{e}"));
    assert!(config.agents[&AgentName::new("gui")].user_plugins);
    for (runtime, permissions) in [
        ("codex", "workspace-write"),
        ("codex", "read-only"),
        ("claude-code", "full-access"),
        ("acp:gemini", "full-access"),
    ] {
        let error = agent(runtime, permissions).err();
        assert!(
            matches!(error, Some(ConfigError::Definition(_))),
            "{runtime} {permissions}: {error:?}"
        );
    }
    let default = HubConfig::from_toml_str("[agents.a]\nruntime = \"codex\"\n")
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(!default.agents[&AgentName::new("a")].user_plugins);
}

/// `ssh` becomes an argument of the ssh program, so it may be no option.
#[test]
fn ssh_destinations_are_checked() {
    let ssh =
        |value: &str| HubConfig::from_toml_str(&format!("[nodes.mac-mini]\nssh = \"{value}\"\n"));
    for good in ["mac-mini", "me@mac-mini", "ssh://me@mac-mini:2222"] {
        let config = ssh(good).unwrap_or_else(|e| panic!("{good}: {e}"));
        assert_eq!(
            config.nodes[&NodeName::new("mac-mini")].ssh.as_deref(),
            Some(good)
        );
    }
    for bad in ["", "-oProxyCommand=calc", "me@mac-mini -v", "mac\\nmini"] {
        assert!(
            matches!(ssh(bad), Err(ConfigError::Invalid(_))),
            "{bad:?} accepted"
        );
    }
}

#[test]
fn refuses_misspelt_keys() {
    for text in [
        "[agents.a]\nruntime = \"codex\"\npermision = \"full-access\"\n",
        "[agents.a]\nruntime = \"codex\"\nrequires = { resource = [\"phone\"] }\n",
        "[hub]\napi-port = 1\n",
        "[mcp.m]\ncommand = \"npx\"\nenvironment = {}\n",
        "[agent.a]\nruntime = \"codex\"\n",
    ] {
        assert!(
            matches!(HubConfig::from_toml_str(text), Err(ConfigError::Toml(_))),
            "accepted: {text}"
        );
    }
}

#[test]
fn refuses_invalid_definitions() {
    let unknown_mcp = "[agents.a]\nruntime = \"codex\"\nmcp = [\"missing\"]\n";
    assert!(matches!(
        HubConfig::from_toml_str(unknown_mcp),
        Err(ConfigError::Definition(_))
    ));
    let both_transports = "[mcp.m]\ncommand = \"npx\"\nurl = \"http://127.0.0.1:9\"\n";
    assert!(HubConfig::from_toml_str(both_transports).is_err());
    let bad_runtime = "[agents.a]\nruntime = \"gemini\"\n";
    assert!(HubConfig::from_toml_str(bad_runtime).is_err());
    let same_ports = "[hub]\napi_port = 7600\nnode_port = 7600\n";
    assert!(matches!(
        HubConfig::from_toml_str(same_ports),
        Err(ConfigError::Invalid(_))
    ));
    let limits = "[hub]\nmax_unfinished_jobs = 5\nmax_unfinished_jobs_per_task = 20\n";
    assert!(matches!(
        HubConfig::from_toml_str(limits),
        Err(ConfigError::Invalid(_))
    ));
    let bad_label = "[nodes.n]\nlabels = [\"Android\"]\n";
    assert!(HubConfig::from_toml_str(bad_label).is_err());
    let default = HubConfig::from_toml_str("").unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(default.hub.max_unfinished_jobs, 100);
    assert_eq!(default.hub.keep_files_days, 30);
}

#[test]
fn parses_node_config_with_restrictive_defaults() {
    let empty = NodeConfig::from_toml_str("").unwrap_or_else(|e| panic!("{e}"));
    assert!(empty.policy.allowed_runtimes.is_empty());
    assert_eq!(empty.policy.max_permissions, Permissions::ReadOnly);
    assert!(!empty.policy.accept_inline_definitions);
    assert!(!empty.policy.allows_directory_workspaces());
    assert_eq!(empty.node.hub_url, "ws://127.0.0.1:7601/v1/node");
    assert!(empty.node.max_outbox_bytes > 0);
    assert!(empty.node.min_free_disk_bytes > 0);
    assert!(empty.node.telemetry);
    assert_eq!(
        (
            empty.node.keep_job_dirs_days,
            empty.node.keep_worktrees_days
        ),
        (7, 7)
    );
    assert!(!empty.policy.allow_user_plugins);
    assert!(empty.repos.is_empty());

    let root = if cfg!(windows) { "C:/work" } else { "/work" };
    let text = format!(
        r#"
[node]
max_parallel = 2
worktree_root = "{root}/worktrees"
keep_job_dirs_days = 14
keep_worktrees_days = 0
labels = ["android"]
telemetry = false

[policy]
allowed_runtimes = ["codex", "claude-code"]
max_permissions = "workspace-write"
workspace_roots = ["{root}"]
mcp_commands = ["{root}/tools/mobile-mcp"]
allow_user_plugins = true

[repos.my-app]
path = "{root}/my-app"

[resources.phone]
description = "Android test phone"
probe = ["adb", "get-state"]
pre_use = ["adb", "shell", "input", "keyevent", "KEYCODE_WAKEUP"]

[runtimes.codex]
executable = "{root}/tools/codex/codex"

[runtimes.claude-code]
executable = "{root}/tools/claude/claude"
"#
    );
    let config = NodeConfig::from_toml_str(&text).unwrap_or_else(|e| panic!("{e}"));
    assert!(config.policy.allows_directory_workspaces());
    assert_eq!(config.node.max_parallel, 2);
    assert!(!config.node.telemetry);
    assert_eq!(
        config.node.worktree_root,
        Some(std::path::PathBuf::from(format!("{root}/worktrees")))
    );
    assert_eq!(
        (
            config.node.keep_job_dirs_days,
            config.node.keep_worktrees_days
        ),
        (14, 0)
    );
    assert!(config.policy.allow_user_plugins);
    assert_eq!(
        config.repos[&RepoName::new("my-app")].path,
        std::path::PathBuf::from(format!("{root}/my-app"))
    );
    assert!(config.policy.allows_runtime(&RuntimeId::ClaudeCode));
    assert!(
        !config
            .policy
            .allows_runtime(&RuntimeId::Acp("gemini".into()))
    );
    assert!(
        config
            .policy
            .allows_permissions(Permissions::WorkspaceWrite)
    );
    assert!(!config.policy.allows_permissions(Permissions::FullAccess));
    assert!(
        config
            .policy
            .allows_mcp_command(&format!("{root}/tools/mobile-mcp"))
    );
    assert!(!config.policy.allows_mcp_command("npx"));
    let phone = &config.resources[&ResourceName::new("phone")];
    assert_eq!(phone.probe_timeout_s, 10);
    assert_eq!(
        config.runtimes.codex.executable,
        Some(std::path::PathBuf::from(format!(
            "{root}/tools/codex/codex"
        )))
    );
    assert!(empty.runtimes.codex.executable.is_none());
    assert_eq!(
        config.runtimes.claude_code.executable,
        Some(std::path::PathBuf::from(format!(
            "{root}/tools/claude/claude"
        )))
    );
    assert!(empty.runtimes.claude_code.executable.is_none());

    assert!(NodeConfig::from_toml_str("[policy]\nallow_runtimes = [\"codex\"]\n").is_err());
    assert!(NodeConfig::from_toml_str("[node]\nmax_parallel = 0\n").is_err());
    assert!(NodeConfig::from_toml_str("[resources.x]\nprobe = []\n").is_err());
    assert!(NodeConfig::from_toml_str("[resources.Phone]\n").is_err());
    assert!(NodeConfig::from_toml_str("[policy]\nworkspace_roots = [\"work\"]\n").is_err());
    assert!(NodeConfig::from_toml_str("[runtimes.codex]\nexecutable = \"codex\"\n").is_err());
    assert!(NodeConfig::from_toml_str("[runtimes.codex]\npath = \"/x\"\n").is_err());
    assert!(
        NodeConfig::from_toml_str("[runtimes.claude-code]\nexecutable = \"claude\"\n").is_err()
    );
    assert!(NodeConfig::from_toml_str("[runtimes.claude_code]\nexecutable = \"/x\"\n").is_err());
    for bad in [
        "[node]\nworktree_root = \"wt\"\n".to_owned(),
        "[node]\nkeep_worktrees_days = -1\n".to_owned(),
        "[repos.app]\npath = \"app\"\n".to_owned(),
        "[repos.app]\n".to_owned(),
        format!("[repos.app]\npath = \"{root}/app\"\nworktree_root = \"{root}/wt\"\n"),
        format!("[repos.App]\npath = \"{root}/app\"\n"),
        format!("[repos.\"../app\"]\npath = \"{root}/app\"\n"),
    ] {
        assert!(NodeConfig::from_toml_str(&bad).is_err(), "{bad}");
    }
}

/// `mcp_commands` entries are a command (any arguments, as in M1a) or a command with a
/// required argument prefix; `mcp_urls` and `mcp_secrets` are empty by default.
#[test]
fn parses_mcp_allow_lists() {
    let empty = NodeConfig::from_toml_str("").unwrap_or_else(|e| panic!("{e}"));
    assert!(empty.policy.mcp_commands.is_empty());
    assert!(empty.policy.mcp_urls.is_empty());
    assert!(empty.policy.mcp_secrets.is_empty());

    let text = r#"
[policy]
mcp_commands = ["uvx", ["npx", "-y", "some-mcp"]]
mcp_urls = ["https://mcp.example.com/"]
mcp_secrets = ["MOBILE_TOKEN"]
"#;
    let config = NodeConfig::from_toml_str(text).unwrap_or_else(|e| panic!("{e}"));
    let args = |list: &[&str]| list.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        config.policy.mcp_commands,
        vec![
            McpCommandRule::Command("uvx".into()),
            McpCommandRule::Prefix(args(&["npx", "-y", "some-mcp"])),
        ]
    );
    assert_eq!(config.policy.mcp_urls, vec!["https://mcp.example.com/"]);
    assert_eq!(config.policy.mcp_secrets, vec!["MOBILE_TOKEN"]);
    // A string entry allows the command with any arguments; an array entry only with its
    // prefix, and does not count for `allows_mcp_command`.
    assert!(config.policy.allows_mcp_command("uvx"));
    assert!(config.policy.allows_mcp_server("uvx", &args(&["anything"])));
    assert!(!config.policy.allows_mcp_command("npx"));
    assert!(
        config
            .policy
            .allows_mcp_server("npx", &args(&["-y", "some-mcp", "--x"]))
    );
    assert!(
        !config
            .policy
            .allows_mcp_server("npx", &args(&["-y", "evil"]))
    );

    assert!(NodeConfig::from_toml_str("[policy]\nmcp_commands = [[]]\n").is_err());
    assert!(NodeConfig::from_toml_str("[policy]\nmcp_commands = [\"\"]\n").is_err());
    assert!(NodeConfig::from_toml_str("[policy]\nmcp_commands = [[\"\", \"-y\"]]\n").is_err());
    assert!(NodeConfig::from_toml_str("[policy]\nmcp_commands = [1]\n").is_err());
}

/// `mcp_urls` entries are prefixes compared after parsing, so text that only starts the
/// same does not pass; `mcp_secrets` lists the secret names definitions may use.
#[test]
fn mcp_urls_are_prefixes_of_parsed_urls() {
    let prefixes = vec![
        "https://mcp.example.com/".to_owned(),
        "https://tools.example.com/api".to_owned(),
        "http://127.0.0.1:9100/mcp/".to_owned(),
    ];
    let allowed = |url: &str| mcp_url_allowed(&prefixes, url);
    for url in [
        "https://mcp.example.com/",
        "https://mcp.example.com",
        "https://MCP.Example.com/v1/stream?x=1",
        "https://mcp.example.com:443/v1",
        "https://tools.example.com/api",
        "https://tools.example.com/api/issues",
        "http://127.0.0.1:9100/mcp/x",
    ] {
        assert!(allowed(url), "{url} should be allowed");
    }
    for url in [
        "https://mcp.example.com.evil.example/",
        "https://mcp.example.com@evil.example/",
        "https://user@mcp.example.com/",
        "http://mcp.example.com/",
        "https://mcp.example.com:8443/",
        "https://tools.example.com/apix",
        "https://tools.example.com/api/../admin",
        "https://tools.example.com/api/%2e%2e/admin",
        "https://tools.example.com/",
        "http://127.0.0.1:9100/mcp",
        "http://127.0.0.1:9101/mcp/x",
        "mcp.example.com/x",
        "not a url",
    ] {
        assert!(!allowed(url), "{url} should be refused");
    }
    assert!(!mcp_url_allowed(&[], "https://mcp.example.com/"));
    assert!(!mcp_url_allowed(
        &["file:///".to_owned()],
        "file:///etc/passwd"
    ));

    for bad in [
        "mcp.example.com",
        "ftp://mcp.example.com/",
        "https://mcp.example.com/?token=1",
        "https://mcp.example.com/#x",
    ] {
        let text = format!("[policy]\nmcp_urls = [\"{bad}\"]\n");
        assert!(NodeConfig::from_toml_str(&text).is_err(), "{bad}");
    }
    for bad in ["1TOKEN", "TOKEN-2", "", "A}B"] {
        let text = format!("[policy]\nmcp_secrets = [\"{bad}\"]\n");
        assert!(NodeConfig::from_toml_str(&text).is_err(), "{bad}");
    }
}

/// What a policy refuses about an MCP server, with the entry that would allow it.
#[test]
fn mcp_refusals_name_what_to_add() {
    let config = NodeConfig::from_toml_str(
        r#"
[policy]
mcp_commands = ["uvx"]
mcp_urls = ["https://mcp.example.com/"]
mcp_secrets = ["MOBILE_TOKEN"]
"#,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let policy = &config.policy;
    let stdio = SnapshotMcpServer {
        command: Some("npx".into()),
        args: vec!["-y".into(), "some-mcp".into()],
        env: BTreeMap::from([
            ("TOKEN".into(), "${node:MOBILE_TOKEN}".into()),
            (
                "OTHER".into(),
                "${node:OTHER_TOKEN} and ${node:OTHER_TOKEN}".into(),
            ),
        ]),
        ..SnapshotMcpServer::default()
    };
    let refusals = policy.mcp_refusals(&stdio);
    assert_eq!(
        refusals,
        vec![
            McpRefusal::Command {
                command: "npx".into(),
                args: vec!["-y".into(), "some-mcp".into()],
            },
            McpRefusal::Secret("OTHER_TOKEN".into()),
        ]
    );
    assert_eq!(refusals[0].policy_key(), "mcp_commands");
    assert_eq!(refusals[0].entry(), r#"["npx", "-y", "some-mcp"]"#);
    assert_eq!(refusals[0].to_string(), "command `npx` with its arguments");
    assert_eq!(refusals[1].policy_key(), "mcp_secrets");
    assert_eq!(refusals[1].entry(), r#""OTHER_TOKEN""#);

    let remote = SnapshotMcpServer {
        url: Some("https://issues.example.com/mcp".into()),
        headers: BTreeMap::from([("Authorization".into(), "Bearer ${node:MOBILE_TOKEN}".into())]),
        ..SnapshotMcpServer::default()
    };
    let refusals = policy.mcp_refusals(&remote);
    assert_eq!(
        refusals,
        vec![McpRefusal::Url("https://issues.example.com/mcp".into())]
    );
    assert_eq!(refusals[0].policy_key(), "mcp_urls");
    assert_eq!(refusals[0].entry(), r#""https://issues.example.com/mcp""#);

    let allowed = SnapshotMcpServer {
        command: Some("uvx".into()),
        args: vec!["anything".into()],
        ..SnapshotMcpServer::default()
    };
    assert!(policy.mcp_refusals(&allowed).is_empty());
    let plain = McpRefusal::Command {
        command: "C:\\tools\\mcp.exe".into(),
        args: vec![],
    };
    assert_eq!(plain.entry(), r#""C:\\tools\\mcp.exe""#);
}
