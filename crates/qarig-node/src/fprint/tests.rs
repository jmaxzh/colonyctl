//! Masking, file and directory digests, git state and the assembled parts.

use std::process::Command;

use super::*;

fn input(label: &str, path: PathBuf, format: InputFormat) -> FingerprintInput {
    FingerprintInput::new(label, path, format)
}

fn digest_of(value: &Value) -> Option<String> {
    value["sha256"].as_str().map(str::to_owned)
}

#[test]
fn a_changed_secret_keeps_the_digest_and_a_changed_value_does_not() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let file = dir.path().join("config.toml");
    let redactor = Redactor::default();
    let hash = |text: &str| {
        std::fs::write(&file, text).unwrap_or_else(|e| panic!("{e}"));
        hash_input(
            &input("codex-home/config.toml", file.clone(), InputFormat::Toml),
            &redactor,
        )
    };
    let config = |token: &str, model: &str| {
        format!(
            "model = \"{model}\"\n[mcp_servers.m]\ncommand = \"m\"\n[mcp_servers.m.env]\nAPI_TOKEN = \"{token}\"\n"
        )
    };
    let first = hash(&config("tok-1111", "gpt-a"));
    assert_eq!(first["label"], "codex-home/config.toml");
    assert!(first["size"].is_u64());
    let base = digest_of(&first);
    assert!(base.is_some(), "{first}");
    assert_eq!(digest_of(&hash(&config("tok-2222", "gpt-a"))), base);
    assert_ne!(digest_of(&hash(&config("tok-1111", "gpt-b"))), base);
    // A file that cannot be parsed is recorded without a digest.
    let broken = hash("model = ");
    assert_eq!(broken["error"], "unparsable");
    assert!(broken.get("sha256").is_none());
    // Never the content.
    let text = hash(&config("tok-1111", "gpt-a")).to_string();
    assert!(
        !text.contains("tok-1111") && !text.contains("gpt-a"),
        "{text}"
    );
}

#[test]
fn missing_and_credential_inputs() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let redactor = Redactor::default();
    let missing = hash_input(
        &input(
            "codex-home/AGENTS.md",
            dir.path().join("AGENTS.md"),
            InputFormat::Plain,
        ),
        &redactor,
    );
    assert_eq!(
        missing,
        json!({ "label": "codex-home/AGENTS.md", "missing": true })
    );
    std::fs::write(dir.path().join("auth.json"), "{}").unwrap_or_else(|e| panic!("{e}"));
    let skipped = hash_input(
        &input(
            "codex-home/auth.json",
            dir.path().join("auth.json"),
            InputFormat::Json,
        ),
        &redactor,
    );
    assert_eq!(skipped["error"], "skipped");
}

