//! `fake-ssh`: stands in for the system's `ssh` in tests of the hub's tunnels. It contacts
//! no other machine.
//!
//! The hub gets it as `HubOptions::ssh`. Copy it into a directory of the test's own: it reads
//! `fake-ssh.json` next to itself every time it starts, `{"mode": ..., "listen": <port>}`, and
//! appends its pid, start time and arguments to `fake-ssh.log` there. Modes:
//!
//! - `works`: listens on `127.0.0.1:<listen>` in place of the node's port and forwards
//!   connections to the target of `-R`, and says so like OpenSSH at `LogLevel=DEBUG1`. A port
//!   that is in use fails like `port-taken`.
//! - `silent`: the same without saying anything.
//! - `port-taken`: the node's sshd refuses the port (exit code 255).
//! - `unknown-host`: the host key is not known (exit code 255).
//!
//! `-G` (what would ssh do?) prints the lines of `"config"` in `fake-ssh.json` and is not
//! logged.

use std::io::Write as _;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::ExitCode;

use serde_json::{Value, json};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    else {
        return ExitCode::FAILURE;
    };
    let scenario: Value = std::fs::read_to_string(dir.join("fake-ssh.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    if args.first().is_some_and(|a| a == "-G") {
        println!("hostname 192.0.2.1\nforwardagent no");
        for line in scenario["config"].as_array().into_iter().flatten() {
            println!("{}", line.as_str().unwrap_or_default());
        }
        return ExitCode::SUCCESS;
    }
    let pid = std::process::id();
    let start = colonyctl_testkit::running_process(pid).map(|p| p.start_time);
    let entry = json!({ "pid": pid, "startTime": start, "args": args,
        "askpass": std::env::var("SSH_ASKPASS_REQUIRE").ok() });
    if let Ok(mut log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("fake-ssh.log"))
    {
        let _ = writeln!(log, "{entry}");
    }
    eprintln!("debug1: Reading configuration data /home/me/.ssh/config");
    match scenario["mode"].as_str() {
        Some("works") => forward(&args, &scenario, true),
        Some("silent") => forward(&args, &scenario, false),
        Some("port-taken") => port_taken(),
        Some("unknown-host") => {
            eprintln!("Host key verification failed.\r");
            ExitCode::from(255)
        }
        mode => {
            eprintln!("fake-ssh: unknown mode {mode:?}");
            ExitCode::from(2)
        }
    }
}

fn port_taken() -> ExitCode {
    eprintln!("debug1: remote forward failure for: listen 127.0.0.1:7601, connect 127.0.0.1:1");
    eprintln!("Error: remote port forwarding failed for listen port 7601\r");
    eprintln!("Transferred: sent 2468, received 2380 bytes, in 0.1 seconds\r");
    eprintln!("debug1: Exit status -1");
    ExitCode::from(255)
}

fn forward(args: &[String], scenario: &Value, says_so: bool) -> ExitCode {
    let target: Option<SocketAddr> = args
        .iter()
        .position(|a| a == "-R")
        .and_then(|at| args.get(at + 1))
        .and_then(|spec| spec.splitn(3, ':').nth(2))
        .and_then(|target| target.parse().ok());
    let port = scenario["listen"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok());
    let (Some(target), Some(port)) = (target, port) else {
        eprintln!("fake-ssh: no -R target or no port to listen on");
        return ExitCode::from(2);
    };
    let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) else {
        return port_taken();
    };
    if says_so {
        eprintln!("debug1: remote forward success for: listen 127.0.0.1:7601, connect {target}");
    }
    for inbound in listener.incoming().flatten() {
        std::thread::spawn(move || {
            if let Ok(outbound) = TcpStream::connect(target) {
                relay(inbound, outbound);
            }
        });
    }
    ExitCode::SUCCESS
}

/// Copies both ways until either side closes.
fn relay(a: TcpStream, b: TcpStream) {
    let copy = |from: &TcpStream, to: &TcpStream| {
        let (Ok(mut from), Ok(mut to)) = (from.try_clone(), to.try_clone()) else {
            return None;
        };
        Some(std::thread::spawn(move || {
            let _ = std::io::copy(&mut from, &mut to);
            let _ = to.shutdown(std::net::Shutdown::Both);
            let _ = from.shutdown(std::net::Shutdown::Both);
        }))
    };
    for thread in [copy(&a, &b), copy(&b, &a)].into_iter().flatten() {
        let _ = thread.join();
    }
}
