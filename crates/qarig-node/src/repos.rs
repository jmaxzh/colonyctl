//! The repositories registered in `node.toml` (`[repos.<name>]`): running git, and fetching
//! the commit a job asks for (ADR 0025).
//!
//! git runs in a process tree of its own, never prompts (neither git, a credential helper
//! nor ssh), runs no hooks of the repository, and its output is capped. The registered
//! checkout belongs to the machine's owner: the node adds objects, the remote-tracking
//! branch or tag it fetched, worktrees, and refs below [`LOCAL_REFS`] to it, and changes
//! nothing else. In particular
//! it never prunes, neither remote-tracking branches nor other worktrees.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::PoisonError;
use std::time::Duration;

use qarig_platform::{AttemptMarker, ProcessIdentity, ProcessTree};
use qarig_protocol::Sha256Digest;
use qarig_protocol::config::NodeConfig;
use qarig_protocol::domain::SNAPSHOT_REF;
use qarig_protocol::ids::{LeaseEpoch, RepoName};
use qarig_protocol::node::RejectReason;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::files::Code;
use crate::policy::Rejection;

/// The most bytes kept of a git command's standard error.
const MAX_STDERR_BYTES: usize = 16 * 1024;

/// The most bytes kept of a git command's standard output unless the caller allows more.
pub(crate) const MAX_STDOUT_BYTES: usize = 1024 * 1024;

/// How long the output pipes are read after git itself exited: a process it left behind
/// (a credential cache, a shared ssh connection) may hold them open.
const PIPE_DRAIN: Duration = Duration::from_secs(2);

/// The remote jobs' branches and tags come from.
pub(crate) const REMOTE: &str = "origin";

/// Where commits are named that came along with a job and that the remote does not have, so
/// that they stay as long as the worktree they are checked out in ([`local_refs`]).
const LOCAL_REFS: &str = "refs/qarig/local";

/// Environment variables that point git at another repository than the directory it is
/// started in; the node may have inherited them.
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

/// The oldest git the node works with: the first that reads settings from
/// `GIT_CONFIG_COUNT`, which switch off hooks.
const OLDEST_GIT: (u32, u32) = (2, 31);

/// Commands that run no hooks. Before every other one the hooks defined in the
/// configuration are looked up and switched off.
const WITHOUT_HOOKS: [&str; 10] = [
    "--version",
    "check-ref-format",
    "config",
    "for-each-ref",
    "ls-files",
    "ls-remote",
    "rev-list",
    "rev-parse",
    "show-ref",
    "symbolic-ref",
];

/// Settings every git command runs with, whatever the user's and the repository's
/// configuration say.
const SETTINGS: [&str; 7] = [
    // No hooks: a checkout would run the repository's `post-checkout`. Those defined in the
    // configuration are switched off one by one (`Git::hook_names`).
    "core.hooksPath=/dev/null",
    // A program the configuration names, and a daemon.
    "core.fsmonitor=false",
    "submodule.recurse=false",
    "fetch.recurseSubmodules=false",
    // No background maintenance that outlives the command.
    "gc.auto=0",
    "maintenance.auto=false",
    "credential.interactive=false",
];

/// Why a git command gave no result.
#[derive(Debug, thiserror::Error)]
pub(crate) enum GitError {
    /// git could not be started.
    #[error("cannot run git: {0}")]
    Spawn(String),
    /// Waiting for it failed.
    #[error("git: {0}")]
    Wait(String),
    /// It took too long and was ended.
    #[error("git did not finish within {} s", .0.as_secs())]
    Timeout(Duration),
    /// It failed; its (masked) explanation.
    #[error("{0}")]
    Failed(String),
    /// It printed more than the caller reads.
    #[error("git printed more than {0} bytes")]
    TooLong(usize),
}

/// A git command to run.
pub(crate) struct GitCommand<'a> {
    dir: &'a Path,
    args: Vec<OsString>,
    settings: Vec<String>,
    env: Vec<(OsString, OsString)>,
    limit: usize,
    timeout: Option<Duration>,
    marker: Option<&'a AttemptMarker>,
    on_spawn: Option<&'a (dyn Fn(ProcessIdentity) + Send + Sync)>,
}

