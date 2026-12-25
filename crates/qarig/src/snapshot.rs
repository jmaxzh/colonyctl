//! The code of a working directory as it is now, for a job on another machine: `--local`
//! (ADR 0029). A commit is made of the uncommitted changes and packed, with the commits that
//! are not pushed, into a git bundle that builds on what the remote has.
//!
//! Nothing in the repository changes: the commit, its objects and its ref go into a repository
//! in a temporary directory that borrows the objects of the real one, and a copy of the index
//! is updated instead of the index. Ignored files stay out. The same content on the same commit
//! always gives the same commit, so that results of several machines are of one version.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use qarig_protocol::domain::{
    LocalChanges, MAX_CHANGED_FILES, MAX_JOB_FILE_BYTES, MAX_REQUIRED_COMMITS, SNAPSHOT_REF,
};

use crate::failure::Failure;

/// The remote nodes fetch from.
const REMOTE: &str = "origin";

/// Who made the commit of the uncommitted changes: always the same, like its message, so that
/// the same content gives the same commit.
const AUTHOR: &str = "qarig";
const AUTHOR_EMAIL: &str = "qarig@localhost";
const MESSAGE: &str = "Changes that were not committed";

/// Environment variables that point git at another repository than the directory given.
const REPOSITORY_VARS: [&str; 9] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
];

/// Settings that keep git from starting anything or writing into the repository.
const SETTINGS: [&str; 13] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.untrackedCache=false",
    "core.splitIndex=false",
    // Otherwise git passes over changed files outside the sparse checkout.
    "core.sparseCheckout=false",
    // Every sign that a file changed counts.
    "core.checkStat=default",
    "core.trustctime=true",
    "core.longpaths=true",
    "core.safecrlf=false",
    "i18n.commitEncoding=UTF-8",
    "gc.auto=0",
    "maintenance.auto=false",
    "advice.addEmbeddedRepo=false",
];

/// The code of a working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The commit to check out.
    pub commit: String,
    /// The bundle that holds it, unless the remote has the commit.
    pub bundle: Option<PathBuf>,
    /// The commits the bundle builds on.
    pub requires: Vec<String>,
    /// What is not pushed or not committed.
    pub changes: LocalChanges,
}

fn invalid(message: impl Into<String>) -> Failure {
    Failure::invalid(Some("local"), message)
}

/// Runs git for one snapshot.
struct Git<'a> {
    /// Where the repository is.
    dir: &'a Path,
    /// The index and the object directory to use instead of the repository's.
    instead: Option<(&'a Path, &'a Path)>,
}

impl Git<'_> {
    /// The standard output of a command that must succeed; the error is what git said.
    fn output<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        env: &[(&str, &str)],
        input: Option<&[u8]>,
    ) -> Result<Vec<u8>, String> {
        self.outputs(args, env, input).map(|(output, _)| output)
    }

    /// Like [`Git::output`], with what git said although it succeeded.
    fn outputs<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        env: &[(&str, &str)],
        input: Option<&[u8]>,
    ) -> Result<(Vec<u8>, String), String> {
        let mut command = Command::new("git");
        for setting in SETTINGS {
            command.args(["-c", setting]);
        }
        command.arg("-C").arg(self.dir).args(args);
        for name in REPOSITORY_VARS {
            command.env_remove(name);
        }
        if let Some((index, objects)) = self.instead {
            command.env("GIT_INDEX_FILE", index);
            command.env("GIT_OBJECT_DIRECTORY", objects);
        }
        command
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("LC_ALL", "C")
            .env("LANGUAGE", "")
            .envs(env.iter().copied())
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot run git: {e}"))?;
        // Written while the output is read: git answers before it has read everything.
        let output = std::thread::scope(|scope| {
            if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
                scope.spawn(move || {
                    let _ = stdin.write_all(input);
                });
            }
            child.wait_with_output()
        })
        .map_err(|e| format!("git: {e}"))?;
        let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if output.status.success() {
            return Ok((output.stdout, said));
        }
        Err(said)
    }

    /// Runs a command that must succeed; returns its output without the line end.
    fn run<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<String, Failure> {
        let output = self.output(args, &[], None).map_err(|e| self.failed(&e))?;
        Ok(String::from_utf8_lossy(&output).trim_end().to_owned())
    }

    fn failed(&self, error: &str) -> Failure {
        invalid(format!("the code of {}: {error}", self.dir.display()))
    }
}

