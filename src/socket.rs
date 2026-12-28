//! Opens WebSockets, to the panel and to Proxmox VE.

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, header};
use tokio_tungstenite::tungstenite::{self, handshake::client::Request};

use crate::config::Config;

const CONNECT_LIMIT: Duration = Duration::from_secs(20);

pub type Failure = Box<dyn std::error::Error + Send + Sync>;

pub trait Line: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Line for T {}

pub type Socket = WebSocketStream<Box<dyn Line>>;

/// A request for `path` of the panel that says who we are.
pub fn to_panel(config: &Config, path: &str) -> Result<Request, Failure> {
    let mut request = websocket_url(&config.panel_url, path).into_client_request()?;
    let headers = request.headers_mut();
    headers.insert(
        header::AUTHORIZATION,
        secret(&format!("Bearer {}", config.agent_token))?,
    );
    headers.insert(
        thorn_idc_protocol::AGENT_ID_HEADER,
        HeaderValue::from_str(&config.agent_id)?,
    );
    Ok(request)
}

/// `http` becomes `ws`, and `https` becomes `wss`.
pub fn websocket_url(base: &str, path: &str) -> String {
    format!("ws{}{path}", &base["http".len()..])
}

pub fn secret(value: &str) -> Result<HeaderValue, Failure> {
    let mut value = HeaderValue::from_str(value)?;
    value.set_sensitive(true);
    Ok(value)
}

/// `ca` as for [`crate::tls::client`].
pub async fn open(request: Request, ca: Option<&Path>) -> Result<Socket, Failure> {
    let uri = request.uri().clone();
    let host = uri.host().ok_or("the address has no host")?;
    let host = host.trim_matches(['[', ']']).to_string();
    let secure = uri.scheme_str() == Some("wss");
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });

    let tcp = timeout(CONNECT_LIMIT, dial(&host, port)).await??;
    tcp.set_nodelay(true)?;
    let line: Box<dyn Line> = if secure {
        let tls = tokio_rustls::TlsConnector::from(Arc::new(crate::tls::client(ca)?));
        let name = rustls_pki_types::ServerName::try_from(host)?;
        Box::new(timeout(CONNECT_LIMIT, tls.connect(name, tcp)).await??)
    } else {
        Box::new(tcp)
    };
    let handshake = tokio_tungstenite::client_async(request, line);
    match timeout(CONNECT_LIMIT, handshake).await? {
        Err(tungstenite::Error::Http(reply)) => Err(Refused(reply.status().as_u16()).into()),
        other => Ok(other?.0),
    }
}

/// The other side answered, but not with a WebSocket.
#[derive(Debug)]
pub struct Refused(pub u16);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused with status {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// Tries all addresses of the host, each a little after the one before. One that does not
/// answer, as IPv6 on a host without a route for it, must not hold up the others.
async fn dial(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let addresses = tokio::net::lookup_host((host, port)).await?;
    let mut attempts: FuturesUnordered<_> = (0..)
        .zip(addresses)
        .map(|(n, address)| async move {
            sleep(Duration::from_millis(250) * n).await;
            TcpStream::connect(address).await
        })
        .collect();
    let mut last = std::io::Error::other("the host has no address");
    while let Some(result) = attempts.next().await {
        match result {
            Ok(stream) => return Ok(stream),
            Err(err) => last = err,
        }
    }
    Err(last)
}
