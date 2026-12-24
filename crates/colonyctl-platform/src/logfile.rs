//! Log files of programs that run in the background: one file a day (UTC),
//! `<name>-<yyyy-mm-dd>.log`, of which the latest [`KEPT_FILES`] are kept.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use time::macros::format_description;
use time::{Date, OffsetDateTime};

/// How many daily files are kept per name.
pub const KEPT_FILES: usize = 7;

/// A writer that appends to today's file and starts a new one when the day changes. The
/// directory is created, readable only by the user, with the first write.
#[derive(Debug)]
pub struct DailyLog {
    dir: PathBuf,
    name: String,
    today: fn() -> Date,
    open: Option<(Date, File)>,
}

impl DailyLog {
    /// A log named `name` in `dir`. Nothing is created yet.
    pub fn new(dir: impl Into<PathBuf>, name: &str) -> Self {
        Self {
            dir: dir.into(),
            name: name.to_owned(),
            today: || OffsetDateTime::now_utc().date(),
            open: None,
        }
    }

    fn file(&mut self) -> io::Result<&mut File> {
        let today = (self.today)();
        if self.open.as_ref().is_none_or(|(day, _)| *day != today) {
            if !self.dir.is_dir() {
                crate::create_private_dir(&self.dir).map_err(io::Error::other)?;
            }
            let path = self.dir.join(format!("{}-{today}.log", self.name));
            let file = OpenOptions::new().create(true).append(true).open(path)?;
            self.open = Some((today, file));
            self.remove_old();
        }
        self.open
            .as_mut()
            .map(|(_, file)| file)
            .ok_or_else(|| io::Error::other("no log file"))
    }

    /// Removes all but the latest files of this log. Best effort.
    fn remove_old(&self) {
        let mut files = daily_files(&self.dir, &self.name);
        files.sort();
        for path in files.iter().rev().skip(KEPT_FILES) {
            let _ = fs::remove_file(path);
        }
    }
}

impl Write for DailyLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file()?.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.open {
            Some((_, file)) => file.flush(),
            None => Ok(()),
        }
    }
}

/// The files of the log `name` in `dir`. Their names sort by day.
fn daily_files(dir: &Path, name: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|file| file.strip_prefix(name)?.strip_prefix('-'))
                .and_then(|rest| rest.strip_suffix(".log"))
                .is_some_and(|day| {
                    Date::parse(day, format_description!("[year]-[month]-[day]")).is_ok()
                })
        })
        .map(|entry| entry.path())
        .collect()
}

/// The current time as `2026-12-24T09:41:07Z`, for log lines written without `tracing`.
pub fn utc_now() -> String {
    OffsetDateTime::now_utc()
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second]Z"
        ))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    thread_local! {
        static DAY: Cell<i32> = const { Cell::new(0) };
    }

    fn day() -> Date {
        let first = Date::from_calendar_date(2026, time::Month::December, 28)
            .unwrap_or_else(|e| panic!("{e}"));
        first + time::Duration::days(i64::from(DAY.get()))
    }

    #[test]
    fn one_file_a_day_and_seven_kept() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let logs = dir.path().join("logs");
        let mut log = DailyLog::new(&logs, "node");
        log.today = day;
        assert!(!logs.exists());
        for n in 0..10 {
            DAY.set(n);
            log.write_all(b"one\n").unwrap_or_else(|e| panic!("{e}"));
            log.write_all(b"two\n").unwrap_or_else(|e| panic!("{e}"));
            // Files of others are left alone.
            if n == 0 {
                for other in ["node-old.log", "hub-2020-01-01.log"] {
                    fs::write(logs.join(other), "").unwrap_or_else(|e| panic!("{e}"));
                }
            }
        }
        let mut names: Vec<String> = fs::read_dir(&logs)
            .unwrap_or_else(|e| panic!("{e}"))
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "hub-2020-01-01.log",
                "node-2026-12-31.log",
                "node-2027-01-01.log",
                "node-2027-01-02.log",
                "node-2027-01-03.log",
                "node-2027-01-04.log",
                "node-2027-01-05.log",
                "node-2027-01-06.log",
                "node-old.log",
            ]
        );
        // A program that starts again on the same day goes on in the same file.
        let mut again = DailyLog::new(&logs, "node");
        again.today = day;
        again
            .write_all(b"three\n")
            .unwrap_or_else(|e| panic!("{e}"));
        let text = fs::read_to_string(logs.join("node-2027-01-06.log")).unwrap_or_default();
        assert_eq!(text, "one\ntwo\nthree\n");
        assert_eq!(utc_now().len(), 20);
    }
}
