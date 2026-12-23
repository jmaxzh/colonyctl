//! Reading an agent's output line by line, within a length limit.

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// The longest line accepted from an agent. Longer lines end the session: the agent's
/// output cannot be followed any more.
pub(crate) const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;

/// Reads one line without its `\n`, at most [`MAX_LINE_BYTES`]. `None` at the end of
/// the stream; a final line without `\n` is returned.
pub(crate) async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let (chunk, found) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (&available[..i], Some(i + 1)),
            None => (available, None),
        };
        if line.len() + chunk.len() > MAX_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the agent wrote a line longer than the limit",
            ));
        }
        line.extend_from_slice(chunk);
        let consumed = found.unwrap_or(available.len());
        reader.consume(consumed);
        if found.is_some() {
            return Ok(Some(line));
        }
    }
}
