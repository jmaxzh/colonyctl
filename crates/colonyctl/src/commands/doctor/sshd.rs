//! Whether this node's sshd notices that the hub's connection silently died (spike S6). If it
//! does not, it keeps the dead session and its port, and no new tunnel can take the port. And
//! whether it opens forwarded ports to the network.
//! colonyctl only reads sshd's configuration; the machine's owner changes it.

use std::path::{Path, PathBuf};

use super::{Check, Status, check};

const NAME: &str = "sshd";

/// The longest time a dead connection may live, in seconds.
const LONGEST: u64 = 180;

/// sshd's configuration file on this platform.
pub fn config_file() -> PathBuf {
    if cfg!(windows) {
        let data = std::env::var_os("ProgramData").map_or(r"C:\ProgramData".into(), PathBuf::from);
        data.join("ssh").join("sshd_config")
    } else {
        PathBuf::from("/etc/ssh/sshd_config")
    }
}

/// The settings that matter, as far as the configuration sets them. sshd takes the first value
/// it finds.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Settings {
    interval: Option<u64>,
    count: Option<u64>,
    gateway_ports: Option<bool>,
}

/// The checks; none when there is no sshd configuration at `file`.
pub fn checks(file: &Path) -> Vec<Check> {
    let mut found = Settings::default();
    if let Err(e) = read(file, &mut found, 0) {
        if e.kind() == std::io::ErrorKind::NotFound {
            return Vec::new();
        }
        return vec![check(
            NAME,
            Status::Warn,
            format!("{} cannot be read ({e}); {ADVICE}", file.display()),
        )];
    }
    let mut checks = vec![keep_alive_check(file, found)];
    // `clientspecified` does as the tunnel asks: loopback.
    if found.gateway_ports == Some(true) {
        checks.push(check(
            NAME,
            Status::Warn,
            format!(
                "{}: with `GatewayPorts yes`, the hub's tunnel listens on every network interface \
                 of this machine, not only on 127.0.0.1; set it to `no` or `clientspecified`",
                file.display()
            ),
        ));
    }
    checks
}

fn keep_alive_check(file: &Path, found: Settings) -> Check {
    // sshd's defaults: no keep-alives; three unanswered ones end a session.
    let interval = found.interval.unwrap_or(0);
    let count = found.count.unwrap_or(3);
    let longest = interval.saturating_mul(count);
    if (1..=LONGEST).contains(&longest) {
        check(
            NAME,
            Status::Ok,
            format!("ends a dead connection after {longest} s, so the hub's tunnel can come back"),
        )
    } else {
        check(
            NAME,
            Status::Warn,
            format!(
                "{}: after a silent network drop, sshd keeps the dead tunnel and its port, for \
                 hours if need be; {ADVICE}",
                file.display()
            ),
        )
    }
}

const ADVICE: &str = "it needs these two lines, above the first `Match` line (restart sshd \
                      afterwards):\n        ClientAliveInterval 15\n        ClientAliveCountMax 3";