impl<'a> GitCommand<'a> {
    /// `git <args>` in `dir`.
    pub fn new<S: AsRef<OsStr>>(dir: &'a Path, args: impl IntoIterator<Item = S>) -> Self {
        Self {
            dir,
            args: args
                .into_iter()
                .map(|a| a.as_ref().to_os_string())
                .collect(),
            settings: Vec::new(),
            env: Vec::new(),
            limit: MAX_STDOUT_BYTES,
            timeout: None,
            marker: None,
            on_spawn: None,
        }
    }

    /// Another argument.
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    /// Another setting (`-c <key>=<value>`).
    pub fn setting(mut self, setting: impl Into<String>) -> Self {
        self.settings.push(setting.into());
        self
    }

    /// Another environment variable.
    pub fn env(mut self, name: &str, value: impl AsRef<OsStr>) -> Self {
        self.env.push((name.into(), value.as_ref().to_os_string()));
        self
    }

    /// Reads up to `limit` bytes of output.
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Ends the command when it takes longer.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Runs it for an attempt: its processes carry the attempt's marker, and `on_spawn`
    /// records the process before anything waits for it.
    pub fn for_attempt(mut self, owner: &'a GitOwner<'a>) -> Self {
        self.marker = Some(owner.marker);
        self.on_spawn = Some(owner.on_spawn);
        self
    }
}

/// The attempt git works for while its worktree is created.
pub(crate) struct GitOwner<'a> {
    /// The attempt's marker.
    pub marker: &'a AttemptMarker,
    /// Records the process of every git command.
    pub on_spawn: &'a (dyn Fn(ProcessIdentity) + Send + Sync),
}

/// What a git command that ran to its end left.
#[derive(Debug)]
pub(crate) struct GitOutput {
    /// Whether it exited with 0.
    pub success: bool,
    /// Its standard output.
    pub stdout: String,
    /// Its standard error, without credentials in URLs, cut to [`MAX_STDERR_BYTES`].
    pub stderr: String,
}

/// Runs git.
#[derive(Debug, Clone, Default)]
pub(crate) struct Git {
    /// Environment variables for every command, for tests that isolate git from the user's
    /// configuration.
    env: Vec<(OsString, OsString)>,
}

impl Git {
    /// A git with extra environment variables.
    #[cfg(test)]
    pub fn with_env(env: Vec<(OsString, OsString)>) -> Self {
        Self { env }
    }

