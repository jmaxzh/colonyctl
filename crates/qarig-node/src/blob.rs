//! The client side of the hub's blob endpoint (`docs/protocol.md` §9): resumable,
//! content-addressed uploads of attempt files and downloads of skill bundles, authorised
//! by the `blobToken` of the current connection.

use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use qarig_protocol::Sha256Digest;
use qarig_protocol::ids::{AttemptNo, JobId, LeaseEpoch};
use qarig_protocol::node::auth::BlobToken;
use qarig_protocol::node::blob::{BLOBS_PATH, BlobError, BlobState, BlobStatus};
use qarig_protocol::node::limits::MAX_BLOB_CHUNK_BYTES;
use qarig_protocol::node::{ArtifactKind, NODE_WS_PATH};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::watch;
use url::Url;

/// How long one blob request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// How long nothing may arrive in a download that can be gone on with.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How often in a row a download may get nowhere before it is given up.
const STALLED_TRIES: u32 = 5;

/// How long to wait for the hub after a download was cut off.
const RESUME_PAUSE: Duration = Duration::from_secs(10);

/// How long one download may take: a bundle of 64 MiB at 110 KiB/s.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

/// Why a download failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DownloadError {
    /// There is no connection to the hub (no blob token).
    #[error("not connected to the hub")]
    NotConnected,
    /// The request failed on the way.
    #[error("blob request failed: {0}")]
    Transport(String),
    /// The hub refused the download.
    #[error("the hub refused the download ({status}): {message}")]
    Refused {
        /// The HTTP status.
        status: u16,
        /// The hub's explanation.
        message: String,
    },
    /// The hub sent more bytes than expected.
    #[error("the hub sent more than the expected {0} bytes")]
    TooLong(u64),
    /// The local file could not be written.
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl DownloadError {
    /// Whether a later attempt may succeed (a new connection, a hub that recovered).
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::NotConnected | Self::Transport(_) => true,
            Self::Refused { status, .. } => *status == 401 || *status >= 500,
            Self::TooLong(_) | Self::Io(_) => false,
        }
    }
}

/// Why an upload failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UploadError {
    /// There is no connection to the hub (no blob token); retry after the next one.
    #[error("not connected to the hub")]
    NotConnected,
    /// The request failed on the way; retry later.
    #[error("blob request failed: {0}")]
    Transport(String),
    /// The hub refused the upload.
    #[error("the hub refused the upload ({status}): {message}")]
    Refused {
        /// The HTTP status.
        status: u16,
        /// The hub's explanation.
        message: String,
    },
    /// The local file could not be read.
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl UploadError {
    /// Whether a later attempt may succeed (a new connection, a new token).
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::NotConnected | Self::Transport(_) => true,
            Self::Refused { status, .. } => *status == 401 || *status >= 500,
            Self::Io(_) => false,
        }
    }
}

/// The attempt an upload belongs to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UploadOwner {
    pub job: JobId,
    pub attempt: AttemptNo,
    pub lease_epoch: LeaseEpoch,
    pub kind: ArtifactKind,
}

/// The blob endpoint of one hub, with the token of the current connection.
#[derive(Debug)]
pub(crate) struct BlobClient {
    base: Option<Url>,
    http: reqwest::Client,
    token: Mutex<Option<BlobToken>>,
    connected: watch::Sender<u64>,
}

/// The blob endpoint's URL for a node protocol URL: same host and port, `http`, path
/// `/v1/blobs`.
pub(crate) fn blob_base(hub_url: &Url) -> Option<Url> {
    let mut base = hub_url.clone();
    let scheme = match hub_url.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => return None,
    };
    base.set_scheme(scheme).ok()?;
    let path = hub_url.path();
    let prefix = path.strip_suffix(NODE_WS_PATH).unwrap_or("");
    base.set_path(&format!("{prefix}{BLOBS_PATH}"));
    base.set_query(None);
    Some(base)
}

impl BlobClient {
    pub fn new(hub_url: &Url) -> Self {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_default();
        Self {
            base: blob_base(hub_url),
            http,
            token: Mutex::new(None),
            connected: watch::Sender::new(0),
        }
    }

    /// Sets the token of a new connection (`welcome`) or clears it when the connection
    /// closed.
    pub fn set_token(&self, token: Option<BlobToken>) {
        let connected = token.is_some();
        *self.token.lock().unwrap_or_else(PoisonError::into_inner) = token;
        if connected {
            self.connected.send_modify(|n| *n += 1);
        }
    }

    /// Changes every time a connection is established.
    pub fn connections(&self) -> watch::Receiver<u64> {
        self.connected.subscribe()
    }

    fn token(&self) -> Result<BlobToken, UploadError> {
        self.token
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ok_or(UploadError::NotConnected)
    }

    fn url(&self, sha256: &Sha256Digest, suffix: &str) -> Result<Url, UploadError> {
        let base = self.base.as_ref().ok_or(UploadError::NotConnected)?;
        let mut url = base.clone();
        url.set_path(&format!("{}/{sha256}{suffix}", base.path()));
        Ok(url)
    }

