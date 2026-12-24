use std::sync::Mutex;

use super::*;

/// Answers commands from a script and records them; nothing runs.
#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<String>>,
    /// `(start of the command, exit codes in order; the last one repeats)`.
    answers: Mutex<Vec<(&'static str, Vec<i32>)>>,
}

impl Recorder {
    fn answering(answers: &[(&'static str, &[i32])]) -> Self {
        Self {
            calls: Mutex::default(),
            answers: Mutex::new(answers.iter().map(|(c, a)| (*c, a.to_vec())).collect()),
        }
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap_or_else(|e| panic!("{e}")))
    }
}

impl CommandRunner for &Recorder {
    fn run(&self, program: &str, args: &[&str]) -> io::Result<CommandOutput> {
        let call = format!("{program} {}", args.join(" "));
        let mut answers = self.answers.lock().unwrap_or_else(|e| panic!("{e}"));
        let code = answers
            .iter_mut()
            .find(|(command, _)| call.starts_with(command))
            .map_or(0, |(_, codes)| match codes.len() {
                1 => codes[0],
                _ => codes.remove(0),
            });
        self.calls
            .lock()
            .unwrap_or_else(|e| panic!("{e}"))
            .push(call);
        Ok(CommandOutput {
            code: Some(code),
            text: "what it printed".to_owned(),
        })
    }
}

const SID: &str = "S-1-5-21-1-2-3-1001";

#[test]
fn ids_differ_by_program_and_data_directory() {
    let id = |program, dir: &str| ServiceSpec::new(program, dir).id();
    let node = id(BackgroundProgram::Node, "/home/me/colonyctl");
    // Stable: an installed program must be found again by later versions.
    assert_eq!(node, "node-33c44ddc");
    assert_ne!(node, id(BackgroundProgram::Hub, "/home/me/colonyctl"));
    assert_ne!(node, id(BackgroundProgram::Node, "/home/you/colonyctl"));
}

#[test]
fn trailing_backslashes_do_not_escape_the_quote() {
    assert_eq!(quote_argument(r"C:\my data"), r#""C:\my data""#);
    assert_eq!(quote_argument(r"C:\"), r#""C:\\""#);
}

#[test]
fn text_is_escaped_for_xml() {
    assert_eq!(xml_escape(r#"R&D <"x">"#), "R&amp;D &lt;&quot;x&quot;&gt;");
}

#[cfg(windows)]
#[test]
fn the_scheduled_task() {
    let recorder = Recorder::default();
    for (program, name) in [
        (BackgroundProgram::Node, "task_node"),
        (BackgroundProgram::Hub, "task_hub"),
    ] {
        let spec = ServiceSpec::new(program, r"C:\Users\me\R&D colonyctl");
        let task = TaskScheduler::new(spec, SID, &recorder);
        insta::assert_snapshot!(name, task.definition());
    }
    assert!(recorder.calls().is_empty());
}

#[test]
fn the_scheduled_tasks_commands() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let recorder = Recorder::default();
    let spec = ServiceSpec::new(BackgroundProgram::Node, dir.path());
    let name = format!("colonyctl-{}", spec.id());
    let task = TaskScheduler::new(spec, SID, &recorder);
    task.register().unwrap_or_else(|e| panic!("{e}"));
    let file = dir.path().join(format!("{name}.xml"));
    let calls = recorder.calls();
    assert_eq!(
        calls,
        [format!(
            "schtasks /Create /TN {name} /XML {} /F",
            file.display()
        )]
    );
    assert!(!file.exists(), "the definition is only passed on");
    task.start().unwrap_or_else(|e| panic!("{e}"));
    task.stop().unwrap_or_else(|e| panic!("{e}"));
    task.unregister().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        recorder.calls(),
        [
            format!("schtasks /Run /TN {name}"),
            format!("schtasks /End /TN {name}"),
            format!("schtasks /Query /TN {name}"),
            format!("schtasks /Delete /TN {name} /F"),
        ]
    );
}

#[test]
fn a_path_that_names_a_variable_is_refused() {
    let recorder = Recorder::default();
    for (dir, good) in [
        (r"C:\100% mine", true),
        (r"C:\%TEMP%\colonyctl", false),
        (r"C:\a%b%c", false),
    ] {
        let spec = ServiceSpec::new(BackgroundProgram::Node, dir);
        let task = TaskScheduler::new(spec, SID, &recorder);
        assert_eq!(task.check().is_ok(), good, "{dir}");
        if !good {
            assert!(task.register().is_err(), "{dir}");
        }
    }
    assert!(recorder.calls().is_empty());
}

#[test]
fn a_task_that_does_not_exist() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let recorder = Recorder::answering(&[("schtasks", &[1])]);
    let task = TaskScheduler::new(
        ServiceSpec::new(BackgroundProgram::Node, dir.path()),
        SID,
        &recorder,
    );
    assert_eq!(task.registered().ok(), Some(false));
    assert!(task.stop().is_ok());
    assert!(task.unregister().is_ok());
    let error = task.start().map_err(|e| e.to_string()).err();
    assert_eq!(
        error.as_deref(),
        Some("`schtasks /Run` ended with code 1: what it printed")
    );
    assert!(task.register().is_err());
}

fn agent<'a>(
    program: BackgroundProgram,
    agents_dir: &Path,
    recorder: &'a Recorder,
) -> LaunchAgent<&'a Recorder> {
    let spec = ServiceSpec::new(program, "/Users/me/Library/Application Support/colonyctl");
    let path = "/opt/homebrew/bin:/usr/bin:/bin";
    let mut agent = LaunchAgent::new(spec, agents_dir, 501, path, recorder);
    agent.pause = Duration::from_millis(5);
    agent
}

#[test]
fn the_launch_agent() {
    let recorder = Recorder::default();
    for (program, name) in [
        (BackgroundProgram::Node, "agent_node"),
        (BackgroundProgram::Hub, "agent_hub"),
    ] {
        // As on macOS, whichever platform the test runs on.
        let definition = agent(program, Path::new("/x"), &recorder)
            .definition()
            .replace('\\', "/")
            .replace("colonyctl.exe", "colonyctl");
        insta::assert_snapshot!(name, definition);
    }
}

#[test]
fn the_launch_agents_commands() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let agents = dir.path().join("LaunchAgents");
    // Loaded until the third look after `bootout`; the first `bootstrap` comes too early.
    let recorder = Recorder::answering(&[
        ("launchctl print", &[0, 0, 0, 113, 113, 0]),
        ("launchctl bootout", &[36]),
        ("launchctl bootstrap", &[5, 0]),
    ]);
    let agent = agent(BackgroundProgram::Node, &agents, &recorder);
    let label = agent.label();
    assert_eq!(agent.registered().ok(), Some(false));
    agent.register().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(agent.registered().ok(), Some(true));
    assert!(recorder.calls().is_empty(), "registering starts nothing");

