//! A TCP proxy between a node and the hub's node port, standing in for the SSH tunnel
//! through which a node reaches the hub: tests restart the hub on another port behind it
//! and drop the connections through it.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::net::{TcpListener, TcpStream};
use tokio::task::{AbortHandle, JoinHandle};

use crate::TestResult;

#[derive(Debug, Default)]
struct Shared {
    target: Option<SocketAddr>,
    connections: Vec<AbortHandle>,
}

/// Forwards every connection accepted on `127.0.0.1:<port>` to a target address that
/// can change. Stops when dropped.
#[derive(Debug)]
pub struct TcpProxy {
    addr: SocketAddr,
    shared: Arc<Mutex<Shared>>,
    accept: JoinHandle<()>,
}

impl TcpProxy {
    /// Listens on a free port of `127.0.0.1` and forwards to `target`.
    pub async fn start(target: SocketAddr) -> TestResult<Self> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Mutex::new(Shared {
            target: Some(target),
            connections: Vec::new(),
        }));
        let accept = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        Ok(Self {
            addr,
            shared,
            accept,
        })
    }

    /// The address nodes dial.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Forwards new connections to `target`.
    pub fn set_target(&self, target: SocketAddr) {
        self.lock().target = Some(target);
    }

    /// Closes every connection through the proxy; both ends see it close.
    pub fn drop_connections(&self) {
        for connection in std::mem::take(&mut self.lock().connections) {
            connection.abort();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for TcpProxy {
    fn drop(&mut self) {
        self.accept.abort();
        self.drop_connections();
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Mutex<Shared>>) {
    while let Ok((mut inbound, _)) = listener.accept().await {
        let target = shared.lock().unwrap_or_else(PoisonError::into_inner).target;
        let Some(target) = target else {
            continue;
        };
        let task = tokio::spawn(async move {
            if let Ok(mut outbound) = TcpStream::connect(target).await {
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
            }
        });
        let mut shared = shared.lock().unwrap_or_else(PoisonError::into_inner);
        shared.connections.retain(|c| !c.is_finished());
        shared.connections.push(task.abort_handle());
    }
}