    async fn status(&self, sha256: &Sha256Digest) -> Result<BlobStatus, UploadError> {
        let token = self.token()?;
        let response = self
            .http
            .get(self.url(sha256, "/status")?)
            .bearer_auth(token.to_hex())
            .send()
            .await
            .map_err(|e| UploadError::Transport(e.to_string()))?;
        read_status(response).await
    }

    /// Uploads the file at `path`, whose digest and size are given, resuming from what
    /// the hub already holds. Returns once the hub reports the blob complete.
    pub async fn upload(
        &self,
        path: &Path,
        sha256: &Sha256Digest,
        size: u64,
        owner: UploadOwner,
    ) -> Result<(), UploadError> {
        let mut status = self.status(sha256).await?;
        let mut file = tokio::fs::File::open(path).await?;
        let kind = serde_json::to_value(owner.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        loop {
            if status.state == BlobState::Complete {
                return Ok(());
            }
            let offset = status.received;
            if offset > size {
                return Err(UploadError::Refused {
                    status: 409,
                    message: format!("the hub holds {offset} bytes of a {size}-byte blob"),
                });
            }
            let length = (size - offset).min(MAX_BLOB_CHUNK_BYTES);
            let mut chunk = vec![0u8; usize::try_from(length).unwrap_or(usize::MAX)];
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            file.read_exact(&mut chunk).await?;
            let mut url = self.url(sha256, "")?;
            url.query_pairs_mut()
                .append_pair("job", &owner.job.get().to_string())
                .append_pair("attempt", &owner.attempt.get().to_string())
                .append_pair("leaseEpoch", &owner.lease_epoch.get().to_string())
                .append_pair("kind", &kind)
                .append_pair("offset", &offset.to_string())
                .append_pair("size", &size.to_string());
            let response = self
                .http
                .put(url)
                .bearer_auth(self.token()?.to_hex())
                .body(chunk)
                .send()
                .await
                .map_err(|e| UploadError::Transport(e.to_string()))?;
            status = match read_status(response).await {
                Ok(status) => status,
                // Someone else's progress or a lost answer: resume from the hub's position.
                Err(UploadError::Refused { status: 409, .. }) => self.status(sha256).await?,
                Err(e) => return Err(e),
            };
            if status.state != BlobState::Complete && status.received <= offset {
                return Err(UploadError::Refused {
                    status: 409,
                    message: "the upload made no progress".to_owned(),
                });
            }
        }
    }
}

impl BlobClient {
    /// Downloads blob `sha256` into `dest` (created or truncated), refusing more than
    /// `limit` bytes. Returns how many bytes it wrote; the caller checks the digest.
    pub async fn download(
        &self,
        sha256: &Sha256Digest,
        limit: u64,
        dest: &Path,
    ) -> Result<u64, DownloadError> {
        let token = self.token().map_err(|_| DownloadError::NotConnected)?;
        let url = self
            .url(sha256, "")
            .map_err(|_| DownloadError::NotConnected)?;
        let mut response = self
            .http
            .get(url)
            .bearer_auth(token.to_hex())
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|e| DownloadError::Transport(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let body = response
                .bytes()
                .await
                .map_err(|e| DownloadError::Transport(e.to_string()))?;
            return Err(DownloadError::Refused {
                status: status.as_u16(),
                message: error_message(&body),
            });
        }
        if response
            .content_length()
            .is_some_and(|length| length > limit)
        {
            return Err(DownloadError::TooLong(limit));
        }
        let mut file = tokio::fs::File::create(dest).await?;
        let mut written = 0u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| DownloadError::Transport(e.to_string()))?
        {
            written += chunk.len() as u64;
            if written > limit {
                return Err(DownloadError::TooLong(limit));
            }
            file.write_all(&chunk).await?;
        }
        file.sync_all().await?;
        Ok(written)
    }
}

impl BlobClient {
    /// Downloads blob `sha256` of `size` bytes, which can be large, into `dest`. A download
    /// that is cut off goes on where it stopped, also over a new connection to the hub. The
    /// caller checks the digest.
    pub async fn download_large(
        &self,
        sha256: &Sha256Digest,
        size: u64,
        dest: &Path,
    ) -> Result<(), DownloadError> {
        let mut file = tokio::fs::File::create(dest).await?;
        let mut connections = self.connections();
        let (mut written, mut stalled) = (0u64, 0u32);
        loop {
            connections.borrow_and_update();
            let before = written;
            let error = match self.go_on(sha256, size, &mut file, &mut written).await {
                Ok(()) => {
                    file.sync_all().await?;
                    return Ok(());
                }
                Err(e) => e,
            };
            stalled = if written > before { 0 } else { stalled + 1 };
            if !error.is_retryable() || stalled >= STALLED_TRIES {
                return Err(error);
            }
            tracing::info!(error = %error, blob = %sha256, written, size, "a download was cut off; going on");
            // Until the node is connected again, or a while: the hub may just be busy.
            let _ = tokio::time::timeout(RESUME_PAUSE, connections.changed()).await;
        }
    }