/// The non-empty parts of output that ends each with NUL.
fn parts(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output.split(|b| *b == 0).filter(|part| !part.is_empty())
}

/// Takes the code of the repository `dir` lies in as it is now. `temp`, an empty directory,
/// gets the bundle.
pub fn take(dir: &Path, temp: &Path) -> Result<Snapshot, Failure> {
    let io = |what: &Path| {
        let what = what.to_path_buf();
        move |e: std::io::Error| Failure::internal(format!("{}: {e}", what.display()))
    };
    let top = Git { dir, instead: None }
        .output(&["rev-parse", "--show-toplevel"], &[], None)
        .map_err(|e| {
            invalid(format!(
                "{} is not in the working directory of a git repository: {e}",
                dir.display()
            ))
        })?;
    let top = PathBuf::from(String::from_utf8_lossy(&top).trim_end());
    let real = Git {
        dir: &top,
        instead: None,
    };
    let base = real
        .output(&["rev-parse", "--verify", "HEAD^{commit}"], &[], None)
        .map_err(|_| invalid(format!("{} has no commit yet", top.display())))?;
    let base = String::from_utf8_lossy(&base).trim().to_owned();
    let path_of = |name: &str| -> Result<PathBuf, Failure> {
        Ok(top.join(real.run(&["rev-parse", "--git-path", name])?))
    };

    // A repository of our own that borrows the objects of the real one.
    let own = temp.join("repository.git");
    let format = real.run(&["rev-parse", "--show-object-format"])?;
    Git {
        dir: temp,
        instead: None,
    }
    .run(&[
        "init".as_ref(),
        "--quiet".as_ref(),
        "--bare".as_ref(),
        "--template=".as_ref(),
        format!("--object-format={format}").as_ref(),
        own.as_os_str(),
    ])?;
    let objects = own.join("objects");
    let borrowed = path_of("objects")?;
    let borrowed = std::fs::canonicalize(&borrowed).map_err(io(&borrowed))?;
    let borrowed = qarig_platform::paths::plain(&borrowed);
    let borrowed = borrowed
        .to_str()
        .ok_or_else(|| invalid("the path of the repository is not UTF-8"))?;
    let info = objects.join("info");
    std::fs::create_dir_all(&info).map_err(io(&info))?;
    std::fs::write(info.join("alternates"), format!("{borrowed}\n")).map_err(io(&info))?;
    let shallow = path_of("shallow")?;
    if shallow.is_file() {
        std::fs::copy(&shallow, own.join("shallow")).map_err(io(&shallow))?;
    }

    let index = temp.join("index");
    copy_index(&path_of("index")?, &index)?;
    let working = Git {
        dir: &top,
        instead: Some((&index, &objects)),
    };
    if !index.exists() {
        working.run(&["read-tree", "HEAD"])?;
    }
    let commit = commit_of_everything(&working, &top, &base)?;

    let own = Git {
        dir: &own,
        instead: None,
    };
    let pushed = real.run(&[
        "for-each-ref",
        "--format=^%(objectname)",
        &format!("refs/remotes/{REMOTE}"),
    ])?;
    let unpushed = |start: &str, args: &[&str]| -> Result<String, Failure> {
        let mut all = vec!["rev-list", "--stdin"];
        all.extend(args);
        let input = format!("{start}\n{pushed}\n");
        let output = own
            .output(&all, &[], Some(input.as_bytes()))
            .map_err(|e| real.failed(&e))?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    };
    let unpushed_commits = unpushed(&base, &["--count"])?.trim().parse().unwrap_or(0);
    let (changed_files, changed_count) = changed(&own, &base, &commit)?;
    let branch = real.run(&["symbolic-ref", "--quiet", "--short", "HEAD"]);
    let changes = LocalChanges {
        base,
        branch: branch.ok().filter(|name| name.len() <= 255),
        unpushed_commits,
        changed_files,
        changed_count,
    };
    if unpushed(&commit, &["--max-count=1"])?.trim().is_empty() {
        return Ok(Snapshot {
            commit,
            bundle: None,
            requires: Vec::new(),
            changes,
        });
    }
    let listed = unpushed(&commit, &["--boundary"])?;
    // The history of a shallow clone ends there: another repository cannot take the commit.
    let cut = std::fs::read_to_string(&shallow).unwrap_or_default();
    let cut: HashSet<&str> = cut.lines().map(str::trim).collect();
    if listed.lines().any(|line| cut.contains(line)) {
        return Err(invalid(format!(
            "{} is a shallow clone, and commits that are not pushed start where its history ends: run \
             `git fetch --unshallow` there",
            top.display()
        )));
    }
    // The commits at the edge of what the remote has: what the bundle builds on.
    let requires: Vec<String> = listed
        .lines()
        .filter_map(|line| line.strip_prefix('-'))
        .map(str::to_owned)
        .collect();
    if requires.len() > MAX_REQUIRED_COMMITS {
        return Err(invalid(format!(
            "the commits that are not pushed start from {} commits of `{REMOTE}`, more than \
             {MAX_REQUIRED_COMMITS}: push the branch and use its name",
            requires.len()
        )));
    }
    own.run(&["update-ref", SNAPSHOT_REF, &commit])?;
    let bundle = temp.join("code.bundle");
    let args: [&OsStr; 5] = [
        "bundle".as_ref(),
        "create".as_ref(),
        "--quiet".as_ref(),
        bundle.as_os_str(),
        "--stdin".as_ref(),
    ];
    own.output(
        &args,
        &[],
        Some(format!("{SNAPSHOT_REF}\n{pushed}\n").as_bytes()),
    )
    .map_err(|e| real.failed(&e))?;
    let size = std::fs::metadata(&bundle).map_err(io(&bundle))?.len();
    if size > MAX_JOB_FILE_BYTES {
        return Err(invalid(format!(
            "what is not pushed packs to {size} bytes, more than the {MAX_JOB_FILE_BYTES} that \
             can go along with a job"
        )));
    }
    Ok(Snapshot {
        commit,
        bundle: Some(bundle),
        requires,
        changes,
    })
}