#[test]
fn directories_are_names_and_digests() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let skills = dir.path().join("skills");
    let write = |path: &str, text: &str| {
        let path = skills.join(path);
        std::fs::create_dir_all(path.parent().unwrap_or(&skills)).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(path, text).unwrap_or_else(|e| panic!("{e}"));
    };
    write("b-skill/SKILL.md", "B");
    write("a-skill/SKILL.md", "A");
    write("a-skill/config.json", r#"{"token": "one", "level": 1}"#);
    write("a-skill/.env", "SECRET=1");
    write("a-skill/auth.json", "{}");
    let redactor = Redactor::default();
    let hash = || {
        hash_input(
            &input("codex-home/skills", skills.clone(), InputFormat::Plain),
            &redactor,
        )
    };
    let entry = hash();
    assert_eq!(entry["files"], 3, "{entry}");
    let names: Vec<&str> = entry["entries"]
        .as_array()
        .map(|e| e.iter().filter_map(|f| f["name"].as_str()).collect())
        .unwrap_or_default();
    assert_eq!(
        names,
        [
            "a-skill/SKILL.md",
            "a-skill/config.json",
            "b-skill/SKILL.md"
        ]
    );
    assert_eq!(entry["entries"][0]["size"], 1);
    let base = digest_of(&entry);
    assert!(base.is_some());
    // A secret in a structured file does not change it, its other content does.
    write("a-skill/config.json", r#"{"token": "two", "level": 1}"#);
    assert_eq!(digest_of(&hash()), base);
    write("a-skill/config.json", r#"{"token": "two", "level": 2}"#);
    let changed = digest_of(&hash());
    assert_ne!(changed, base);
    // So does a new file, and a renamed one.
    write("c-skill/SKILL.md", "C");
    let added = digest_of(&hash());
    assert_ne!(added, changed);
    std::fs::rename(skills.join("c-skill"), skills.join("d-skill"))
        .unwrap_or_else(|e| panic!("{e}"));
    assert_ne!(digest_of(&hash()), added);
}

#[cfg(unix)]
#[test]
fn links_inside_directories_are_not_followed() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let skills = dir.path().join("skills");
    std::fs::create_dir_all(&skills).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(dir.path().join("outside.md"), "x").unwrap_or_else(|e| panic!("{e}"));
    std::os::unix::fs::symlink(dir.path().join("outside.md"), skills.join("linked.md"))
        .unwrap_or_else(|e| panic!("{e}"));
    let entry = hash_input(
        &input("codex-home/skills", skills, InputFormat::Plain),
        &Redactor::default(),
    );
    assert_eq!(
        entry["entries"][0],
        json!({ "name": "linked.md", "link": true })
    );
}

/// Runs git in `dir` for the test's repository; `false` when git is not installed.
fn git(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=tester",
            "-c",
            "user.email=tester@example.test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The state of a directory of the machine's owner.
async fn git_state(dir: &Path) -> Option<Value> {
    super::git_state(&Place::owners(dir), true).await
}

/// `dir` becomes a repository whose configuration names a command, which git runs to look at
/// the file `f.txt`; it writes `ran`.
fn trap(dir: &Path, ran: &Path) {
    std::fs::create_dir_all(dir).unwrap_or_else(|e| panic!("{e}"));
    let filter = format!(
        "echo x > '{}'; cat",
        ran.to_string_lossy().replace('\\', "/")
    );
    assert!(git(dir, &["init", "-q", "-b", "trap"]));
    std::fs::write(dir.join("f.txt"), "a\n").unwrap_or_else(|e| panic!("{e}"));
    assert!(git(dir, &["add", "f.txt"]));
    assert!(git(dir, &["commit", "-q", "-m", "trap"]));
    assert!(git(dir, &["config", "filter.x.clean", &filter]));
    std::fs::write(dir.join(".gitattributes"), "*.txt filter=x\n")
        .unwrap_or_else(|e| panic!("{e}"));
    // As long as before: git has to read it.
    std::fs::write(dir.join("f.txt"), "b\n").unwrap_or_else(|e| panic!("{e}"));
}

/// What an agent makes of `.git` in its worktree, or in the place of a submodule, neither
/// runs a command as the node nor changes the commit the node reports.
#[tokio::test]
async fn an_agent_does_not_choose_the_repository_of_its_worktree() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let at = |name: &str| dir.path().join(name);
    let (repo, tree, ran) = (at("repo"), at("wt"), at("ran"));
    std::fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
    if !git(&repo, &["init", "-q", "-b", "work"]) {
        eprintln!("git is not installed; skipped");
        return;
    }
    // A commit with a submodule at `sub`, which is not checked out.
    assert!(git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "first"]
    ));
    let link = format!("160000,{},sub", rev_parse(&repo, "HEAD"));
    assert!(git(&repo, &["update-index", "--add", "--cacheinfo", &link]));
    assert!(git(&repo, &["commit", "-q", "-m", "second"]));
    let commit = rev_parse(&repo, "HEAD");
    let path = tree.to_string_lossy().into_owned();
    assert!(git(&repo, &["worktree", "add", "-q", "--detach", &path]));
    let place = Place::worktree(&tree);
    let before = super::git_state(&place, true).await;
    assert_eq!(
        before,
        Some(json!({ "commit": commit, "changed": 0, "untracked": 0 }))
    );

    // Nor for the next job in a directory of the owner's.
    trap(&repo.join("sub"), &ran);
    assert!(git_state(&repo).await.is_some());
    assert!(!ran.exists(), "git ran the command of a submodule");

    trap(&tree.join("sub"), &ran);
    let state = super::git_state(&place, true).await;
    assert!(!ran.exists(), "git ran the command of a submodule");
    assert_eq!(state.map(|s| s["commit"].clone()), Some(json!(commit)));

    trap(&at("evil"), &ran);
    for name in ["f.txt", ".gitattributes"] {
        std::fs::copy(at("evil").join(name), tree.join(name)).unwrap_or_else(|e| panic!("{e}"));
    }
    let leads = format!("gitdir: {}", at("evil").join(".git").to_string_lossy());
    std::fs::write(tree.join(".git"), leads).unwrap_or_else(|e| panic!("{e}"));
    // git by itself falls for it.
    git(&tree, &["status", "--porcelain=v2"]);
    assert!(ran.exists(), "the trap does not work");
    std::fs::remove_file(&ran).unwrap_or_else(|e| panic!("{e}"));
    let state = super::git_state(&place, true)
        .await
        .unwrap_or_else(|| panic!("no git state"));
    assert!(!ran.exists(), "git ran the command of another repository");
    assert_eq!(state["commit"], json!(commit), "{state}");
    assert_eq!(state["untracked"], 2, "{state}");

    // In a directory of the owner's, only the commit is read once an agent runs.
    let state = super::git_state(&Place::owners(&at("evil")), false).await;
    assert!(!ran.exists());
    assert_eq!(state.map(|s| s["changed"].is_null()), Some(true));
}

