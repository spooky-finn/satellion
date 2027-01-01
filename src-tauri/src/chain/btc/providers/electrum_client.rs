use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use rustls::{ClientConfig as RustlsConfig, RootCertStore, pki_types::ServerName};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, split},
    net::TcpStream,
    sync::Mutex,
    time::{Duration, timeout},
};
use tokio_rustls::TlsConnector;
use tokio_socks::tcp::Socks5Stream;

use crate::chain::btc::config::BitcoinConfig;

pub const SEEDS: &[(&str, u16)] = &[
    ("electrum.blockstream.info", 50002),
    ("electrum1.bluewallet.io", 443),
    ("electrum2.bluewallet.io", 443),
    ("bitcoin.aranguren.org", 50002),
    ("electrum.bitaroo.net", 50002),
    ("electrum.emzy.de", 50002),
    ("electrum.hodlister.co", 50002),
];

// ── Transport
// ──────────────────────────────────────────────────────────────────

type BoxReader = Box<dyn AsyncRead + Unpin + Send>;
type BoxWriter = Box<dyn AsyncWrite + Unpin + Send>;

struct Conn {
    reader: BufReader<BoxReader>,
    writer: BoxWriter,
}

impl Conn {
    fn from_stream<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(stream: S) -> Self {
        let (r, w) = split(stream);
        Self {
            reader: BufReader::new(Box::new(r)),
            writer: Box::new(w),
        }
    }

    async fn send(&mut self, line: &str) -> Result<(), String> {
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("write: {e}"))?;
        self.writer.flush().await.map_err(|e| format!("flush: {e}"))
    }

    async fn recv(&mut self) -> Result<String, String> {
        let mut line = String::new();
        let bytes = (&mut self.reader)
            .take(8_400_000)
            .read_line(&mut line)
            .await
            .map_err(|e| format!("read: {e}"))?;
        if bytes == 0 {
            return Err("read: connection closed by Electrum server".to_string());
        }
        if !line.ends_with('\n') {
            return Err("Incomplete or oversized Electrum response".into());
        }
        Ok(line)
    }
}

// ── Client ─────────────────────────────────────────────────────────────────────

enum Mode {
    Direct(BitcoinConfig),
    Tor(String),
}

pub struct ElectrumClient {
    conn: Mutex<Option<Conn>>,
    mode: Mode,
    request_id: AtomicU64,
}

impl ElectrumClient {
    pub fn new(config: BitcoinConfig) -> Self {
        Self {
            conn: Mutex::new(None),
            mode: Mode::Direct(config),
            request_id: AtomicU64::new(1),
        }
    }

    pub fn new_tor(proxy: &str) -> Self {
        Self {
            conn: Mutex::new(None),
            mode: Mode::Tor(proxy.trim_start_matches("socks5://").to_string()),
            request_id: AtomicU64::new(1),
        }
    }

    pub async fn request(&self, method: &str, params: Vec<Value>) -> Result<Value, String> {
        self.batch(vec![(method, params)])
            .await?
            .pop()
            .ok_or_else(|| "Missing Electrum reply".into())
    }

    pub async fn batch(&self, calls: Vec<(&str, Vec<Value>)>) -> Result<Vec<Value>, String> {
        if calls.is_empty() {
            return Ok(vec![]);
        }
        let base_id = self
            .request_id
            .fetch_add(calls.len() as u64, Ordering::SeqCst);
        let lines = calls
            .iter()
            .enumerate()
            .map(|(i, (method, params))| {
                build_request_line(base_id + i as u64, method, params.clone())
            })
            .collect::<Result<String, String>>()?;
        // Take ownership until every reply has been correlated. Cancellation,
        // timeouts and malformed batches must never leak replies into a later call.
        let mut slot = self.conn.lock().await;
        timeout(Duration::from_secs(30), async {
            let mut conn = match slot.take() {
                Some(conn) => conn,
                None => match &self.mode {
                    Mode::Direct(cfg) => connect_direct(cfg).await?,
                    Mode::Tor(proxy) => connect_tor(proxy).await?,
                },
            };
            conn.send(&lines).await?;
            let replies = receive(&mut conn, base_id, calls.len()).await?;
            *slot = Some(conn);
            Ok(replies)
        })
        .await
        .map_err(|_| "Electrum request timed out".to_owned())?
    }
}

async fn receive(conn: &mut Conn, first: u64, count: usize) -> Result<Vec<Value>, String> {
    let mut replies = vec![None; count];
    let mut remaining = count;
    while remaining > 0 {
        let reply: RpcResp =
            serde_json::from_str(&conn.recv().await?).map_err(|_| "Invalid Electrum reply")?;
        if reply.id.is_none()
            && reply.method.as_deref() == Some("blockchain.headers.subscribe")
            && reply.result.is_none()
            && reply.error.is_none()
        {
            continue;
        }
        let slot = reply
            .id
            .and_then(|id| id.checked_sub(first))
            .and_then(|offset| usize::try_from(offset).ok())
            .and_then(|offset| replies.get_mut(offset))
            .filter(|slot| slot.is_none())
            .ok_or("Unexpected or duplicate Electrum ID")?;
        if reply.method.is_some() || reply.error.is_some() {
            return Err("Electrum server rejected a request".into());
        }
        *slot = Some(reply.result.ok_or("Missing Electrum result")?);
        remaining -= 1;
    }
    Ok(replies.into_iter().flatten().collect())
}