    /// A variable as git gets it: from the extra environment, else the node's own.
    fn var(&self, name: &str) -> Option<OsString> {
        self.env
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var_os(name))
            .filter(|value| !value.is_empty())
    }

    /// Runs a command to its end, whatever its exit code. Dropping the future ends git and
    /// everything it started.
    pub async fn output(&self, command: GitCommand<'_>) -> Result<GitOutput, GitError> {
        let quiet = command
            .args
            .first()
            .is_some_and(|name| WITHOUT_HOOKS.iter().any(|known| name == known));
        let hooks = if quiet {
            Vec::new()
        } else {
            self.hook_names(command.dir).await?
        };
        self.start(command, &hooks).await
    }

    /// The names of the hooks the configuration defines for `dir`
    /// (`hook.<name>.command`), which `core.hooksPath` does not stop.
    async fn hook_names(&self, dir: &Path) -> Result<Vec<String>, GitError> {
        let list = GitCommand::new(
            dir,
            ["config", "-z", "--name-only", "--get-regexp", r"^hook\."],
        );
        let output = self.start(list, &[]).await?;
        if !output.success && !output.stderr.is_empty() {
            return Err(GitError::Failed(output.stderr));
        }
        hook_names(&output.stdout)
    }

    /// The version of git, if it is one the node works with.
    pub async fn version(&self, dir: &Path) -> Result<String, GitError> {
        let text = self.run(GitCommand::new(dir, ["--version"])).await?;
        let text = text.trim();
        let version = text.strip_prefix("git version ").unwrap_or(text);
        if parse_version(version).is_some_and(|found| found >= OLDEST_GIT) {
            return Ok(version.to_owned());
        }
        Err(GitError::Failed(format!(
            "git {version} is too old: {}.{} or later is needed",
            OLDEST_GIT.0, OLDEST_GIT.1
        )))
    }

    async fn start(
        &self,
        command: GitCommand<'_>,
        hooks: &[String],
    ) -> Result<GitOutput, GitError> {
        let mut cmd = Command::new("git");
        for setting in SETTINGS
            .iter()
            .copied()
            .chain(command.settings.iter().map(String::as_str))
        {
            cmd.arg("-c").arg(setting);
        }
        cmd.arg("-C").arg(command.dir).args(&command.args);
        for name in REPOSITORY_VARS {
            cmd.env_remove(name);
        }
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)))
            // Never a question on a terminal or in a window; a login that needs one fails.
            // An empty GIT_ASKPASS also switches off `core.askPass` and SSH_ASKPASS.
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GCM_INTERACTIVE", "never")
            // Messages the node reads.
            .env("LC_ALL", "C")
            .env("LANGUAGE", "")
            .envs(command.env.iter().map(|(k, v)| (k, v)))
            .envs(self.without_hooks(hooks))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // git looks for a repository in the parents of the directory it starts in, unless
        // the parent is named here: a directory that is no repository is then an error, not
        // a reason to work on whatever repository lies above it.
        if let Some(parent) = command.dir.parent() {
            cmd.env("GIT_CEILING_DIRECTORIES", parent);
        }
        if let Some(marker) = command.marker {
            marker.apply(&mut cmd);
        }
        let mut tree = ProcessTree::spawn(cmd).map_err(|e| GitError::Spawn(e.to_string()))?;
        if let Some(marker) = command.marker {
            tree = tree.with_marker(marker.clone());
        }
        if let Some(on_spawn) = command.on_spawn {
            on_spawn(tree.identity());
        }
        let stdout = tokio::spawn(read_capped(tree.take_stdout(), command.limit));
        let stderr = tokio::spawn(read_capped(tree.take_stderr(), MAX_STDERR_BYTES));
        let wait = async {
            let mut pause = Duration::from_millis(2);
            loop {
                match tree.root_try_wait() {
                    Ok(Some(status)) => return Ok(status.success()),
                    Ok(None) => {}
                    Err(e) => return Err(GitError::Wait(e.to_string())),
                }
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(Duration::from_millis(50));
            }
        };
        let success = match command.timeout {
            Some(limit) => tokio::time::timeout(limit, wait)
                .await
                .map_err(|_| GitError::Timeout(limit))??,
            None => wait.await?,
        };
        let (out, err) = (finish(stdout).await, finish(stderr).await);
        let Some((out, cut)) = out else {
            return Err(GitError::Wait("its output could not be read".to_owned()));
        };
        if cut {
            return Err(GitError::TooLong(command.limit));
        }
        let (err, _) = err.unwrap_or_default();
        Ok(GitOutput {
            success,
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr: mask_url_credentials(String::from_utf8_lossy(&err).trim()),
        })
    }

    /// The environment that switches `hooks` off. Through variables, not `-c`, because a
    /// name may contain `=`; after settings the node itself got this way.
    fn without_hooks(&self, hooks: &[String]) -> Vec<(String, String)> {
        if hooks.is_empty() {
            return Vec::new();
        }
        let given: usize = self
            .var("GIT_CONFIG_COUNT")
            .and_then(|count| count.to_string_lossy().trim().parse().ok())
            .unwrap_or(0);
        let mut env = vec![(
            "GIT_CONFIG_COUNT".to_owned(),
            (given + hooks.len()).to_string(),
        )];
        for (index, name) in (given..).zip(hooks) {
            env.push((
                format!("GIT_CONFIG_KEY_{index}"),
                format!("hook.{name}.enabled"),
            ));
            env.push((format!("GIT_CONFIG_VALUE_{index}"), "false".to_owned()));
        }
        env
    }

    /// Runs a command that must succeed; returns its standard output.
    pub async fn run(&self, command: GitCommand<'_>) -> Result<String, GitError> {
        let output = self.output(command).await?;
        if output.success {
            return Ok(output.stdout);
        }
        Err(GitError::Failed(if output.stderr.is_empty() {
            "git failed without an explanation".to_owned()
        } else {
            output.stderr
        }))
    }

    /// The ssh command git uses for `repo`, told never to ask anything. It keeps the one
    /// the environment or the configuration names (`GIT_SSH_COMMAND`, `core.sshCommand`,
    /// `GIT_SSH`), which may carry a key or a port.
    async fn ssh_command(&self, repo: &Path) -> String {
        let configured = match self.var("GIT_SSH_COMMAND") {
            Some(command) => Some(command.to_string_lossy().into_owned()),
            None => self
                .run(GitCommand::new(
                    repo,
                    ["config", "--get", "core.sshCommand"],
                ))
                .await
                .ok()
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty()),
        };
        let command = configured.or_else(|| {
            self.var("GIT_SSH")
                .map(|program| format!("\"{}\"", program.to_string_lossy()))
        });
        quiet_ssh(command.as_deref().unwrap_or("ssh"))
    }
}