fn read(file: &Path, found: &mut Settings, depth: u8) -> std::io::Result<()> {
    let text = std::fs::read_to_string(file)?;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        let Some((keyword, value)) = line.split_once(|c: char| c.is_whitespace() || c == '=')
        else {
            continue;
        };
        let value = value.trim_start_matches(|c: char| c.is_whitespace() || c == '=');
        match keyword.to_ascii_lowercase().as_str() {
            // What follows holds for some connections only.
            "match" => break,
            "clientaliveinterval" => found.interval = found.interval.or(seconds(value)),
            "clientalivecountmax" => found.count = found.count.or(value.parse().ok()),
            "gatewayports" => {
                found.gateway_ports = found
                    .gateway_ports
                    .or(Some(value.eq_ignore_ascii_case("yes")));
            }
            "include" if depth < 4 => {
                for file in included(file, value) {
                    let _ = read(&file, found, depth + 1);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The files an `Include` names, in the order sshd reads them. `*` is understood in file names.
fn included(from: &Path, patterns: &str) -> Vec<PathBuf> {
    let dir = from.parent().unwrap_or(Path::new("."));
    let mut files = Vec::new();
    for pattern in patterns.split_whitespace() {
        let pattern = dir.join(pattern.trim_matches('"'));
        let name = pattern
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some((before, after)) = name.split_once('*') else {
            files.push(pattern);
            continue;
        };
        let mut matching: Vec<PathBuf> = std::fs::read_dir(pattern.parent().unwrap_or(dir))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.len() >= before.len() + after.len()
                    && name.starts_with(before)
                    && name.ends_with(after)
            })
            .map(|entry| entry.path())
            .collect();
        matching.sort();
        files.extend(matching);
    }
    files
}

/// sshd's time format: `15`, `15s`, `1m30s`.
fn seconds(text: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut number = String::new();
    for c in text.trim().chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let unit = match c.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 604_800,
            _ => return None,
        };
        total = total.checked_add(number.parse::<u64>().ok()?.checked_mul(unit)?)?;
        number.clear();
    }
    if number.is_empty() {
        Some(total)
    } else {
        total.checked_add(number.parse().ok()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(text: &str) -> Option<Status> {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = dir.path().join("sshd_config");
        std::fs::write(&file, text).unwrap_or_else(|e| panic!("{e}"));
        let included = dir.path().join("sshd_config.d");
        std::fs::create_dir(&included).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(included.join("10-a.conf"), "ClientAliveInterval 30\n")
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(included.join("20-b.conf"), "ClientAliveInterval 0\n")
            .unwrap_or_else(|e| panic!("{e}"));
        checks(&file).first().map(|c| c.status)
    }

    #[test]
    fn forwarded_ports_on_every_interface() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = dir.path().join("sshd_config");
        for (text, warned) in [
            ("GatewayPorts yes\n", true),
            ("gatewayports clientspecified\nGatewayPorts yes\n", false),
            ("GatewayPorts no\n", false),
            ("Match User x\nGatewayPorts yes\n", false),
            ("", false),
        ] {
            std::fs::write(&file, text).unwrap_or_else(|e| panic!("{e}"));
            let found = checks(&file)
                .iter()
                .any(|c| c.status == Status::Warn && c.detail.contains("GatewayPorts"));
            assert_eq!(found, warned, "{text}");
        }
    }

    #[test]
    fn keep_alives_that_end_a_dead_session_soon() {
        for good in [
            "ClientAliveInterval 15\nClientAliveCountMax 3\n",
            "port 22\nclientaliveinterval=1m\n",
            "Include sshd_config.d/*.conf\nClientAliveInterval 0\n",
            "ClientAliveInterval 15 # as colonyctl says\nMatch User x\nClientAliveInterval 0\n",
        ] {
            assert_eq!(status(good), Some(Status::Ok), "{good}");
        }
        for bad in [
            "",
            "#ClientAliveInterval 15\n",
            "ClientAliveInterval 0\nClientAliveInterval 15\n",
            "ClientAliveInterval 15\nClientAliveCountMax 0\n",
            "ClientAliveInterval 2h\n",
            // Where the end of the default file on Windows is.
            "Match Group administrators\n  ClientAliveInterval 15\n",
        ] {
            assert_eq!(status(bad), Some(Status::Warn), "{bad}");
        }
    }

    #[test]
    fn no_sshd_no_check() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        assert!(checks(&dir.path().join("sshd_config")).is_empty());
        // A directory cannot be read as a file.
        let unreadable = checks(dir.path()).first().map(|c| c.status);
        assert_eq!(unreadable, Some(Status::Warn));
    }

    #[test]
    fn times() {
        assert_eq!(seconds("15"), Some(15));
        assert_eq!(seconds("1m30s"), Some(90));
        assert_eq!(seconds("soon"), None);
    }
}
