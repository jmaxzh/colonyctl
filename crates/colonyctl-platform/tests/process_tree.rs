//! Process tree tests on the current OS: a child that starts a grandchild; killing the
//! tree, dropping it, or killing its owner (on Windows) or killing it from its recorded
//! identity after the owner died (on Unix) ends both within 10 seconds.
//!
//! This test binary has its own `main` (`harness = false`) because it re-executes itself
//! as the owner, the child and the grandchild, selected by an environment variable.

use std::io::Write;
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use colonyctl_platform::{
    AttemptMarker, ProcessIdentity, ProcessTree, RecordedLaunch, RecordedTree, kill_recorded_tree,
    process_identity, recorded_tree_alive,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const ROLE_ENV: &str = "COLONYCTL_PROCESS_TREE_TEST_ROLE";
const MARKER_OWNER_ENV: &str = "COLONYCTL_PROCESS_TREE_TEST_OWNER";
/// Set for a child whose grandchild leaves its process group (Unix), as commands Codex
/// runs do.
const ESCAPE_ENV: &str = "COLONYCTL_PROCESS_TREE_TEST_ESCAPE";
const BOOT: &str = "test-boot";

/// The marker of the trees this test run starts; unique per run.
fn marker(attempt: u64) -> AttemptMarker {
    let owner = std::env::var(MARKER_OWNER_ENV)
        .unwrap_or_else(|_| format!("process-tree-test-{}", std::process::id()));
    AttemptMarker::new(&owner, attempt)
}

fn recorded(root: Option<ProcessIdentity>, attempt: u64) -> RecordedLaunch {
    RecordedLaunch {
        root,
        boot_id: BOOT.to_owned(),
        marker: marker(attempt),
    }
}
const GONE_WITHIN: Duration = Duration::from_secs(10);

type TestResult = Result<(), String>;
type TestFn = fn() -> std::pin::Pin<Box<dyn Future<Output = TestResult>>>;

fn main() -> ExitCode {
    match std::env::var(ROLE_ENV).as_deref() {
        Ok("owner") => run_owner(),
        Ok("child") => run_child(),
        Ok("console") => run_console(),
        Ok("grandchild") => {
            std::thread::sleep(Duration::from_secs(120));
            ExitCode::SUCCESS
        }
        _ => run_tests(),
    }
}

/// Starts a tree (child and grandchild) like the node does, prints the identities, then
/// sleeps until it is killed.
fn run_owner() -> ExitCode {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return ExitCode::FAILURE;
    };
    runtime.block_on(async {
        let Ok((tree, grandchild)) = spawn_tree(&marker(1)).await else {
            return ExitCode::FAILURE;
        };
        let child = tree.identity();
        println!(
            "tree {} {} {} {}",
            child.pid, child.start_time, grandchild.pid, grandchild.start_time
        );
        tokio::time::sleep(Duration::from_secs(120)).await;
        drop(tree);
        ExitCode::SUCCESS
    })
}