    agent.stop().unwrap_or_else(|e| panic!("{e}"));
    let print = format!("launchctl print gui/501/{label}");
    assert_eq!(
        recorder.calls(),
        [
            print.clone(),
            format!("launchctl bootout gui/501/{label}"),
            print.clone(),
            print.clone(),
            print.clone(),
        ]
    );
    agent.start().unwrap_or_else(|e| panic!("{e}"));
    let file = agents.join(format!("{label}.plist"));
    let bootstrap = format!("launchctl bootstrap gui/501 {}", file.display());
    assert_eq!(
        recorder.calls(),
        [
            format!("launchctl enable gui/501/{label}"),
            bootstrap.clone(),
            print,
            bootstrap,
        ]
    );
    agent.unregister().unwrap_or_else(|e| panic!("{e}"));
    assert!(!file.exists());
    assert!(agent.unregister().is_ok());
}

#[test]
fn an_agent_that_cannot_be_loaded_or_ended() {
    let recorder =
        Recorder::answering(&[("launchctl print", &[113]), ("launchctl bootstrap", &[125])]);
    let agent = agent(BackgroundProgram::Hub, Path::new("/x"), &recorder);
    assert!(agent.stop().is_ok(), "it does not run");
    let error = agent.start().map_err(|e| e.to_string()).err();
    assert_eq!(
        error.as_deref(),
        Some("`launchctl bootstrap` ended with code 125: what it printed")
    );
}

#[cfg(unix)]
#[test]
fn the_path_keeps_what_the_shell_had() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let local = home.path().join(".local/bin");
    std::fs::create_dir_all(&local).unwrap_or_else(|e| panic!("{e}"));
    let path = login_path("/my/tools::relative:/usr/bin", home.path());
    let expected = format!("/my/tools:/usr/bin:{}", local.display());
    assert!(path.starts_with(&expected), "{path}");
    assert_eq!(login_path(&path, home.path()), path);
}

#[cfg(windows)]
#[test]
fn the_current_users_sid_is_text() {
    let sid = crate::private_file::current_user_sid().unwrap_or_else(|e| panic!("{e}"));
    assert!(sid.starts_with("S-1-") && !sid.contains('\0'), "{sid}");
}
