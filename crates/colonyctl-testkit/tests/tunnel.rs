//! The hub's SSH tunnels end to end, with `fake-ssh` in place of `ssh`: a node reaches the
//! hub through it, and the hub starts it again when it ends. No other machine is contacted.

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use colonyctl_hub::{Hub, HubHandle, HubOptions};
use colonyctl_node::{Node, NodeHandle, NodeOptions};
use colonyctl_platform::ProcessIdentity;
use colonyctl_protocol::api::API_TOKEN_FILE_NAME;
use colonyctl_protocol::config::{HubConfig, NodeConfig};
use colonyctl_protocol::ids::NodeName;
use colonyctl_protocol::node::NODE_WS_PATH;
use colonyctl_runtimes::RuntimeRegistry;
use colonyctl_testkit::{Api, TestResult, eventually, logged_process};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(30);
const NODE: &str = "win-laptop";

/// A hub whose configuration names an SSH destination for [`NODE`], and its `fake-ssh`.
struct Setup {
    dir: tempfile::TempDir,
    hub: HubHandle,
    api: Api,
    /// The port that stands for 7601 on the node.
    port: u16,
}

impl Setup {
    async fn start(mode: &str) -> TestResult<Self> {
        let dir = tempfile::Builder::new().prefix("ct").tempdir()?;
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin)?;
        let ssh = bin.join(format!("ssh{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(env!("CARGO_BIN_EXE_fake-ssh"), &ssh)?;
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
            .local_addr()?
            .port();
        let home = dir.path().join("home");
        write_mode(&bin, mode, port)?;
        let config = HubConfig::from_toml_str(&format!("[nodes.{NODE}]\nssh = \"me@{NODE}\"\n"))?;
        let mut options = HubOptions::new(&home, config);
        options.api_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        options.node_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        options.ssh = ssh;
        let hub = Hub::start(options).await?;
        let token = std::fs::read_to_string(home.join(API_TOKEN_FILE_NAME))?;
        let api = Api::new(hub.api_url(), token.trim().to_owned());
        Ok(Self {
            dir,
            hub,
            api,
            port,
        })
    }

    fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    fn set_mode(&self, mode: &str) -> TestResult {
        write_mode(&self.bin(), mode, self.port)
    }

    /// The runs of `fake-ssh`, oldest first.
    fn runs(&self) -> Vec<Value> {
        std::fs::read_to_string(self.bin().join("fake-ssh.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn last_run(&self) -> TestResult<ProcessIdentity> {
        Ok(self
            .runs()
            .last()
            .and_then(logged_process)
            .ok_or("ssh did not run")?)
    }

    /// Starts the node program, which reaches the hub only through the tunnel.
    async fn start_node(&self) -> TestResult<NodeHandle> {
        let token = self.hub.provision_node(&NodeName::new(NODE)).await?;
        let mut config = NodeConfig::default();
        config.node.telemetry = false;
        let options = NodeOptions::new(
            self.dir.path().join("node"),
            format!("ws://127.0.0.1:{}{NODE_WS_PATH}", self.port),
            token,
            config,
            RuntimeRegistry::default(),
        );
        Ok(Node::start(options).await?)
    }

    /// Waits until the API shows the node with `online` and the tunnel in `state`.
    async fn until(&self, state: &str, online: bool) -> TestResult<Value> {
        eventually(WAIT, || async {
            let nodes = self.api.get("/api/v1/nodes").await.ok()?;
            let node = nodes
                .as_array()?
                .iter()
                .find(|n| n["name"] == NODE)?
                .clone();
            (node["tunnel"]["state"] == state && node["online"] == online).then_some(node)
        })
        .await
        .map_err(|e| format!("tunnel {state}, online {online}: {e}").into())
    }
}

fn write_mode(bin: &std::path::Path, mode: &str, port: u16) -> TestResult {
    let text = json!({ "mode": mode, "listen": port }).to_string();
    std::fs::write(bin.join("fake-ssh.json"), text)?;
    Ok(())
}

async fn gone(process: ProcessIdentity) -> TestResult {
    eventually(Duration::from_secs(10), || async {
        (!process.is_running()).then_some(())
    })
    .await
    .map_err(|e| format!("ssh {} still runs: {e}", process.pid).into())
}

/// The node connects through the tunnel; when `ssh` is killed the hub starts another within
/// seconds and the node is back; the last `ssh` ends with the hub.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_tunnel_comes_back_and_ends_with_the_hub() -> TestResult {
    let setup = Setup::start("works").await?;
    // Nobody registered the node yet: no tunnel, and no node to show it on.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(setup.runs().is_empty(), "{:?}", setup.runs());

    let node = setup.start_node().await?;
    let view = setup.until("up", true).await?;
    assert_eq!(view["tunnel"]["lastError"], Value::Null, "{view}");
    let args = setup.runs()[0]["args"].clone();
    let forward = format!("127.0.0.1:7601:127.0.0.1:{}", setup.hub.node_addr().port());
    assert!(args.to_string().contains(&forward), "{args}");
    assert_eq!(
        args.as_array().and_then(|a| a.last()),
        Some(&json!(format!("me@{NODE}")))
    );

    let first = setup.last_run()?;
    let killed = Instant::now();
    kill(first)?;
    let second = eventually(WAIT, || async {
        setup.last_run().ok().filter(|run| *run != first)
    })
    .await?;
    assert!(
        killed.elapsed() < Duration::from_secs(10),
        "{:?}",
        killed.elapsed()
    );
    setup.until("up", true).await?;

    node.shutdown().await?;
    // The machine is reachable, its node program is not connected.
    setup.until("up", false).await?;
    assert!(second.is_running());
    setup.hub.shutdown().await?;
    gone(second).await
}

/// What `ssh` failed with is shown, without its debug output, and the hub keeps trying.
#[tokio::test(flavor = "multi_thread")]
async fn failures_are_shown_and_tried_again() -> TestResult {
    let setup = Setup::start("port-taken").await?;
    setup.hub.provision_node(&NodeName::new(NODE)).await?;
    let view = setup.until("down", false).await?;
    assert_eq!(
        view["tunnel"]["lastError"], "Error: remote port forwarding failed for listen port 7601",
        "{view}"
    );
    setup.set_mode("unknown-host")?;
    eventually(WAIT, || async {
        let view = setup.until("down", false).await.ok()?;
        (view["tunnel"]["lastError"] == "Host key verification failed.").then_some(())
    })
    .await?;
    setup.set_mode("works")?;
    let view = setup.until("up", false).await?;
    // Kept: it says why the tunnel was away.
    assert_eq!(view["tunnel"]["lastError"], "Host key verification failed.");

    // A forgotten node gets no tunnel any more.
    let ssh = setup.last_run()?;
    let path = format!("/api/v1/nodes/{NODE}/forget");
    let (status, body) = setup.api.post(&path, &json!({})).await?;
    assert_eq!(status, 200, "{body}");
    gone(ssh).await?;
    setup.hub.shutdown().await?;
    Ok(())
}

/// An `ssh` that never says that it forwards the port: the connected node proves it.
#[tokio::test(flavor = "multi_thread")]
async fn a_connected_node_proves_a_silent_tunnel() -> TestResult {
    let setup = Setup::start("silent").await?;
    setup.hub.provision_node(&NodeName::new(NODE)).await?;
    setup.until("connecting", false).await?;
    let node = setup.start_node().await?;
    setup.until("up", true).await?;
    node.shutdown().await?;
    setup.until("connecting", false).await?;
    setup.hub.shutdown().await?;
    Ok(())
}

/// Kills the process this test's hub started.
fn kill(process: ProcessIdentity) -> TestResult {
    assert!(process.is_running());
    let pid = process.pid.to_string();
    let output = if cfg!(windows) {
        std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid])
            .output()?
    } else {
        std::process::Command::new("kill")
            .args(["-9", &pid])
            .output()?
    };
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("cannot kill {pid}: {}", output.status).into())
    }
}
