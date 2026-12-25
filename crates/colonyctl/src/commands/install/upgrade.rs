//! Replacing the installed programs so that program and database can be put back together
//! (ADR 0025).
//!
//! `upgrade.json` in the data directory describes an upgrade that is not decided yet. It is
//! written before anything is changed. The new program removes it when it is ready
//! ([`commit`]): from then on its database is the one that counts, and nothing may put the old
//! one back. As long as the file is there, [`Upgrade::undo`] restores what it describes, also
//! after the installing command itself was interrupted, and it can be repeated.
//!
//! Programs are never overwritten: Windows refuses that while they run, and macOS kills a
//! program whose file changes. The old file is renamed, the new one moved in. What an upgrade
//! leaves behind ([`clean`]) goes at the first start after it was decided.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use colonyctl_node::inspect::fold_write_ahead_log;
use colonyctl_platform::service::BIN_DIR_NAME;
use colonyctl_platform::{create_private_dir, write_private_file};
use colonyctl_protocol::Timestamp;
use serde::{Deserialize, Serialize};

use crate::home::Home;

const FILE_NAME: &str = "upgrade.json";

/// A program to install: where it is now and its name in `bin/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFile {
    /// The file.
    pub from: PathBuf,
    /// Its name once installed.
    pub name: String,
}

/// An upgrade that is not decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Upgrade {
    /// Tells its files from those of other upgrades.
    id: String,
    /// The programs it replaces.
    programs: Vec<Replaced>,
    /// The databases that existed, relative to the data directory.
    databases: Vec<PathBuf>,
    /// Whether every database is backed up. Only then may the new program have run.
    backed_up: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Replaced {
    name: String,
    /// Whether there was one.
    existed: bool,
}

impl Upgrade {
    /// Copies the new programs next to the old ones. Changes nothing that is in use.
    pub fn stage(home: &Home, new: &[NewFile]) -> anyhow::Result<Self> {
        let bin = home.dir.join(BIN_DIR_NAME);
        create_private_dir(&bin)?;
        remove_matching(&bin, |name| name.contains(".new-"));
        let upgrade = Self {
            id: format!("{:x}", Timestamp::now().unix_millis()),
            programs: new
                .iter()
                .map(|file| Replaced {
                    name: file.name.clone(),
                    existed: bin.join(&file.name).exists(),
                })
                .collect(),
            databases: Vec::new(),
            backed_up: false,
        };
        for file in new {
            let to = bin.join(upgrade.named(&file.name, "new"));
            if let Err(e) = copy(&file.from, &to).and_then(|()| make_executable(&to)) {
                upgrade.discard(home);
                return Err(e).with_context(|| {
                    format!("cannot copy {} to {}", file.from.display(), to.display())
                });
            }
        }
        Ok(upgrade)
    }

    /// Removes the staged programs of an upgrade that is not applied.
    pub fn discard(&self, home: &Home) {
        let bin = home.dir.join(BIN_DIR_NAME);
        for program in &self.programs {
            let _ = fs::remove_file(bin.join(self.named(&program.name, "new")));
        }
    }

    /// Whether it replaces an installed program.
    pub fn replaces(&self) -> bool {
        self.programs.iter().any(|program| program.existed)
    }

    /// Whether it came as far as to replace programs, so that the new one may have run.
    pub fn applied(&self) -> bool {
        self.backed_up
    }

    /// Backs up `databases` (relative to the data directory), each as one file with what is
    /// still in its write-ahead log, and moves the new programs in. No program may use the directory.
    /// After an error, call [`Upgrade::undo`].
    pub fn apply(&mut self, home: &Home, databases: &[PathBuf]) -> anyhow::Result<()> {
        self.databases = databases
            .iter()
            .filter(|database| home.dir.join(database).exists())
            .cloned()
            .collect();
        self.write(home)?;
        let backup = self.backup_dir(home);
        create_private_dir(&backup)?;
        for database in &self.databases {
            back_up(&home.dir.join(database), &backup)
                .with_context(|| format!("cannot back up {}", database.display()))?;
        }
        self.backed_up = true;
        self.write(home)?;
        let bin = home.dir.join(BIN_DIR_NAME);
        for program in &self.programs {
            let current = bin.join(&program.name);
            if program.existed {
                rename(&current, &bin.join(self.named(&program.name, "old")))?;
            }
            rename(&bin.join(self.named(&program.name, "new")), &current)?;
        }
        Ok(())
    }

