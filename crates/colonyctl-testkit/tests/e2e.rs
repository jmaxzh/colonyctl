//! End-to-end tests: a hub and a node in this process, the Codex runtime running
//! `fake-codex`. No network, no Codex installation, no login.

use std::process::Command;

use colonyctl_testkit::{
    FAKE_CODEX_VERSION, TEST_AGENT, TestCluster, TestResult, fake_codex, hub_config, node_config,
};

#[test]
fn fake_codex_reports_its_version() -> TestResult {
    let output = Command::new(fake_codex!()).arg("--version").output()?;
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        format!("codex-cli {FAKE_CODEX_VERSION}")
    );
    Ok(())
}

#[test]
fn the_test_configurations_are_valid() -> TestResult {
    let hub = hub_config()?;
    assert!(hub.agents.keys().any(|name| name.as_str() == TEST_AGENT));
    node_config(&std::env::temp_dir()).validate()?;
    Ok(())
}

#[tokio::test]
#[ignore = "enable once Hub::start and Node::start are implemented (M1a)"]
async fn hub_and_node_start_and_stop() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    assert_ne!(cluster.hub.api_addr().port(), 0);
    assert_ne!(cluster.hub.node_addr().port(), 0);
    assert!(!cluster.api_token()?.is_empty());
    let login = cluster.hub.board_login_url()?;
    assert!(login.starts_with(&format!("{}/board/login?code=", cluster.hub.api_url())));
    cluster.shutdown().await
}