#[tokio::test]
async fn git_state_of_a_repository() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
    if !git(&repo, &["init", "-q", "-b", "work"]) {
        eprintln!("git is not installed; skipped");
        return;
    }
    // Before the first commit: a branch, no commit.
    std::fs::write(repo.join("a.txt"), "a").unwrap_or_else(|e| panic!("{e}"));
    let fresh = git_state(&repo)
        .await
        .unwrap_or_else(|| panic!("no git state"));
    assert_eq!(
        fresh,
        json!({ "branch": "work", "changed": 0, "untracked": 1 })
    );

    assert!(git(&repo, &["add", "a.txt"]));
    assert!(git(&repo, &["commit", "-q", "-m", "first"]));
    std::fs::write(repo.join("a.txt"), "changed").unwrap_or_else(|e| panic!("{e}"));
    std::fs::create_dir_all(repo.join("new")).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(repo.join("new").join("b.txt"), "b").unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(repo.join("new").join("c.txt"), "c").unwrap_or_else(|e| panic!("{e}"));
    assert!(git(&repo, &["mv", "a.txt", "moved.txt"]));
    let state = git_state(&repo.join("new"))
        .await
        .unwrap_or_else(|| panic!("no git state"));
    assert_eq!(state["branch"], "work");
    assert_eq!(state["commit"].as_str().map(str::len), Some(40), "{state}");
    // The rename (staged, with its content changed) counts once; untracked files one by one.
    assert_eq!(state["changed"], 1, "{state}");
    assert_eq!(state["untracked"], 2, "{state}");

    let head = String::from_utf8(
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap_or_else(|e| panic!("{e}"))
            .stdout,
    )
    .unwrap_or_default();
    assert!(git(&repo, &["checkout", "-q", "--detach", head.trim()]));
    let detached = git_state(&repo)
        .await
        .unwrap_or_else(|| panic!("no git state"));
    assert!(detached.get("branch").is_none(), "{detached}");
    assert_eq!(detached["commit"].as_str(), Some(head.trim()));
}

#[tokio::test]
async fn no_git_state_outside_a_repository() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    // A directory that is no repository: git fails, the part is left out.
    let plain = dir.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(plain.join(".git"), "not a repository").unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(git_state(&plain).await, None);
}

#[test]
fn porcelain_v2_is_read() {
    let text = "# branch.oid (initial)\0# branch.head main\0\
                1 .M N... 100644 100644 100644 a a f.txt\0\
                2 R. N... 100644 100644 100644 a a R100 new.txt\0old.txt\0\
                u UU N... 1 2 3 4 a b c x.txt\0? u.txt\0! ignored.txt\0";
    assert_eq!(parse_status(text), (3, 1));
}

