//! What an agent writes to stderr: archived line by line, with the last lines kept for error
//! messages.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, BufReader};
use tokio::task::JoinHandle;

use crate::archive::{Direction, RawArchive};
use crate::lines::read_line;

/// How many lines are kept.
const TAIL_LINES: usize = 20;

/// How long [`Stderr::last_lines`] waits for stderr to end. A process the agent started may
/// keep it open after the agent exited.
const END_WAIT: Duration = Duration::from_secs(2);

/// An agent's stderr, read by a task of its own until it ends.
#[derive(Debug)]
pub(crate) struct Stderr {
    tail: Arc<Mutex<VecDeque<String>>>,
    reader: Option<JoinHandle<()>>,
}

impl Stderr {
    /// Starts reading. Needs a Tokio runtime.
    pub(crate) fn read<R>(stderr: R, archive: RawArchive) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
    {
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let kept = Arc::clone(&tail);
        let reader = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            while let Ok(Some(line)) = read_line(&mut reader).await {
                let _ = archive.append(Direction::Stderr, &line);
                let text = String::from_utf8_lossy(&line).trim_end().to_owned();
                if text.is_empty() {
                    continue;
                }
                let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
                if kept.len() == TAIL_LINES {
                    kept.pop_front();
                }
                kept.push_back(text);
            }
        });
        Self {
            tail,
            reader: Some(reader),
        }
    }

    /// The last lines, joined by newlines, for a message about an agent that exited. Waits
    /// up to [`END_WAIT`] until everything is read: stdout and the exit status say that the
    /// agent is gone, not that its last words arrived.
    pub(crate) async fn last_lines(&mut self) -> String {
        if let Some(reader) = &mut self.reader
            && tokio::time::timeout(END_WAIT, reader).await.is_ok()
        {
            self.reader = None;
        }
        let tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        tail.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

#[cfg(test)]
mod tests {
    use colonyctl_protocol::domain::RuntimeId;
    use colonyctl_protocol::ids::{AttemptNo, JobId, LeaseEpoch};
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::archive::RawHeader;
    use crate::redact::Redactor;

    fn archive(dir: &tempfile::TempDir) -> RawArchive {
        let header = RawHeader::new(
            JobId::new(1),
            AttemptNo::FIRST,
            LeaseEpoch::new(1),
            RuntimeId::Codex,
        );
        RawArchive::create(&dir.path().join("raw.ndjson"), &header, Redactor::default())
            .unwrap_or_else(|e| panic!("{e}"))
    }

    #[tokio::test(start_paused = true)]
    async fn lines_that_arrive_after_the_agent_exited_are_waited_for() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let (mut agent, stderr) = tokio::io::duplex(1024);
        let mut stderr = Stderr::read(stderr, archive(&dir));
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = agent.write_all(b"warning: something\n\ncrashing").await;
        });
        assert_eq!(stderr.last_lines().await, "warning: something\ncrashing");
        assert_eq!(stderr.last_lines().await, "warning: something\ncrashing");
    }

    #[tokio::test(start_paused = true)]
    async fn an_stderr_that_stays_open_is_not_waited_for_long() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let (mut agent, stderr) = tokio::io::duplex(1024);
        let mut stderr = Stderr::read(stderr, archive(&dir));
        agent
            .write_all(b"crashing\n")
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let started = tokio::time::Instant::now();
        assert_eq!(stderr.last_lines().await, "crashing");
        assert!(started.elapsed() < END_WAIT * 2);
        drop(agent);
    }
}