    /// Appends what is missing after the first `written` bytes.
    async fn go_on(
        &self,
        sha256: &Sha256Digest,
        size: u64,
        file: &mut tokio::fs::File,
        written: &mut u64,
    ) -> Result<(), DownloadError> {
        let transport = |e: reqwest::Error| DownloadError::Transport(e.to_string());
        let stalled = |_| {
            DownloadError::Transport(format!("nothing arrived for {} s", STALL_TIMEOUT.as_secs()))
        };
        let token = self.token().map_err(|_| DownloadError::NotConnected)?;
        let url = self
            .url(sha256, "")
            .map_err(|_| DownloadError::NotConnected)?;
        let mut request = self
            .http
            .get(url)
            .bearer_auth(token.to_hex())
            // As long as something arrives.
            .timeout(Duration::from_secs(24 * 3600));
        if *written > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={written}-"));
        }
        let mut response = tokio::time::timeout(STALL_TIMEOUT, request.send())
            .await
            .map_err(stalled)?
            .map_err(transport)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.bytes().await.map_err(transport)?;
            return Err(DownloadError::Refused {
                status: status.as_u16(),
                message: error_message(&body),
            });
        }
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
            // All of it, from the start.
            *written = 0;
        }
        file.set_len(*written).await?;
        file.seek(std::io::SeekFrom::Start(*written)).await?;
        while let Some(chunk) = tokio::time::timeout(STALL_TIMEOUT, response.chunk())
            .await
            .map_err(stalled)?
            .map_err(transport)?
        {
            if *written + chunk.len() as u64 > size {
                return Err(DownloadError::TooLong(size));
            }
            file.write_all(&chunk).await?;
            *written += chunk.len() as u64;
        }
        if *written < size {
            return Err(DownloadError::Transport(format!(
                "the download ended after {written} of {size} bytes"
            )));
        }
        Ok(())
    }
}

/// The explanation in an error answer of the blob endpoint.
fn error_message(body: &[u8]) -> String {
    serde_json::from_slice::<BlobError>(body)
        .map(|error| error.message)
        .unwrap_or_else(|_| String::from_utf8_lossy(body).chars().take(512).collect())
}

async fn read_status(response: reqwest::Response) -> Result<BlobStatus, UploadError> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|e| UploadError::Transport(e.to_string()))?;
    if status.is_success() {
        return serde_json::from_slice(&body)
            .map_err(|e| UploadError::Transport(format!("invalid blob status: {e}")));
    }
    Err(UploadError::Refused {
        status: status.as_u16(),
        message: error_message(&body),
    })
}

/// The SHA-256 digest and size of a file.
pub(crate) async fn digest_file(path: &Path) -> Result<(Sha256Digest, u64), std::io::Error> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut size = 0u64;
    loop {
        let read = file.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        size += read as u64;
    }
    Ok((Sha256Digest::from_bytes(hasher.finalize().into()), size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_blob_endpoint_is_next_to_the_node_endpoint() {
        let url = Url::parse("ws://127.0.0.1:7601/v1/node").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            blob_base(&url).map(|u| u.to_string()),
            Some("http://127.0.0.1:7601/v1/blobs".to_owned())
        );
        let prefixed = Url::parse("ws://127.0.0.1:9/hub/v1/node").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            blob_base(&prefixed).map(|u| u.path().to_owned()),
            Some("/hub/v1/blobs".to_owned())
        );
    }

    /// A hub whose first answer breaks off halfway; the next request asks for the rest only.
    #[tokio::test]
    async fn a_large_download_goes_on_where_it_was_cut_off() -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}/v1/node", listener.local_addr()?);
        let hub = tokio::spawn(async move {
            let mut asked = Vec::new();
            for answer in [
                "HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n01234",
                "HTTP/1.1 206 Partial Content\r\ncontent-length: 5\r\nconnection: close\r\n\r\n56789",
            ] {
                let (mut stream, _) = listener.accept().await?;
                let mut request = vec![0u8; 4096];
                let read = stream.read(&mut request).await?;
                asked.push(String::from_utf8_lossy(&request[..read]).to_ascii_lowercase());
                stream.write_all(answer.as_bytes()).await?;
                stream.shutdown().await?;
            }
            std::io::Result::Ok(asked)
        });
        let client = BlobClient::new(&Url::parse(&url).map_err(std::io::Error::other)?);
        client.set_token(Some(BlobToken::random()));
        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("f");
        let sha256 = Sha256Digest::of(b"0123456789");
        // Being connected again ends the wait.
        let reconnect = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            client.set_token(Some(BlobToken::random()));
        };
        let (done, ()) = tokio::join!(client.download_large(&sha256, 10, &dest), reconnect);
        done.map_err(std::io::Error::other)?;
        assert_eq!(std::fs::read(&dest)?, b"0123456789");
        let asked = hub.await??;
        assert!(!asked[0].contains("range:"), "{asked:?}");
        assert!(asked[1].contains("range: bytes=5-"), "{asked:?}");
        Ok(())
    }

    #[tokio::test]
    async fn digests_files() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("f");
        std::fs::write(&path, b"abc").unwrap_or_else(|e| panic!("{e}"));
        let (digest, size) = digest_file(&path).await.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(size, 3);
        assert_eq!(digest, Sha256Digest::of(b"abc"));
    }
}