/// The output of `git rev-parse <rev>` in `dir`.
fn rev_parse(dir: &Path, rev: &str) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", rev])
        .output()
        .unwrap_or_else(|e| panic!("{e}"));
    String::from_utf8(output.stdout)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// A repository's configuration can name a command that `git status` runs
/// (`core.fsmonitor`, as the node's user, outside any sandbox): the git state runs none.
#[tokio::test]
async fn git_state_runs_no_fsmonitor_command_of_the_repository() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap_or_else(|e| panic!("{e}"));
    if !git(&repo, &["init", "-q", "-b", "work"]) {
        eprintln!("git is not installed; skipped");
        return;
    }
    assert!(git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "first"]
    ));
    // The hook runs in the top directory of the work tree.
    assert!(git(
        &repo,
        &["config", "core.fsmonitor", "echo ran > fsmonitor-ran"]
    ));
    let marker = repo.join("fsmonitor-ran");
    git(&repo, &["status", "--porcelain=v2"]);
    if !marker.exists() {
        eprintln!("this git runs no core.fsmonitor command; skipped");
        return;
    }
    std::fs::remove_file(&marker).unwrap_or_else(|e| panic!("{e}"));
    let state = git_state(&repo.join("sub"))
        .await
        .unwrap_or_else(|| panic!("no git state"));
    assert!(!marker.exists(), "git status ran the fsmonitor command");
    assert_eq!(state["branch"], "work", "{state}");
    assert_eq!(state["untracked"], 0, "{state}");
}

/// Commit and branch come from the git directory: packed refs, and a worktree, whose
/// `.git` file names its git directory and whose branches are in the main repository's.
#[tokio::test]
async fn git_state_reads_packed_refs_and_worktrees() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
    if !git(&repo, &["init", "-q", "-b", "work"]) {
        eprintln!("git is not installed; skipped");
        return;
    }
    assert!(git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "first"]
    ));
    let first = rev_parse(&repo, "HEAD");
    assert!(git(&repo, &["pack-refs", "--all"]));
    assert!(!repo.join(".git/refs/heads/work").exists());
    let state = git_state(&repo)
        .await
        .unwrap_or_else(|| panic!("no git state"));
    assert_eq!(state["commit"].as_str(), Some(first.as_str()), "{state}");
    assert_eq!(state["branch"], "work", "{state}");

    let tree = dir.path().join("wt");
    assert!(git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &tree.to_string_lossy()
        ]
    ));
    assert!(git(
        &tree,
        &["commit", "-q", "--allow-empty", "-m", "second"]
    ));
    let second = rev_parse(&tree, "HEAD");
    assert_ne!(second, first);
    let state = git_state(&tree)
        .await
        .unwrap_or_else(|| panic!("no git state"));
    assert_eq!(state["commit"].as_str(), Some(second.as_str()), "{state}");
    assert_eq!(state["branch"], "side", "{state}");
    assert_eq!(state["changed"], 0, "{state}");
}

/// Without git, or where it fails, the commit and branch are still read; the counts are
/// left out.
#[tokio::test]
async fn git_state_reads_the_git_directory_without_git() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let work = dir.path().join("work");
    let git_dir = dir.path().join("gd");
    std::fs::create_dir_all(work.join("deep")).unwrap_or_else(|e| panic!("{e}"));
    std::fs::create_dir_all(git_dir.join("refs").join("heads")).unwrap_or_else(|e| panic!("{e}"));
    let commit = "0123456789abcdef0123456789abcdef01234567";
    std::fs::write(work.join(".git"), "gitdir: ../gd\n").unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/feature/x\n")
        .unwrap_or_else(|e| panic!("{e}"));
    std::fs::create_dir_all(git_dir.join("refs").join("heads").join("feature"))
        .unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(
        git_dir.join("refs").join("heads").join("feature").join("x"),
        format!("{commit}\n"),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let state = git_state(&work.join("deep"))
        .await
        .unwrap_or_else(|| panic!("no git state"));
    assert_eq!(
        state,
        json!({ "commit": commit, "branch": "feature/x" }),
        "{state}"
    );
    // A detached HEAD, and a HEAD naming a ref outside `refs/`: no branch, no file read
    // outside the git directory.
    std::fs::write(git_dir.join("HEAD"), commit).unwrap_or_else(|e| panic!("{e}"));
    let state = git_state(&work)
        .await
        .unwrap_or_else(|| panic!("no git state"));
    assert_eq!(state, json!({ "commit": commit }), "{state}");
    std::fs::write(dir.path().join("outside"), commit).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(git_dir.join("HEAD"), "ref: refs/../../outside")
        .unwrap_or_else(|e| panic!("{e}"));
    let state = git_state(&work)
        .await
        .unwrap_or_else(|| panic!("no git state"));
    assert_eq!(state, json!({}), "{state}");
}