/// Copies the index with its time: git judges by it which files may have changed right after
/// it was written, and compares their contents.
fn copy_index(from: &Path, to: &Path) -> Result<(), Failure> {
    let copied = (|| {
        let modified = match std::fs::metadata(from) {
            Ok(meta) => meta.modified()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        std::fs::copy(from, to)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(to)?
            .set_modified(modified)
    })();
    copied.map_err(|e: std::io::Error| Failure::internal(format!("{}: {e}", from.display())))
}

/// The commit of everything in the working directory that is not ignored: `base` itself when
/// nothing is changed. Refuses what would not arrive as it is here.
fn commit_of_everything(git: &Git<'_>, top: &Path, base: &str) -> Result<String, Failure> {
    let list = |args: &[&str]| git.output(args, &[], None).map_err(|e| git.failed(&e));
    if !list(&["ls-files", "--unmerged", "-z"])?.is_empty() {
        return Err(invalid(format!(
            "{} has conflicts that are not resolved",
            top.display()
        )));
    }
    refuse_lfs(
        git,
        &list(&[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])?,
    )?;
    // Files git was told not to look at are taken as they are, too. One with an `S` that is not
    // there was left out by a sparse checkout.
    let mut hidden = Vec::new();
    for entry in parts(&list(&["ls-files", "-v", "-z"])?) {
        let (Some(tag), Some(name)) = (entry.first(), entry.get(2..)) else {
            continue;
        };
        let there = || {
            let name = String::from_utf8_lossy(name);
            top.join(name.as_ref()).symlink_metadata().is_ok()
        };
        let told = tag.is_ascii_lowercase() || *tag == b'S';
        if told && (!tag.eq_ignore_ascii_case(&b's') || there()) {
            hidden.extend_from_slice(name);
            hidden.push(0);
        }
    }
    if !hidden.is_empty() {
        for flag in ["--no-assume-unchanged", "--no-skip-worktree"] {
            git.output(&["update-index", flag, "-z", "--stdin"], &[], Some(&hidden))
                .map_err(|e| git.failed(&e))?;
        }
    }
    let (_, said) = git
        .outputs(&["add", "--all", "--", "."], &[], None)
        .map_err(|e| git.failed(&e))?;
    // git goes on without a directory it cannot read.
    if let Some(warning) = said
        .lines()
        .find(|line| line.contains("could not open directory"))
    {
        return Err(git.failed(warning));
    }
    let staged = list(&["ls-files", "--stage", "-z"])?;
    let mut names = Vec::new();
    for entry in parts(&staged) {
        let tab = entry.iter().position(|b| *b == b'\t').unwrap_or(0);
        let name = String::from_utf8_lossy(entry.get(tab + 1..).unwrap_or_default());
        if entry.starts_with(b"160000 ") {
            return Err(invalid(format!(
                "`{name}` in {} is a repository of its own (a submodule, perhaps), which does not go \
                 along: push the code and use a ref, or let git ignore it",
                top.display()
            )));
        }
        names.push(name.into_owned());
    }
    let ignores_case = git.run(&["config", "--type=bool", "--get", "core.ignorecase"]);
    if ignores_case.is_ok_and(|value| value == "true")
        && let Some((known, here)) = renamed_by_case(top, &names)
    {
        return Err(invalid(format!(
            "git knows `{known}`, which is `{here}` in {}: other machines tell the two apart. Rename it \
             with `git mv`",
            top.display()
        )));
    }
    let tree = git.run(&["write-tree"])?;
    if tree == git.run(&["rev-parse", "--verify", &format!("{base}^{{tree}}")])? {
        return Ok(base.to_owned());
    }
    let date = git.run(&["log", "-1", "--no-show-signature", "--format=%ct", base])?;
    let date = format!("@{date} +0000");
    let who = [
        ("GIT_AUTHOR_NAME", AUTHOR),
        ("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL),
        ("GIT_AUTHOR_DATE", date.as_str()),
        ("GIT_COMMITTER_NAME", AUTHOR),
        ("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL),
        ("GIT_COMMITTER_DATE", date.as_str()),
    ];
    let commit = git
        .output(
            &["commit-tree", &tree, "-p", base, "-m", MESSAGE],
            &who,
            None,
        )
        .map_err(|e| git.failed(&e))?;
    Ok(String::from_utf8_lossy(&commit).trim().to_owned())
}

/// Refuses files kept with Git LFS, before anything runs its filter, which would write into the
/// repository. Other filters run as for a commit: what is tested is what a push would give.
fn refuse_lfs(git: &Git<'_>, names: &[u8]) -> Result<(), Failure> {
    let filters = git
        .output(&["check-attr", "-z", "--stdin", "filter"], &[], Some(names))
        .map_err(|e| git.failed(&e))?;
    // Name, attribute, value.
    let filters: Vec<&[u8]> = filters.split(|b| *b == 0).collect();
    let (facts, _) = filters.as_chunks::<3>();
    match facts.iter().find(|[_, _, value]| *value == b"lfs") {
        Some([name, ..]) => Err(invalid(format!(
            "`{}` is kept with Git LFS, whose files do not go along: push the code and use a ref",
            String::from_utf8_lossy(name)
        ))),
        None => Ok(()),
    }
}

/// A file or directory whose name differs only in case from the one git knows, which git does
/// not notice where the file system ignores case: git's name and the one here.
fn renamed_by_case(top: &Path, names: &[String]) -> Option<(String, String)> {
    let mut listed: HashMap<&str, HashSet<String>> = HashMap::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for name in names {
        let ends = name.match_indices('/').map(|(at, _)| at);
        for end in ends.chain([name.len()]) {
            let path = &name[..end];
            if !seen.insert(path) {
                continue;
            }
            let (parent, last) = path.rsplit_once('/').unwrap_or(("", path));
            let here = listed.entry(parent).or_insert_with(|| {
                std::fs::read_dir(top.join(parent))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            });
            if here.contains(last) {
                continue;
            }
            let wanted = last.to_lowercase();
            if let Some(other) = here.iter().find(|name| name.to_lowercase() == wanted) {
                return Some((path.to_owned(), other.clone()));
            }
        }
    }
    None
}

/// The files that differ between two commits: the first ones, and how many there are.
fn changed(git: &Git<'_>, base: &str, commit: &str) -> Result<(Vec<String>, u32), Failure> {
    if base == commit {
        return Ok((Vec::new(), 0));
    }
    let list = [
        "diff-tree",
        "-r",
        "-z",
        "--name-only",
        "--no-renames",
        base,
        commit,
    ];
    let list = git.output(&list, &[], None).map_err(|e| git.failed(&e))?;
    let names: Vec<String> = parts(&list)
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    let count = u32::try_from(names.len()).unwrap_or(u32::MAX);
    Ok((names.into_iter().take(MAX_CHANGED_FILES).collect(), count))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct Repo {
        dir: tempfile::TempDir,
        work: PathBuf,
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
            .args([
                "-c",
                "init.defaultBranch=main",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap_or_else(|e| panic!("{e}"));
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {args:?}: {error}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    impl Repo {
        /// `work`, a clone of `o.git` with one pushed commit.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
            git(dir.path(), &["init", "-q", "--bare", "o.git"]);
            git(dir.path(), &["clone", "-q", "o.git", "work"]);
            let repo = Self {
                work: dir.path().join("work"),
                dir,
            };
            git(&repo.work, &["config", "core.autocrlf", "false"]);
            repo.write(".gitignore", "out/\n");
            repo.write("a.txt", "a\n");
            repo.write("b.txt", "b\n");
            repo.commit("first");
            git(&repo.work, &["push", "-q", "origin", "HEAD:main"]);
            git(&repo.work, &["fetch", "-q"]);
            repo
        }

        fn write(&self, name: &str, text: &str) {
            let path = self.work.join(name);
            std::fs::create_dir_all(path.parent().unwrap_or(&self.work))
                .unwrap_or_else(|e| panic!("{e}"));
            std::fs::write(path, text).unwrap_or_else(|e| panic!("{e}"));
        }

        fn commit(&self, message: &str) -> String {
            git(&self.work, &["add", "-A"]);
            git(&self.work, &["commit", "-q", "-m", message]);
            git(&self.work, &["rev-parse", "HEAD"])
        }

        fn take(&self) -> Result<(Snapshot, tempfile::TempDir), String> {
            let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
            let taken = take(&self.work, temp.path());
            taken
                .map(|snapshot| (snapshot, temp))
                .map_err(|failure| failure.error.message)
        }

        /// The content of every file of the working directory and of `.git`.
        fn everything(&self) -> BTreeMap<PathBuf, Vec<u8>> {
            let mut found = BTreeMap::new();
            let mut pending = vec![self.work.clone()];
            while let Some(dir) = pending.pop() {
                for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        pending.push(path);
                    } else {
                        let content = std::fs::read(&path).unwrap_or_default();
                        found.insert(path, content);
                    }
                }
            }
            found
        }

        /// What a machine that knows only the remote gets of a bundle.
        fn arrives(&self, snapshot: &Snapshot) -> PathBuf {
            let other = self.dir.path().join("other");
            git(self.dir.path(), &["clone", "-q", "o.git", "other"]);
            let bundle = snapshot.bundle.clone().unwrap_or_default();
            let bundle = bundle.to_string_lossy().into_owned();
            git(&other, &["fetch", "-q", &bundle, SNAPSHOT_REF]);
            git(&other, &["checkout", "-q", "--detach", &snapshot.commit]);
            other
        }
    }

    /// Commits that are not pushed, and staged, unstaged, deleted, new and hidden changes
    /// arrive; ignored files do not, and nothing changes here.
    #[test]
    fn everything_but_ignored_files_arrives_and_nothing_changes() -> TestResult {
        let repo = Repo::new();
        repo.write("c.txt", "c\n");
        let base = repo.commit("not pushed");
        repo.write("a.txt", "staged\n");
        git(&repo.work, &["add", "a.txt"]);
        repo.write("c.txt", "unstaged\n");
        std::fs::remove_file(repo.work.join("b.txt"))?;
        repo.write("neu/ä ö.txt", "new\n");
        repo.write("out/big.bin", "ignored");
        let before = repo.everything();
        let (first, _temp) = repo.take()?;
        let (second, _temp2) = repo.take()?;
        assert_eq!(repo.everything(), before);
        assert_eq!(first.commit, second.commit);
        assert_eq!(first.changes.base, base);
        assert_eq!(first.changes.unpushed_commits, 1);
        assert_eq!(first.changes.changed_count, 4);
        assert_eq!(
            first.changes.changed_files,
            ["a.txt", "b.txt", "c.txt", "neu/ä ö.txt"]
        );
        let there = repo.arrives(&first);
        let read = |name: &str| std::fs::read_to_string(there.join(name)).ok();
        assert_eq!(read("a.txt").as_deref(), Some("staged\n"));
        assert_eq!(read("b.txt"), None);
        assert_eq!(read("c.txt").as_deref(), Some("unstaged\n"));
        assert_eq!(read("neu/ä ö.txt").as_deref(), Some("new\n"));
        assert!(!there.join("out").exists());
        Ok(())
    }

    #[test]
    fn a_pushed_commit_needs_no_bundle() -> TestResult {
        let repo = Repo::new();
        let (snapshot, _temp) = repo.take()?;
        assert_eq!(snapshot.commit, git(&repo.work, &["rev-parse", "HEAD"]));
        assert_eq!((snapshot.bundle, snapshot.changes.changed_count), (None, 0));
        Ok(())
    }

    /// Without uncommitted changes the commit itself is tested, not one made of it.
    #[test]
    fn a_commit_that_is_not_pushed_stays_the_same() -> TestResult {
        let repo = Repo::new();
        repo.write("c.txt", "c\n");
        let commit = repo.commit("not pushed");
        let (snapshot, _temp) = repo.take()?;
        assert_eq!(snapshot.commit, commit);
        assert_eq!(snapshot.requires.len(), 1);
        assert!(repo.arrives(&snapshot).join("c.txt").exists());
        Ok(())
    }

    /// Changes git was told not to show are part of what is here.
    #[test]
    fn hidden_changes_arrive() -> TestResult {
        let repo = Repo::new();
        git(&repo.work, &["update-index", "--assume-unchanged", "a.txt"]);
        git(&repo.work, &["update-index", "--skip-worktree", "b.txt"]);
        repo.write("a.txt", "hidden\n");
        repo.write("b.txt", "hidden too\n");
        let (snapshot, _temp) = repo.take()?;
        assert_eq!(snapshot.changes.changed_files, ["a.txt", "b.txt"]);
        Ok(())
    }

    /// A linked worktree keeps its index elsewhere than the objects.
    #[test]
    fn a_linked_worktree_is_taken_as_it_is() -> TestResult {
        let repo = Repo::new();
        git(
            &repo.work,
            &["worktree", "add", "-q", "--detach", "../linked"],
        );
        let linked = repo.dir.path().join("linked");
        std::fs::write(linked.join("a.txt"), "linked\n")?;
        std::fs::create_dir(linked.join("sub"))?;
        let temp = tempfile::tempdir()?;
        let snapshot = take(&linked.join("sub"), temp.path()).map_err(|f| f.error.message)?;
        assert_eq!(snapshot.changes.changed_files, ["a.txt"]);
        assert_eq!(snapshot.changes.branch, None);
        Ok(())
    }

    /// A sparse checkout leaves files out, which stay as they are; changed ones outside it go
    /// along.
    #[test]
    fn a_sparse_checkout_loses_nothing() -> TestResult {
        for more in [&["--no-sparse-index"][..], &["--sparse-index"]] {
            let repo = Repo::new();
            for name in ["in/x.txt", "out2/y.txt", "out2/z.txt"] {
                repo.write(name, "1\n");
            }
            repo.commit("directories");
            let mut set = vec!["sparse-checkout", "set", "--cone"];
            set.extend(more);
            set.push("in");
            git(&repo.work, &set);
            assert!(!repo.work.join("out2").exists());
            repo.write("out2/y.txt", "changed\n");
            repo.write("out2/new.txt", "new\n");
            let before = repo.everything();
            let (snapshot, _temp) = repo.take()?;
            assert_eq!(repo.everything(), before);
            let changed = ["out2/new.txt", "out2/y.txt"];
            assert_eq!(snapshot.changes.changed_files, changed, "{more:?}");
        }
        Ok(())
    }

    /// The history of a shallow clone may end in a commit the remote's branch left behind.
    #[test]
    fn a_history_that_was_cut_off_is_refused() -> TestResult {
        let repo = Repo::new();
        repo.write("a.txt", "2\n");
        repo.commit("second");
        git(&repo.work, &["push", "-q", "origin", "HEAD:main"]);
        let url = repo.dir.path().join("o.git");
        let url = format!("file://{}", url.to_string_lossy().replace('\\', "/"));
        let clone = ["clone", "-q", "--depth", "1", "-b", "main", &url, "shallow"];
        git(repo.dir.path(), &clone);
        let shallow = repo.dir.path().join("shallow");
        std::fs::write(shallow.join("a.txt"), "mine\n")?;
        let taken = |temp: &Path| take(&shallow, temp).map_err(|f| f.error.message);
        assert!(taken(tempfile::tempdir()?.path())?.bundle.is_some());
        repo.write("a.txt", "3\n");
        repo.commit("third");
        git(&repo.work, &["push", "-q", "origin", "HEAD:main"]);
        git(&shallow, &["fetch", "-q", "--depth", "1"]);
        let error = taken(tempfile::tempdir()?.path()).err().unwrap_or_default();
        assert!(error.contains("--unshallow"), "{error}");
        Ok(())
    }

    #[test]
    fn a_name_that_differs_in_case_only_is_found() -> TestResult {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("Docs"))?;
        std::fs::write(dir.path().join("Docs").join("a.txt"), "x")?;
        std::fs::write(dir.path().join("B.txt"), "x")?;
        let found = |name: &str| renamed_by_case(dir.path(), &[name.to_owned()]);
        assert_eq!(found("Docs/a.txt"), None);
        assert_eq!(found("Docs/gone.txt"), None);
        assert_eq!(found("b.txt"), Some(("b.txt".into(), "B.txt".into())));
        assert_eq!(found("docs/a.txt"), Some(("docs".into(), "Docs".into())));
        Ok(())
    }

    #[test]
    fn what_would_not_arrive_is_refused() -> TestResult {
        let message = |repo: &Repo| match repo.take() {
            Ok((snapshot, _)) => panic!("{snapshot:?}"),
            Err(message) => message,
        };
        let repo = Repo::new();
        repo.write(".gitattributes", "*.bin filter=lfs\n");
        repo.write("x.bin", "x");
        let filter = "echo ran > .git/ran; cat";
        git(&repo.work, &["config", "filter.lfs.clean", filter]);
        assert!(message(&repo).contains("Git LFS"));
        assert!(!repo.work.join(".git").join("ran").exists());

        let repo = Repo::new();
        git(&repo.work, &["init", "-q", "inner"]);
        std::fs::write(repo.work.join("inner").join("x"), "x")?;
        git(&repo.work.join("inner"), &["add", "x"]);
        git(&repo.work.join("inner"), &["commit", "-q", "-m", "x"]);
        assert!(message(&repo).contains("`inner"), "{}", message(&repo));

        let dir = tempfile::tempdir()?;
        let temp = tempfile::tempdir()?;
        let failure = take(dir.path(), temp.path()).err();
        assert!(failure.is_some_and(|f| f.error.message.contains("not in the working directory")));
        Ok(())
    }
}