    /// The upgrade that is not decided in `home`, if there is one.
    pub fn read(home: &Home) -> anyhow::Result<Option<Self>> {
        let path = home.dir.join(FILE_NAME);
        let Some(text) = crate::home::read_optional(&path)? else {
            return Ok(None);
        };
        serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("cannot read {}", path.display()))
    }

    /// Puts the old programs and databases back, however far the upgrade came. No program may
    /// use the directory. It only renames and removes files, so it works on a full disk, which
    /// may be why the new program failed. Each step is seen to be done by what it leaves, so
    /// after an interruption anywhere the next call goes on.
    pub fn undo(&self, home: &Home) -> anyhow::Result<()> {
        // The databases first: the new program can open an old database, the old program
        // cannot open a migrated one.
        if self.backed_up {
            let backup = self.backup_dir(home);
            for database in &self.databases {
                restore(&home.dir.join(database), &backup)
                    .with_context(|| format!("cannot restore {}", database.display()))?;
            }
        }
        let bin = home.dir.join(BIN_DIR_NAME);
        for program in &self.programs {
            let current = bin.join(&program.name);
            let old = bin.join(self.named(&program.name, "old"));
            // Without the old file it was not replaced yet, or is back already; a program that
            // is new here stays: nothing starts it.
            if old.exists() {
                if current.exists() {
                    rename(&current, &bin.join(self.named(&program.name, "old-failed")))?;
                }
                rename(&old, &current)?;
            }
        }
        self.discard(home);
        commit(home)?;
        clean(home);
        Ok(())
    }

    fn write(&self, home: &Home) -> anyhow::Result<()> {
        let text = serde_json::to_vec_pretty(self)?;
        Ok(write_private_file(&home.dir.join(FILE_NAME), &text)?)
    }

    fn named(&self, program: &str, kind: &str) -> String {
        format!("{program}.{kind}-{}", self.id)
    }

    fn backup_dir(&self, home: &Home) -> PathBuf {
        home.dir.join(format!("upgrade-{}", self.id))
    }
}

/// Whether an upgrade is waiting for the new program to be ready.
pub fn undecided(home: &Home) -> bool {
    home.dir.join(FILE_NAME).exists()
}

/// Decides the upgrade: what is installed now stays. The program does this when it is ready.
pub fn commit(home: &Home) -> anyhow::Result<()> {
    let path = home.dir.join(FILE_NAME);
    match fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Removes what earlier upgrades left behind. Files still in use stay for the next time. Not
/// to be called while an upgrade is undecided.
pub fn clean(home: &Home) {
    remove_matching(&home.dir.join(BIN_DIR_NAME), |name| name.contains(".old-"));
    remove_matching(&home.dir, |name| name.starts_with("upgrade-"));
}

fn remove_matching(dir: &Path, matches: impl Fn(&str) -> bool) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(&matches) {
            continue;
        }
        let path = entry.path();
        let removed = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if let Err(e) = removed {
            tracing::debug!("{} stays for now: {e}", path.display());
        }
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

/// Copies a database that no program uses into the directory `backup`, as one file: putting it
/// back is one step then. (A program that was killed leaves a write-ahead log.)
fn back_up(database: &Path, backup: &Path) -> anyhow::Result<()> {
    let saved = backup.join(database.file_name().unwrap_or_default());
    copy(database, &saved)?;
    let log = with_suffix(database, "-wal");
    if log.exists() {
        copy(&log, &with_suffix(&saved, "-wal"))?;
        fold_write_ahead_log(&saved)?;
    }
    Ok(())
}

/// Moves a database back from the directory `backup`. If it is not there, it is back already.
fn restore(database: &Path, backup: &Path) -> anyhow::Result<()> {
    let saved = backup.join(database.file_name().unwrap_or_default());
    if !saved.exists() {
        return Ok(());
    }
    // The new program's log first: read together with it, the old database would be damaged.
    for suffix in ["-wal", "-shm"] {
        let file = with_suffix(database, suffix);
        match fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("cannot remove {}", file.display()));
            }
            _ => {}
        }
    }
    rename(&saved, database)
}

/// Copies a file and waits until it is on the disk.
fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut source = fs::File::open(from)?;
    let mut target = fs::File::create(to)?;
    std::io::copy(&mut source, &mut target)?;
    target.sync_all()
}

/// Renames a file, trying for a moment: on Windows a virus scanner may have a new file open.
fn rename(from: &Path, to: &Path) -> anyhow::Result<()> {
    let mut tries = 20;
    loop {
        match fs::rename(from, to) {
            Err(e) if tries > 0 && e.kind() != std::io::ErrorKind::NotFound => {
                tries -= 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            result => {
                return result.with_context(|| {
                    format!("cannot rename {} to {}", from.display(), to.display())
                });
            }
        }
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps, reason = "it can fail elsewhere")]
fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}