/// Starts the grandchild, prints its pid, then sleeps.
fn run_child() -> ExitCode {
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::FAILURE;
    };
    let mut command = std::process::Command::new(exe);
    command
        .env(ROLE_ENV, "grandchild")
        .env_remove(ESCAPE_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    if std::env::var_os(ESCAPE_ENV).is_some() {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let grandchild = command.spawn();
    let Ok(grandchild) = grandchild else {
        return ExitCode::FAILURE;
    };
    let mut out = std::io::stdout();
    if writeln!(out, "grandchild {}", grandchild.id())
        .and_then(|()| out.flush())
        .is_err()
    {
        return ExitCode::FAILURE;
    }
    std::thread::sleep(Duration::from_secs(120));
    ExitCode::SUCCESS
}

/// Prints how many processes share this process's console (Windows), then exits.
fn run_console() -> ExitCode {
    #[cfg(windows)]
    let count = {
        let mut list = [0u32; 16];
        // SAFETY: `list` is a writable buffer of 16 process ids.
        unsafe { windows_sys::Win32::System::Console::GetConsoleProcessList(list.as_mut_ptr(), 16) }
    };
    #[cfg(not(windows))]
    let count = 1;
    println!("console {count}");
    ExitCode::SUCCESS
}

fn run_tests() -> ExitCode {
    let filter: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("cannot start tokio: {e}");
            return ExitCode::FAILURE;
        }
    };
    let tests: [(&str, TestFn); 12] = [
        ("kill_tree_ends_child_and_grandchild", || {
            Box::pin(kill_tree_ends_child_and_grandchild())
        }),
        ("dropping_the_tree_ends_it", || {
            Box::pin(dropping_the_tree_ends_it())
        }),
        ("recorded_tree_is_killed_after_restart", || {
            Box::pin(recorded_tree_is_killed_after_restart())
        }),
        ("recorded_live_tree_is_killed", || {
            Box::pin(recorded_live_tree_is_killed())
        }),
        ("recorded_tree_that_ended_is_gone", || {
            Box::pin(recorded_tree_that_ended_is_gone())
        }),
        ("reused_pid_is_left_alone", || {
            Box::pin(reused_pid_is_left_alone())
        }),
        ("unrecorded_root_is_found_by_its_marker", || {
            Box::pin(unrecorded_root_is_found_by_its_marker())
        }),
        ("another_boot_is_gone", || Box::pin(another_boot_is_gone())),
        ("a_grandchild_outside_the_group_is_ended", || {
            Box::pin(a_grandchild_outside_the_group_is_ended())
        }),
        ("a_root_outside_its_group_is_alive_and_ended", || {
            Box::pin(a_root_outside_its_group_is_alive_and_ended())
        }),
        ("a_marked_descendant_keeps_a_tree_alive", || {
            Box::pin(a_marked_descendant_keeps_a_tree_alive())
        }),
        ("the_tree_has_a_console_of_its_own", || {
            Box::pin(the_tree_has_a_console_of_its_own())
        }),
    ];
    let mut failed = 0;
    let mut ran = 0;
    for (name, test) in tests {
        if !filter.is_empty() && !filter.iter().any(|f| name.contains(f.as_str())) {
            continue;
        }
        ran += 1;
        match runtime.block_on(test()) {
            Ok(()) => println!("test {name} ... ok"),
            Err(message) => {
                failed += 1;
                println!("test {name} ... FAILED\n    {message}");
            }
        }
    }
    println!(
        "\ntest result: {}. {} passed; {failed} failed",
        if failed == 0 { "ok" } else { "FAILED" },
        ran - failed
    );
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Starts the child (which starts the grandchild) with `marker` in its environment and
/// returns the tree and the grandchild's identity.
async fn spawn_tree(marker: &AttemptMarker) -> Result<(ProcessTree, ProcessIdentity), String> {
    spawn_tree_with(marker, false).await
}

async fn spawn_tree_with(
    marker: &AttemptMarker,
    escape: bool,
) -> Result<(ProcessTree, ProcessIdentity), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    if escape {
        command.env(ESCAPE_ENV, "1");
    }
    command
        .env(ROLE_ENV, "child")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    marker.apply(&mut command);
    let mut tree = ProcessTree::spawn(command).map_err(|e| e.to_string())?;
    let stdout = tree.take_stdout().ok_or("no stdout")?;
    let mut line = String::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        BufReader::new(stdout).read_line(&mut line),
    )
    .await
    .map_err(|_| "the child did not report its grandchild in time".to_owned())?
    .map_err(|e| e.to_string())?;
    let pid: u32 = line
        .trim()
        .strip_prefix("grandchild ")
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| format!("unexpected line from the child: {line:?}"))?;
    let grandchild = process_identity(pid)
        .map_err(|e| e.to_string())?
        .ok_or("the grandchild is not running")?;
    if !tree.identity().is_running() {
        return Err("the child is not running".to_owned());
    }
    Ok((tree, grandchild))
}