/// The names in `git config -z --name-only --get-regexp ^hook\.`: what lies between `hook.`
/// and the last dot. A name that is not UTF-8 could not be switched off, so it is an error.
fn hook_names(list: &str) -> Result<Vec<String>, GitError> {
    if list.contains(char::REPLACEMENT_CHARACTER) {
        return Err(GitError::Failed(
            "the configuration defines a hook whose name is not UTF-8, which cannot be switched off"
                .to_owned(),
        ));
    }
    let names: std::collections::BTreeSet<&str> = list
        .split('\0')
        .filter_map(|key| key.strip_prefix("hook."))
        .filter_map(|key| key.rsplit_once('.').map(|(name, _)| name))
        .collect();
    Ok(names.into_iter().map(str::to_owned).collect())
}

/// The first two numbers of a version such as `2.56.0.windows.3`.
fn parse_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split(['.', ' ']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Whether jobs can use registered repositories with the git on this machine: its version,
/// or what is wrong.
pub async fn check_git() -> Result<String, String> {
    let dir = std::env::temp_dir();
    Git::default()
        .version(&dir)
        .await
        .map_err(|e| e.to_string())
}

/// `command` with the option that keeps it from asking for a password or a host key.
fn quiet_ssh(command: &str) -> String {
    // PuTTY's plink knows no `-o`.
    if command.to_ascii_lowercase().contains("plink") {
        format!("{command} -batch")
    } else {
        format!("{command} -o BatchMode=yes")
    }
}

type Capped = tokio::task::JoinHandle<(Vec<u8>, bool)>;

/// Reads a pipe to its end and keeps at most `limit` bytes; the flag says whether there
/// were more.
async fn read_capped(pipe: Option<impl AsyncRead + Unpin>, limit: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut cut = false;
    let Some(mut pipe) = pipe else {
        return (kept, cut);
    };
    let mut buffer = vec![0u8; 64 * 1024];
    while let Ok(read) = pipe.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        let room = limit.saturating_sub(kept.len()).min(read);
        kept.extend_from_slice(&buffer[..room]);
        cut |= room < read;
    }
    (kept, cut)
}

async fn finish(mut reader: Capped) -> Option<(Vec<u8>, bool)> {
    match tokio::time::timeout(PIPE_DRAIN, &mut reader).await {
        Ok(result) => result.ok(),
        Err(_) => {
            reader.abort();
            None
        }
    }
}

/// `text` without the user name and password of URLs (`https://user:token@host/`).
fn mask_url_credentials(text: &str) -> String {
    let mut masked = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        masked.push_str(before);
        let authority = after
            .find(|c: char| c == '/' || c == '\'' || c == '"' || c.is_whitespace())
            .unwrap_or(after.len());
        rest = match after[..authority].rfind('@') {
            Some(end) => {
                masked.push_str("***");
                &after[end..]
            }
            None => after,
        };
    }
    masked.push_str(rest);
    masked
}

fn lasting(detail: impl Into<String>) -> Rejection {
    Rejection::new(RejectReason::WorkspaceUnavailable, detail)
}

/// A failure that may be gone at the next try: the network, a login, time.
pub(crate) fn temporary(detail: impl Into<String>) -> Rejection {
    Rejection::new(RejectReason::RepoUnavailable, detail)
}

/// The rejection for a command that did not reach the remote or could not write its
/// result.
fn unavailable(name: &RepoName, what: &str, error: &GitError) -> Rejection {
    let detail = format!("repository `{name}`: {what}: {error}");
    match error {
        GitError::Spawn(_) => lasting(detail),
        _ => temporary(detail),
    }
}

