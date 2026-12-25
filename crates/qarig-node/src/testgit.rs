//! Real git for tests, isolated from the user's and the machine's configuration, in
//! temporary directories only.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::repos::Git;

/// Runs git with a configuration of its own.
#[derive(Debug, Clone)]
pub(crate) struct TestGit {
    env: Vec<(OsString, OsString)>,
    dir: PathBuf,
}

impl TestGit {
    /// A git whose user configuration is `gitconfig` in `dir`.
    pub fn new(dir: &Path) -> Self {
        let config = dir.join("gitconfig");
        std::fs::write(
            &config,
            "[user]\n\tname = Test\n\temail = test@example.com\n[init]\n\tdefaultBranch = main\n\
             [core]\n\tautocrlf = false\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let env = vec![
            ("GIT_CONFIG_GLOBAL".into(), config.into_os_string()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ];
        Self {
            env,
            dir: dir.to_path_buf(),
        }
    }

    /// The node's git with this configuration.
    pub fn runner(&self) -> Git {
        Git::with_env(self.env.clone())
    }

    /// Adds to the user's configuration.
    pub fn configure(&self, text: &str) {
        let path = self.dir.join("gitconfig");
        let old = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(&path, old + text).unwrap_or_else(|e| panic!("{e}"));
    }

    /// Runs git, which must succeed; returns its trimmed output.
    pub fn run(&self, cwd: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
        assert!(
            output.status.success(),
            "git {args:?} in {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Writes a file and commits it; returns the commit.
    pub fn commit(&self, repo: &Path, file: &str, text: &str) -> String {
        std::fs::write(repo.join(file), text).unwrap_or_else(|e| panic!("{e}"));
        self.run(repo, &["add", "--force", "--", file]);
        self.run(repo, &["commit", "--quiet", "-m", file]);
        self.run(repo, &["rev-parse", "HEAD"])
    }

    /// `o.git`, the remote, and `app`, the owner's clone of it: branch `main` ignoring
    /// `out/`, branch `feature/x` one commit further, which the clone has not fetched, and
    /// the tag `v1` on a commit of its own.
    pub fn repository(&self) -> TestRepo {
        let remote = self.dir.join("o.git");
        let seed = self.dir.join("seed");
        let app = self.dir.join("app");
        std::fs::create_dir_all(&seed).unwrap_or_else(|e| panic!("{e}"));
        self.run(&self.dir, &["init", "--quiet", "--bare", "o.git"]);
        self.run(&seed, &["init", "--quiet"]);
        let url = remote.to_string_lossy().into_owned();
        self.run(&seed, &["remote", "add", "origin", &url]);
        self.commit(&seed, ".gitignore", "out/\n");
        let main = self.commit(&seed, "a.txt", "a\n");
        self.run(&seed, &["push", "--quiet", "origin", "main"]);
        self.run(&self.dir, &["clone", "--quiet", &url, "app"]);
        self.run(&seed, &["switch", "--quiet", "-c", "feature/x"]);
        let feature = self.commit(&seed, "x.txt", "x\n");
        self.run(&seed, &["switch", "--quiet", "--detach", "main"]);
        let tagged = self.commit(&seed, "t.txt", "t\n");
        self.run(&seed, &["tag", "-a", "v1", "-m", "one"]);
        self.run(&seed, &["push", "--quiet", "origin", "feature/x", "v1"]);
        TestRepo {
            seed,
            app,
            main,
            feature,
            tagged,
        }
    }
}

/// What [`TestGit::repository`] made.
#[derive(Debug, Clone)]
pub(crate) struct TestRepo {
    /// Where new commits for the remote are made.
    pub seed: PathBuf,
    /// The owner's checkout.
    pub app: PathBuf,
    pub main: String,
    pub feature: String,
    pub tagged: String,
}