async fn assert_gone(processes: &[ProcessIdentity]) -> TestResult {
    let deadline = tokio::time::Instant::now() + GONE_WITHIN;
    loop {
        let alive: Vec<_> = processes.iter().filter(|p| p.is_running()).collect();
        if alive.is_empty() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("still running after {GONE_WITHIN:?}: {alive:?}"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn kill_tree_ends_child_and_grandchild() -> TestResult {
    let (mut tree, grandchild) = spawn_tree(&marker(2)).await?;
    let child = tree.identity();
    tree.kill_tree(GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    assert_gone(&[child, grandchild]).await
}

/// The tree's root does not share the owner's console (Windows), so the owner's
/// Ctrl+C or Ctrl+Break does not reach the agent before the owner ends it in order.
async fn the_tree_has_a_console_of_its_own() -> TestResult {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    command
        .env(ROLE_ENV, "console")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut tree = ProcessTree::spawn(command).map_err(|e| e.to_string())?;
    let stdout = tree.take_stdout().ok_or("no stdout")?;
    let mut line = String::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        BufReader::new(stdout).read_line(&mut line),
    )
    .await
    .map_err(|_| "no answer".to_owned())?
    .map_err(|e| e.to_string())?;
    tree.kill_tree(GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    if line.trim() != "console 1" {
        return Err(format!("the console is shared: {line:?}"));
    }
    Ok(())
}

/// A grandchild in a process group of its own (Unix) is found by the marker.
async fn a_grandchild_outside_the_group_is_ended() -> TestResult {
    let marker = marker(10);
    let (tree, grandchild) = spawn_tree_with(&marker, true).await?;
    let mut tree = tree.with_marker(marker);
    let child = tree.identity();
    tree.kill_tree(GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    assert_gone(&[child, grandchild]).await
}

/// A recorded root that leads no process group (Unix) still counts as running, and is ended.
async fn a_root_outside_its_group_is_alive_and_ended() -> TestResult {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // In this process's group: started without `ProcessTree`.
    let mut child = Command::new(exe)
        .env(ROLE_ENV, "grandchild")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let pid = child.id().ok_or("no pid")?;
    let root = process_identity(pid)
        .map_err(|e| e.to_string())?
        .ok_or("the child is not running")?;
    let launch = recorded(Some(root), 11);
    if !recorded_tree_alive(&launch, BOOT).map_err(|e| e.to_string())? {
        return Err("a running root counts as gone".to_owned());
    }
    let ended = kill_recorded_tree(&launch, BOOT, GONE_WITHIN);
    // Reaped meanwhile, as init does for the children of a node that is gone.
    let (outcome, _) = tokio::join!(ended, child.wait());
    if outcome.map_err(|e| e.to_string())? != RecordedTree::Killed {
        return Err("the root was not ended".to_owned());
    }
    assert_gone(&[root]).await?;
    match recorded_tree_alive(&launch, BOOT) {
        Ok(false) => Ok(()),
        other => Err(format!("expected gone, got {other:?}")),
    }
}

/// The root has ended, and a descendant in a group of its own still runs: found by its
/// marker (Unix) or its parent's pid (Windows).
async fn a_marked_descendant_keeps_a_tree_alive() -> TestResult {
    let marker = marker(12);
    let (mut tree, grandchild) = spawn_tree_with(&marker, true).await?;
    let root = tree.identity();
    if cfg!(windows) {
        // Its Job Object ends the descendants with the root here.
        drop(tree);
        return assert_gone(&[root, grandchild]).await;
    }
    // Only the root's group: the tree does not know the marker.
    tree.kill_tree(GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    let launch = recorded(Some(root), 12);
    if root.is_running() || !grandchild.is_running() {
        return Err("the grandchild was to outlive the root".to_owned());
    }
    if !recorded_tree_alive(&launch, BOOT).map_err(|e| e.to_string())? {
        return Err("a tree with a running descendant counts as gone".to_owned());
    }
    kill_recorded_tree(&launch, BOOT, GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    assert_gone(&[grandchild]).await
}

async fn dropping_the_tree_ends_it() -> TestResult {
    let (tree, grandchild) = spawn_tree(&marker(3)).await?;
    let child = tree.identity();
    drop(tree);
    assert_gone(&[child, grandchild]).await
}

async fn recorded_tree_is_killed_after_restart() -> TestResult {
    owner_dies_then_tree_is_ended(true).await
}

async fn unrecorded_root_is_found_by_its_marker() -> TestResult {
    owner_dies_then_tree_is_ended(false).await
}

/// The owner stands for the node program: it starts a tree (attempt 1 of its marker) and
/// is then killed hard. With `root_recorded: false` the owner died before it recorded the
/// root's pid, so only the marker identifies the tree.
async fn owner_dies_then_tree_is_ended(root_recorded: bool) -> TestResult {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut owner = Command::new(exe);
    let marker_owner = format!(
        "process-tree-test-{}-{}",
        std::process::id(),
        u8::from(root_recorded)
    );
    owner
        .env(ROLE_ENV, "owner")
        .env(MARKER_OWNER_ENV, &marker_owner)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut owner = owner.spawn().map_err(|e| e.to_string())?;
    let stdout = owner.stdout.take().ok_or("no stdout")?;
    let mut line = String::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        BufReader::new(stdout).read_line(&mut line),
    )
    .await
    .map_err(|_| "the owner did not report its tree in time".to_owned())?
    .map_err(|e| e.to_string())?;
    let numbers: Vec<u64> = line
        .trim()
        .strip_prefix("tree ")
        .map(|rest| rest.split(' ').filter_map(|n| n.parse().ok()).collect())
        .unwrap_or_default();
    let [child_pid, child_start, grandchild_pid, grandchild_start] = numbers[..] else {
        return Err(format!("unexpected line from the owner: {line:?}"));
    };
    let identity = |pid: u64, start_time: u64| -> Result<ProcessIdentity, String> {
        Ok(ProcessIdentity {
            pid: u32::try_from(pid).map_err(|e| e.to_string())?,
            start_time,
        })
    };
    let child = identity(child_pid, child_start)?;
    let grandchild = identity(grandchild_pid, grandchild_start)?;
    let launch = RecordedLaunch {
        root: root_recorded.then_some(child),
        boot_id: BOOT.to_owned(),
        marker: AttemptMarker::new(&marker_owner, 1),
    };

    owner.kill().await.map_err(|e| e.to_string())?;

    if cfg!(windows) {
        // Kill-on-close: the tree dies with its owner.
        assert_gone(&[child, grandchild]).await?;
        let outcome = kill_recorded_tree(&launch, BOOT, GONE_WITHIN)
            .await
            .map_err(|e| e.to_string())?;
        if outcome != RecordedTree::Gone {
            return Err(format!("expected Gone, got {outcome:?}"));
        }
        Ok(())
    } else {
        // A process group outlives its owner; the restarted owner kills it.
        if !child.is_running() || !grandchild.is_running() {
            return Err("the tree died with its owner, which Unix does not do".to_owned());
        }
        let outcome = kill_recorded_tree(&launch, BOOT, GONE_WITHIN)
            .await
            .map_err(|e| e.to_string())?;
        if outcome != RecordedTree::Killed {
            return Err(format!("expected Killed, got {outcome:?}"));
        }
        assert_gone(&[child, grandchild]).await
    }
}

/// Windows only: a tree whose Job Object is still open (here: leaked) is ended from its
/// recorded identity by walking the descendants. (On Unix the leaked, unreaped child
/// would stay a zombie member of its group; the owner test covers Unix.)
async fn recorded_live_tree_is_killed() -> TestResult {
    if !cfg!(windows) {
        return Ok(());
    }
    let (tree, grandchild) = spawn_tree(&marker(4)).await?;
    let child = tree.identity();
    std::mem::forget(tree);
    let outcome = kill_recorded_tree(&recorded(Some(child), 4), BOOT, GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    if outcome != RecordedTree::Killed {
        return Err(format!("expected Killed, got {outcome:?}"));
    }
    assert_gone(&[child, grandchild]).await
}

async fn recorded_tree_that_ended_is_gone() -> TestResult {
    let (mut tree, _grandchild) = spawn_tree(&marker(5)).await?;
    let child = tree.identity();
    tree.kill_tree(GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    let outcome = kill_recorded_tree(&recorded(Some(child), 5), BOOT, GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    if outcome == RecordedTree::Gone {
        Ok(())
    } else {
        Err(format!("expected Gone, got {outcome:?}"))
    }
}

async fn reused_pid_is_left_alone() -> TestResult {
    // This very process, recorded with a different start time, stands for a pid that was
    // reused by an unrelated process.
    let me = process_identity(std::process::id())
        .map_err(|e| e.to_string())?
        .ok_or("cannot read this process's identity")?;
    let other = ProcessIdentity {
        pid: me.pid,
        start_time: me.start_time.wrapping_add(1),
    };
    let outcome = kill_recorded_tree(&recorded(Some(other), 6), BOOT, GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    if outcome == RecordedTree::Gone && me.is_running() {
        Ok(())
    } else {
        Err(format!("expected Gone, got {outcome:?}"))
    }
}

async fn another_boot_is_gone() -> TestResult {
    // A launch recorded in an earlier boot cannot have processes any more, even if a pid
    // and start time happen to match one now.
    let (mut tree, grandchild) = spawn_tree(&marker(7)).await?;
    let child = tree.identity();
    let outcome = kill_recorded_tree(&recorded(Some(child), 7), "earlier-boot", GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    let untouched = child.is_running() && grandchild.is_running();
    tree.kill_tree(GONE_WITHIN)
        .await
        .map_err(|e| e.to_string())?;
    if outcome == RecordedTree::Gone && untouched {
        Ok(())
    } else {
        Err(format!("expected Gone and a live tree, got {outcome:?}"))
    }
}