/// The checkout registered as `name`; it must exist.
pub(crate) fn registered(config: &NodeConfig, name: &RepoName) -> Result<PathBuf, Rejection> {
    let Some(repo) = config.repos.get(name) else {
        return Err(lasting(format!(
            "repository `{name}` is not registered on this node (`[repos.{name}]` in node.toml)"
        )));
    };
    if !repo.path.is_dir() {
        return Err(lasting(format!(
            "repository `{name}`: `{}` is not an existing directory",
            repo.path.display()
        )));
    }
    Ok(repo.path.clone())
}

/// Whether `text` can be a commit id: 7 to 64 hexadecimal digits.
fn looks_like_commit(text: &str) -> bool {
    (7..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A full object id (SHA-1 or SHA-256), as git prints it.
pub(crate) fn object_id(text: &str) -> Option<String> {
    let text = text.trim();
    (matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| text.to_ascii_lowercase())
}

/// What `git ls-remote --symref` said about the remote.
#[derive(Debug, Default, PartialEq, Eq)]
struct RemoteRefs {
    /// The branch `HEAD` names, without `refs/heads/`.
    default_branch: Option<String>,
    /// The object id and full name of every ref listed.
    refs: Vec<(String, String)>,
}

fn parse_ls_remote(text: &str) -> RemoteRefs {
    let mut found = RemoteRefs::default();
    for line in text.lines() {
        let Some((value, name)) = line.split_once('\t') else {
            continue;
        };
        match value.strip_prefix("ref: ") {
            Some(target) if name == "HEAD" => {
                found.default_branch = target.strip_prefix("refs/heads/").map(str::to_owned);
            }
            Some(_) => {}
            None => found.refs.push((value.to_owned(), name.to_owned())),
        }
    }
    found
}

/// Fetches what `git_ref` names (`None`: the remote's default branch) into the registered
/// checkout `repo` and returns the commit. A branch of the remote comes first, then a tag,
/// then a commit id.
///
/// The remote is asked which refs it has, instead of guessing from git's messages, and
/// only the one that is needed is fetched: so a branch that was deleted there is an error
/// and never a stale local copy, and a wrong name (`workspace_unavailable`) is told from a
/// remote that does not answer (`repo_unavailable`).
pub(crate) async fn fetch(
    git: &Git,
    name: &RepoName,
    repo: &Path,
    git_ref: Option<&str>,
    owner: &GitOwner<'_>,
) -> Result<String, Rejection> {
    git.version(repo)
        .await
        .map_err(|e| lasting(format!("repository `{name}`: {e}")))?;
    match git
        .output(GitCommand::new(
            repo,
            ["config", "--get", "remote.origin.url"],
        ))
        .await
    {
        Ok(output) if output.success => {}
        Ok(output) if output.stderr.is_empty() => {
            // Also when the directory is no repository, which `rev-parse` explains.
            git.run(GitCommand::new(repo, ["rev-parse", "--git-dir"]))
                .await
                .map_err(|e| lasting(format!("repository `{name}`: {e}")))?;
            return Err(lasting(format!(
                "repository `{name}` has no remote `{REMOTE}`"
            )));
        }
        Ok(output) => return Err(lasting(format!("repository `{name}`: {}", output.stderr))),
        Err(e) => return Err(unavailable(name, "cannot read its configuration", &e)),
    }
    if let Some(wanted) = git_ref {
        let valid = git
            .output(GitCommand::new(
                repo,
                [
                    "check-ref-format".to_owned(),
                    format!("refs/heads/{wanted}"),
                ],
            ))
            .await
            .map_err(|e| unavailable(name, "cannot check the ref", &e))?;
        if !valid.success {
            return Err(lasting(format!(
                "repository `{name}`: `{wanted}` is not a branch, tag or commit id"
            )));
        }
        // A full commit id means the same wherever it comes from.
        if let Some(id) = object_id(wanted)
            && let Some(commit) = commit_of(git, repo, &id).await
        {
            return Ok(commit);
        }
    }
    let ssh = git.ssh_command(repo).await;
    let remote = |args: Vec<String>| {
        GitCommand::new(repo, args)
            .env("GIT_SSH_COMMAND", &ssh)
            .for_attempt(owner)
    };
    let ls_remote: Vec<String> = ["ls-remote", "--symref", "--end-of-options", REMOTE, "HEAD"]
        .into_iter()
        .map(str::to_owned)
        .chain(
            git_ref
                .into_iter()
                .flat_map(|r| [format!("refs/heads/{r}"), format!("refs/tags/{r}")]),
        )
        .collect();
    let listed = git
        .run(remote(ls_remote))
        .await
        .map_err(|e| unavailable(name, "cannot reach its remote", &e))?;
    let listed = parse_ls_remote(&listed);
    let id_of = |full: &str| {
        listed
            .refs
            .iter()
            .find(|(_, name)| name == full)
            .and_then(|(id, _)| object_id(id))
    };
    let fetch_ref = |spec: String| {
        let args: Vec<String> = [
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-prune",
            "--no-recurse-submodules",
            // Only the refspec given here: the owner's (`remote.origin.fetch`) may write into
            // their own branches.
            "--refmap=",
            "--end-of-options",
            REMOTE,
        ]
        .into_iter()
        .map(str::to_owned)
        .chain([spec])
        .collect();
        remote(args)
    };
    let branch = match git_ref {
        Some(wanted) => id_of(&format!("refs/heads/{wanted}")).map(|_| wanted.to_owned()),
        None => {
            let default = match listed.default_branch {
                Some(branch) => Some(branch),
                // A server that does not say what HEAD names: what the clone noted.
                None => git
                    .run(GitCommand::new(
                        repo,
                        ["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
                    ))
                    .await
                    .ok()
                    .and_then(|text| text.trim().strip_prefix("origin/").map(str::to_owned)),
            };
            Some(default.ok_or_else(|| {
                lasting(format!(
                    "repository `{name}`: its remote names no default branch; give a ref"
                ))
            })?)
        }
    };
    if let Some(branch) = branch {
        git.run(fetch_ref(format!(
            "+refs/heads/{branch}:refs/remotes/{REMOTE}/{branch}"
        )))
        .await
        .map_err(|e| unavailable(name, &format!("cannot fetch branch `{branch}`"), &e))?;
        return commit_of(git, repo, &format!("refs/remotes/{REMOTE}/{branch}"))
            .await
            .ok_or_else(|| {
                lasting(format!(
                    "repository `{name}`: branch `{branch}` has no commit"
                ))
            });
    }
    let wanted = git_ref.unwrap_or_default();
    let tag = format!("refs/tags/{wanted}");
    if let Some(id) = id_of(&tag) {
        // The remote's tag, not a local one of the same name; a missing one is added, an
        // existing one never moved.
        let local = git
            .output(GitCommand::new(
                repo,
                ["show-ref", "--verify", "--quiet", &tag],
            ))
            .await
            .map_err(|e| unavailable(name, "cannot read its tags", &e))?;
        let spec = if local.success {
            tag.clone()
        } else {
            format!("{tag}:{tag}")
        };
        git.run(fetch_ref(spec))
            .await
            .map_err(|e| unavailable(name, &format!("cannot fetch tag `{wanted}`"), &e))?;
        // By the id the remote named, not by FETCH_HEAD, which the owner's own `git fetch`
        // may have replaced.
        return commit_of(git, repo, &id).await.ok_or_else(|| {
            lasting(format!(
                "repository `{name}`: tag `{wanted}` names no commit"
            ))
        });
    }
    if looks_like_commit(wanted) {
        if let Some(commit) = commit_of(git, repo, wanted).await {
            return Ok(commit);
        }
        // Every branch.
        git.run(fetch_ref(format!("+refs/heads/*:refs/remotes/{REMOTE}/*")))
            .await
            .map_err(|e| unavailable(name, "cannot fetch", &e))?;
        if let Some(commit) = commit_of(git, repo, wanted).await {
            return Ok(commit);
        }
        // Servers may give out a commit no branch has (a merge request's, for example).
        if object_id(wanted).is_some()
            && git.run(fetch_ref(wanted.to_owned())).await.is_ok()
            && let Some(commit) = commit_of(git, repo, wanted).await
        {
            return Ok(commit);
        }
    }
    let hint = if wanted.starts_with("origin/") || wanted.starts_with("refs/") {
        " (name a branch as the remote does, without `origin/` or `refs/heads/`)"
    } else if object_id(wanted).is_some() {
        " (any more; if it came from your checkout, run `git fetch --prune` there and dispatch again)"
    } else {
        ""
    };
    Err(lasting(format!(
        "repository `{name}`: its remote has no branch or tag `{wanted}`, and it is no commit \
         there{hint}"
    )))
}

/// The prefix of the refs that keep the local code checked out in the worktree at `path`, made
/// for the attempt with lease epoch `epoch`. The path tells apart the worktrees of several
/// nodes that share a repository.
pub(crate) fn local_refs(path: &Path, epoch: LeaseEpoch) -> String {
    let place = Sha256Digest::of(path.to_string_lossy().as_bytes()).to_hex();
    format!("{LOCAL_REFS}/{}-{}", &place[..16], epoch.get())
}

/// Fetches the code that came along with a job from its bundle into the registered checkout
/// `repo` and returns the commit, which a ref below `refs` ([`local_refs`]) keeps. What the
/// bundle builds on comes from the remote.
pub(crate) async fn fetch_local(
    git: &Git,
    name: &RepoName,
    repo: &Path,
    code: &Code,
    refs: &str,
    attempt: LeaseEpoch,
    owner: &GitOwner<'_>,
) -> Result<String, Rejection> {
    let spec = &code.spec;
    let refs = format!("{refs}/{}", attempt.get());
    let failed = |e: &GitError| unavailable(name, "cannot take over the code sent along", e);
    git.version(repo)
        .await
        .map_err(|e| lasting(format!("repository `{name}`: {e}")))?;
    for (index, id) in spec.requires.iter().enumerate() {
        let Some(id) = object_id(id) else {
            return Err(lasting(format!(
                "repository `{name}`: `{}` is not a commit id",
                id.escape_debug()
            )));
        };
        let commit = fetch(git, name, repo, Some(&id), owner)
            .await
            .map_err(|e| {
                if e.reason != RejectReason::WorkspaceUnavailable {
                    return e;
                }
                lasting(format!(
                    "the code sent along builds on commit {id}, which its remote does not have (any more): run `git \
                     fetch --prune` where you dispatch and dispatch again. {}",
                    e.detail
                ))
            })?;
        // Older versions of git take a bundle only when refs lead to what it builds on.
        let update = GitCommand::new(repo, ["update-ref"])
            .arg(format!("{refs}/base-{index}"))
            .arg(commit);
        git.run(update).await.map_err(|e| failed(&e))?;
    }
    let kept = format!("{refs}/code");
    let fetch = GitCommand::new(
        repo,
        [
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-prune",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--refmap=",
            "--end-of-options",
        ],
    )
    .arg(&code.path)
    .arg(format!("+{SNAPSHOT_REF}:{kept}"))
    .setting("protocol.file.allow=always")
    .for_attempt(owner);
    git.run(fetch).await.map_err(|e| match &e {
        // The bundle is here and what it builds on too: trying again does not help, unless
        // another git was at work or the disk was full.
        GitError::Failed(why) if ![".lock", "No space"].iter().any(|s| why.contains(s)) => lasting(
            format!("repository `{name}`: cannot take over the code sent along: {why}"),
        ),
        _ => failed(&e),
    })?;
    let commit = commit_of(git, repo, &kept).await;
    if commit.is_none() || commit != object_id(&spec.commit) {
        return Err(Rejection::new(
            RejectReason::InvalidRequest,
            format!(
                "the bundle sent along does not hold commit {}",
                spec.commit.escape_debug()
            ),
        ));
    }
    Ok(spec.commit.to_ascii_lowercase())
}

/// Deletes the refs below `refs` ([`local_refs`]).
pub(crate) async fn forget_local(git: &Git, repo: &Path, refs: &str) -> Result<(), GitError> {
    let list = GitCommand::new(repo, ["for-each-ref", "--format=%(refname)"]).arg(refs);
    let list = match git.run(list).await {
        Ok(list) => list,
        // Something else is there now, which has no refs of the node.
        Err(GitError::Failed(why)) if why.contains("not a git repository") => return Ok(()),
        Err(e) => return Err(e),
    };
    for name in list.lines() {
        git.run(GitCommand::new(repo, ["update-ref", "-d"]).arg(name))
            .await?;
    }
    Ok(())
}

/// The full id of the commit `name` leads to in `repo`, if it is there.
async fn commit_of(git: &Git, repo: &Path, name: &str) -> Option<String> {
    let text = git
        .run(GitCommand::new(
            repo,
            [
                "rev-parse".to_owned(),
                "--verify".to_owned(),
                "--quiet".to_owned(),
                "--end-of-options".to_owned(),
                format!("{name}^{{commit}}"),
            ],
        ))
        .await
        .ok()?;
    object_id(&text)
}

/// Locks by path: one per repository for fetching and creating worktrees, one per worktree
/// and per job directory for using and removing it.
#[derive(Debug, Default)]
pub(crate) struct PathLocks {
    locks: std::sync::Mutex<
        std::collections::HashMap<PathBuf, std::sync::Arc<tokio::sync::Mutex<()>>>,
    >,
}

impl PathLocks {
    /// Waits for the lock of `path` (compared as given: use one spelling per path).
    pub async fn lock(&self, path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
            // Locks nobody holds or waits for are dropped.
            locks.retain(|_, lock| std::sync::Arc::strong_count(lock) > 1);
            std::sync::Arc::clone(locks.entry(path.to_path_buf()).or_default())
        };
        lock.lock_owned().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_in_urls_are_masked() {
        for (text, masked) in [
            (
                "fatal: unable to access 'https://me:tok-1@git.example.com/a.git/': x",
                "fatal: unable to access 'https://***@git.example.com/a.git/': x",
            ),
            (
                "https://tok@h and ssh://git@h:22/x",
                "https://***@h and ssh://***@h:22/x",
            ),
            ("https://h/a@b", "https://h/a@b"),
            ("no url", "no url"),
        ] {
            assert_eq!(mask_url_credentials(text), masked);
        }
    }

    #[test]
    fn hooks_are_named_as_the_configuration_names_them() {
        let list = "hook.own.command\0hook.own.event\0hook.a.b=c d.event\0hook.jobs\0";
        assert_eq!(
            hook_names(list).ok(),
            Some(vec!["a.b=c d".into(), "own".into()])
        );
        assert_eq!(hook_names("").ok(), Some(vec![]));
        assert!(hook_names("hook.\u{fffd}.event\0").is_err());
        let git = Git::with_env(vec![("GIT_CONFIG_COUNT".into(), "2".into())]);
        assert_eq!(
            git.without_hooks(&["own".to_owned()]),
            [
                ("GIT_CONFIG_COUNT".to_owned(), "3".to_owned()),
                ("GIT_CONFIG_KEY_2".to_owned(), "hook.own.enabled".to_owned()),
                ("GIT_CONFIG_VALUE_2".to_owned(), "false".to_owned()),
            ]
        );
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("2.56.0.windows.3"), Some((2, 56)));
        assert_eq!(parse_version("2.39.5 (Apple Git-154)"), Some((2, 39)));
        assert_eq!(parse_version("nonsense"), None);
        assert!((2, 9) < OLDEST_GIT);
    }

    #[test]
    fn ssh_never_asks() {
        assert_eq!(quiet_ssh("ssh"), "ssh -o BatchMode=yes");
        assert_eq!(quiet_ssh("ssh -i key"), "ssh -i key -o BatchMode=yes");
        assert_eq!(
            quiet_ssh("\"C:/PuTTY/plink.exe\""),
            "\"C:/PuTTY/plink.exe\" -batch"
        );
    }

    #[test]
    fn the_default_branch_is_read_from_the_remote() {
        let id = "a".repeat(40);
        let refs = parse_ls_remote(&format!(
            "ref: refs/heads/trunk\tHEAD\n{id}\tHEAD\n{id}\trefs/heads/x\n{id}\trefs/tags/x^{{}}\n"
        ));
        assert_eq!(refs.default_branch.as_deref(), Some("trunk"));
        let names: Vec<&str> = refs.refs.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!(names, ["HEAD", "refs/heads/x", "refs/tags/x^{}"]);
        assert_eq!(parse_ls_remote(""), RemoteRefs::default());
    }

    #[test]
    fn commit_ids() {
        assert!(looks_like_commit("c0ffee1"));
        assert!(!looks_like_commit("c0ffee"));
        assert!(!looks_like_commit("feature"));
        assert_eq!(object_id(&"A".repeat(40)), Some("a".repeat(40)));
        assert_eq!(object_id("c0ffee1"), None);
    }
}
