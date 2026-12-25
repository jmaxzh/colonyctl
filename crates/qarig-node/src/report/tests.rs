use qarig_protocol::ids::{AttemptNo, JobId, LeaseEpoch};

use super::*;

fn ids() -> AttemptIds {
    AttemptIds {
        job: JobId::new(3),
        attempt: AttemptNo::FIRST,
        epoch: LeaseEpoch::new(57),
    }
}

fn check(id: &str) -> CheckSpec {
    CheckSpec {
        id: CheckId::new(id),
        title: format!("{id} holds"),
    }
}

/// Known secrets are masked in text; any other file is copied as it is, under the digest of
/// what was copied.
#[test]
fn text_is_masked_and_data_is_not() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let copies = dir.path().join("evidence");
    let redactor = Redactor::default();
    redactor.add("s3cret-token");
    let copied = |name: &str, content: &[u8]| {
        let source = dir.path().join(name);
        std::fs::write(&source, content).unwrap_or_else(|e| panic!("{e}"));
        let copied = copy(&source, &copies, 1024, &redactor).unwrap_or_else(|e| panic!("{e}"));
        let bytes = std::fs::read(copies.join(copied.sha256.to_hex()));
        let bytes = bytes.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(Sha256Digest::of(&bytes), copied.sha256);
        assert_eq!(bytes.len() as u64, copied.size);
        bytes
    };
    let text = copied("a.log", b"token=s3cret-token end");
    assert!(!String::from_utf8_lossy(&text).contains("s3cret-token"));
    let data = b"\x89PNG\xff s3cret-token";
    assert_eq!(copied("a.png", data), data);
    // No half-written file is left.
    let names: Vec<String> = std::fs::read_dir(&copies)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.len() == 2 && names.iter().all(|n| n.len() == 64),
        "{names:?}"
    );
}

#[test]
fn the_room_for_evidence_is_limited() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let source = dir.path().join("a.bin");
    std::fs::write(&source, [0xff; 100]).unwrap_or_else(|e| panic!("{e}"));
    let error = copy(&source, dir.path(), 99, &Redactor::default()).err();
    assert!(error.is_some_and(|e| e.to_string().contains("all evidence of a job")));
}

/// git sees nothing of the directory, so neither `git add` takes the evidence nor does it
/// keep the worktree from being removed.
#[test]
fn git_ignores_the_evidence_in_a_worktree() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    git(&["init", "-q"]);
    let evidence = make_evidence_dir(dir.path(), ids()).unwrap_or_else(|e| panic!("{e}"));
    assert!(evidence.ends_with(".qarig/evidence/57"));
    std::fs::write(evidence.join("a.png"), "x").unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(git(&["status", "--porcelain", "--untracked-files=all"]), "");
    // As cleaning up looks for untracked files.
    let others = ["ls-files", "--others", "--exclude-per-directory=.gitignore"];
    assert_eq!(git(&others), "");
}

#[test]
fn the_agent_is_told_what_to_report_and_how() {
    let text = instructions(
        &[check("A1"), check("A2")],
        Some(Path::new("/w/.qarig/evidence/57")),
    );
    for part in [
        "- A1: A1 holds\n- A2: A2 holds",
        "tools.mcp__qarig_report__report_check",
        "/w/.qarig/evidence/57",
        "`baseline`",
    ] {
        assert!(text.contains(part), "{part}");
    }
    assert!(reminder(&[CheckId::new("A2")]).contains("no result yet: A2."));
    // Codex shows the model only the server's instructions.
    assert!(INSTRUCTIONS.contains("report_check {id, status, observation, evidence}"));
}