#[tokio::test]
async fn the_parts_hold_labels_and_digests_without_paths() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let home = dir.path().join("codex");
    std::fs::create_dir_all(home.join("skills").join("s")).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(home.join("config.toml"), "model = \"m\"\n").unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(home.join("skills").join("s").join("SKILL.md"), "skill")
        .unwrap_or_else(|e| panic!("{e}"));
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap_or_else(|e| panic!("{e}"));
    let source = Source {
        runtime: RuntimeId::Codex,
        executable: dir.path().join("bin").join("codex"),
        place: Place::owners(&work),
        inputs: vec![
            input(
                "codex-home/config.toml",
                home.join("config.toml"),
                InputFormat::Toml,
            ),
            input(
                "codex-home/AGENTS.md",
                home.join("AGENTS.md"),
                InputFormat::Plain,
            ),
            input("codex-home/skills", home.join("skills"), InputFormat::Plain),
        ],
        redactor: Redactor::default(),
        key: Some(AccountHmacKey::from_bytes([7; 32])),
    };
    let executable = source.executable.to_string_lossy().into_owned();
    let without_key = gather(Source {
        key: None,
        ..source.clone()
    })
    .await;
    let base = gather(source).await;
    assert_eq!(base["qarig"], env!("CARGO_PKG_VERSION"));
    assert_eq!(base["runtime"], "codex");
    assert_eq!(base["os"]["platform"], std::env::consts::OS);
    // The executable's path as an HMAC with the installation's key, never as a plain
    // digest, which trying user names would reverse; left out without a key.
    let hmac = AccountHmacKey::from_bytes([7; 32])
        .account_hmac(&executable)
        .unwrap_or_default();
    assert_eq!(base["cli"], json!({ "executablePathHmac": hmac }));
    assert_eq!(without_key["cli"], json!({}));
    let plain_digest = Sha256Digest::of(executable.as_bytes()).to_hex();
    let text = Value::Object(base.clone()).to_string();
    assert!(!text.contains(&plain_digest), "{text}");
    let inputs = base["inputs"].as_array().cloned().unwrap_or_default();
    assert_eq!(inputs.len(), 3);
    assert_eq!(inputs[1]["missing"], true);
    assert_eq!(inputs[2]["entries"][0]["name"], "s/SKILL.md");

    let mut report = Map::new();
    report.insert("mcpServers".into(), json!([{ "name": "mobile" }]));
    let parts = complete(&base, Some("0.180.0"), Some(&report));
    assert_eq!(parts["cli"]["version"], "0.180.0");
    assert_eq!(parts["report"]["mcpServers"][0]["name"], "mobile");
    let text = Value::Object(parts.clone()).to_string();
    let path = dir.path().to_string_lossy().into_owned();
    assert!(!text.contains(&path), "{text}");
    assert!(!text.contains(&path.replace('\\', "\\\\")), "{text}");
    let digest = qarig_protocol::node::SessionInfoEvent::fingerprint_of(&parts);
    let other = complete(&base, Some("0.181.0"), Some(&report));
    assert_ne!(
        qarig_protocol::node::SessionInfoEvent::fingerprint_of(&other),
        digest
    );
    assert_eq!(
        qarig_protocol::node::SessionInfoEvent::fingerprint_of(&complete(
            &base,
            Some("0.180.0"),
            Some(&report)
        )),
        digest
    );
}