// ── Connection factories
// ───────────────────────────────────────────────────────

async fn connect_direct(config: &BitcoinConfig) -> Result<Conn, String> {
    if config.regtest {
        let stream = TcpStream::connect("127.0.0.1:50001")
            .await
            .map_err(|e| format!("regtest connect: {e}"))?;
        return Ok(Conn::from_stream(stream));
    }

    let connector = TlsConnector::from(Arc::new(build_tls_config()));

    if let Some(ref server) = config.electrum_server {
        let (host, port) = parse_host_port(server)?;
        return tls_connect(&connector, host, port).await;
    }

    for (host, port) in SEEDS {
        match tls_connect(&connector, host, *port).await {
            Ok(conn) => {
                tracing::info!("Electrum: connected to {host}:{port}");
                return Ok(conn);
            }
            Err(e) => tracing::warn!("Electrum: {host}:{port} failed: {e}"),
        }
    }
    Err("failed to connect to any Electrum server".to_string())
}

async fn connect_tor(proxy: &str) -> Result<Conn, String> {
    let connector = TlsConnector::from(Arc::new(build_tls_config()));
    for (host, port) in SEEDS {
        match socks_tls_connect(&connector, proxy, host, *port).await {
            Ok(conn) => {
                tracing::info!("Electrum over Tor: connected to {host}:{port}");
                return Ok(conn);
            }
            Err(e) => tracing::warn!("Electrum over Tor: {host}:{port} failed: {e}"),
        }
    }
    Err("failed to connect to any Electrum server via Tor".to_string())
}

async fn tls_connect(connector: &TlsConnector, host: &str, port: u16) -> Result<Conn, String> {
    let tcp = TcpStream::connect((host, port))
        .await
        .map_err(|e| format!("TCP: {e}"))?;
    let name: ServerName<'static> = host
        .to_string()
        .try_into()
        .map_err(|e| format!("server name: {e}"))?;
    let tls = connector
        .connect(name, tcp)
        .await
        .map_err(|e| format!("TLS: {e}"))?;
    Ok(Conn::from_stream(tls))
}

async fn socks_tls_connect(
    connector: &TlsConnector,
    proxy: &str,
    host: &str,
    port: u16,
) -> Result<Conn, String> {
    let socks = Socks5Stream::connect(proxy, (host, port))
        .await
        .map_err(|e| format!("SOCKS5: {e}"))?;
    let name: ServerName<'static> = host
        .to_string()
        .try_into()
        .map_err(|e| format!("server name: {e}"))?;
    let tls = connector
        .connect(name, socks)
        .await
        .map_err(|e| format!("TLS: {e}"))?;
    Ok(Conn::from_stream(tls))
}

fn build_tls_config() -> RustlsConfig {
    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    RustlsConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth()
}

// ── JSON-RPC encoding / decoding
// ───────────────────────────────────────────────

#[derive(Serialize)]
struct RpcReq<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: Vec<Value>,
}

#[derive(Deserialize)]
struct RpcResp {
    id: Option<u64>,
    method: Option<String>,
    result: Option<Value>,
    error: Option<Value>,
}

fn build_request_line(id: u64, method: &str, params: Vec<Value>) -> Result<String, String> {
    serde_json::to_string(&RpcReq {
        jsonrpc: "2.0",
        id,
        method,
        params,
    })
    .map(|s| format!("{s}\n"))
    .map_err(|e| e.to_string())
}

pub fn parse_host_port(addr: &str) -> Result<(&str, u16), String> {
    addr.rsplit_once(':')
        .and_then(|(host, port)| port.parse::<u16>().ok().map(|p| (host, p)))
        .ok_or_else(|| format!("invalid address '{addr}': expected host:port"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn replies(messages: &[Value]) -> Result<Vec<Value>, String> {
        let (mut sender, stream) = tokio::io::duplex(1024);
        for message in messages {
            sender
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
        }
        drop(sender);
        receive(&mut Conn::from_stream(stream), 8, 2).await
    }

    #[tokio::test]
    async fn correlates_ids_and_separates_header_notifications() {
        let a = json!({"id":8,"result":"a"});
        let b = json!({"id":9,"result":"b"});
        let header = json!({"method":"blockchain.headers.subscribe","params":[]});
        assert_eq!(
            replies(&[b, header, a.clone()]).await.unwrap(),
            vec![json!("a"), json!("b")]
        );
        assert!(replies(&[a.clone(), a.clone()]).await.is_err());
        assert!(replies(&[a]).await.is_err());
        assert!(replies(&[json!({"id":7,"result":1})]).await.is_err());
    }
}
