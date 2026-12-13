use fastwebsockets::{
    Frame, OpCode, WebSocket, WebSocketError, WebSocketRead, WebSocketWrite, handshake,
};
use hyper::{
    Request, Uri,
    body::Bytes,
    header::{CONNECTION, UPGRADE},
    upgrade::Upgraded,
};
use hyper_util::rt::TokioIo;
use std::fmt::Display;
use std::sync::Arc;
use std::{error::Error, future::Future};
use tokio::io::{ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::sync::mpsc::UnboundedSender;
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs, pki_types::ServerName},
};

#[derive(Debug, Clone)]
pub enum ConnectionTransportProtocol {
    Http,
    Https,
    Ws,
    Wss,
}

impl Display for ConnectionTransportProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            ConnectionTransportProtocol::Http => "http",
            ConnectionTransportProtocol::Https => "https",
            ConnectionTransportProtocol::Ws => "ws",
            ConnectionTransportProtocol::Wss => "wss",
        };
        write!(f, "{}", str)
    }
}
pub enum UrlFormat {
    HostPort,
    ProtocolHostPort,
    Full, // protocol://host:port/path
}

#[derive(Debug, Clone)]
pub struct ConnectionTransportConfig {
    pub protocol: ConnectionTransportProtocol,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Default for ConnectionTransportConfig {
    fn default() -> Self {
        Self {
            protocol: ConnectionTransportProtocol::Ws,
            host: String::from("localhost"),
            port: 0,
            path: "session".to_string(),
        }
    }
}

impl ConnectionTransportConfig {
    pub fn full_endpoint(&self) -> String {
        format!("{}://{}{}", self.protocol, self.host_port(), self.path())
    }

    pub fn host_port(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn path(&self) -> String {
        if self.path.starts_with('/') {
            return self.path.clone();
        }
        format!("/{}", self.path)
    }

    /// Parse a browser WebSocket URL, preserving its path and query string.
    ///
    /// When the port is omitted, `ws` uses 80 and `wss` uses 443.
    pub fn from_ws_url(url: &str) -> Result<Self, String> {
        if url.contains('#') {
            return Err("WebSocket URL must not contain a fragment".into());
        }
        let uri = url.parse::<Uri>().map_err(|_| "invalid WebSocket URL")?;
        let (protocol, default_port) = match uri.scheme_str() {
            Some("ws") => (ConnectionTransportProtocol::Ws, 80),
            Some("wss") => (ConnectionTransportProtocol::Wss, 443),
            _ => return Err("expected a ws:// or wss:// URL".into()),
        };
        let authority = uri.authority().ok_or("WebSocket URL is missing a host")?;
        let host = authority.host();
        if host.is_empty() || authority.as_str().contains('@') {
            return Err("WebSocket URL must contain a host without user information".into());
        }
        let port = if authority.as_str() == host {
            default_port
        } else {
            authority.port_u16().ok_or("invalid WebSocket port")?
        };

        Ok(Self {
            protocol,
            host: host.into(),
            port,
            path: uri
                .path_and_query()
                .map_or("/", |path| path.as_str())
                .into(),
        })
    }
}

pub trait ConnectionTransport {
    fn send(&mut self, message: String) -> impl Future<Output = ()> + Send;
    fn listen(&self, listener: UnboundedSender<String>) -> ();
    fn close(&self) -> impl Future<Output = ()> + Send;
    fn on_close(&self) -> ();
}

pub struct WebsocketConnectionTransport {
    client_tx: Arc<Mutex<WebSocketWrite<WriteHalf<TokioIo<Upgraded>>>>>,
    client_rx: Arc<Mutex<WebSocketRead<ReadHalf<TokioIo<Upgraded>>>>>,
}

impl ConnectionTransport for WebsocketConnectionTransport {
    async fn send(&mut self, message: String) {
        let frame = Frame::text(fastwebsockets::Payload::from(message.as_bytes()));
        self.client_tx
            .lock()
            .await
            .write_frame(frame)
            .await
            .unwrap();
    }

    fn listen(&self, listener: UnboundedSender<String>) {
        WebsocketConnectionTransport::listener_loop(
            self.client_rx.clone(),
            self.client_tx.clone(),
            listener,
        )
        .unwrap();
    }

    fn close(&self) -> impl Future<Output = ()> + Send {
        let client_tx = self.client_tx.clone();
        async move {
            let mut tx = client_tx.lock().await;
            let _ = tx.write_frame(Frame::close(1000, b"")).await;
        }
    }

    fn on_close(&self) -> () {
        todo!()
    }
}

impl WebsocketConnectionTransport {
    /// Connect to a WebSocket. For `wss`, the server certificate is verified
    /// against the public WebPKI roots before the WebSocket upgrade.
    ///
    /// This smoke test reads the Chrome version from a browser-level CDP URL.
    /// Set `CHROME_CDP_URL` to the full endpoint, including any query string.
    /// You can use a local debugging browser or an authorized
    /// [hosted Chrome desktop](https://cloudbrowser.tv/virtual-browser) with a CDP link.
    /// Keep authenticated endpoints in a secret store and pass them at runtime.
    ///
    /// ```no_run
    /// use rustenium_core::transport::{
    ///     ConnectionTransport, ConnectionTransportConfig, WebsocketConnectionTransport,
    /// };
    /// use std::time::Duration;
    /// use tokio::{sync::mpsc, time::timeout};
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     let endpoint = std::env::var("CHROME_CDP_URL")?;
    ///     let config = ConnectionTransportConfig::from_ws_url(&endpoint)?;
    ///     let mut socket = timeout(Duration::from_secs(10), WebsocketConnectionTransport::new(&config))
    ///         .await??;
    ///     let (sender, mut replies) = mpsc::unbounded_channel();
    ///     socket.listen(sender);
    ///     socket.send(r#"{"id":1,"method":"Browser.getVersion"}"#.into()).await;
    ///
    ///     let reply = timeout(Duration::from_secs(5), replies.recv())
    ///         .await?
    ///         .ok_or("CDP connection closed before the reply")?;
    ///     socket.close().await;
    ///     let message: serde_json::Value = serde_json::from_str(&reply)?;
    ///     let product = message["result"]["product"].as_str().ok_or("missing browser product")?;
    ///     println!("{product}");
    ///     Ok(())
    /// }
    /// ```
    pub async fn new(
        connection_config: &ConnectionTransportConfig,
    ) -> Result<Self, Box<dyn Error>> {
        let addr_host = connection_config.host_port();

        // Retry on connection refused (driver starting up)
        let retry_delay_ms = 400;
        let mut retries = 3;

        tracing::debug!("Connecting to WebSocket");
        let stream = loop {
            match TcpStream::connect(&addr_host).await {
                Ok(stream) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused && retries > 0 => {
                    tracing::warn!(
                        "Connection refused, retrying... ({} attempts remaining)",
                        retries
                    );
                    retries -= 1;
                    tokio::time::sleep(tokio::time::Duration::from_millis(retry_delay_ms)).await;
                }
                Err(e) => return Err(Box::new(e)),
            }
        };

        let uri = connection_config.path();
        let req = Request::builder()
            .method("GET")
            .uri(uri)
            .header("Host", &addr_host)
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "upgrade")
            .header(
                "Sec-WebSocket-Key",
                fastwebsockets::handshake::generate_key(),
            )
            .header("Sec-WebSocket-Version", "13")
            .body(http_body_util::Empty::<Bytes>::new())?;

        let (mut ws, _) = if matches!(connection_config.protocol, ConnectionTransportProtocol::Wss)
        {
            let host = connection_config
                .host
                .trim_start_matches('[')
                .trim_end_matches(']');
            let server_name = ServerName::try_from(host.to_owned())?;
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let config =
                ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                    .with_safe_default_protocol_versions()?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
            let tls = TlsConnector::from(Arc::new(config))
                .connect(server_name, stream)
                .await?;
            handshake::client(&SpawnExecutor, req, tls).await?
        } else {
            handshake::client(&SpawnExecutor, req, stream).await?
        };
        ws = Self::configure_client(ws);
        let (rx, tx) = ws.split(tokio::io::split);

        Ok(Self {
            client_rx: Arc::new(Mutex::new(rx)),
            client_tx: Arc::new(Mutex::new(tx)),
        })
    }

    fn configure_client(mut ws: WebSocket<TokioIo<Upgraded>>) -> WebSocket<TokioIo<Upgraded>> {
        ws.set_writev(true);
        ws.set_auto_close(true);
        ws.set_auto_pong(true);

        ws
    }
    pub fn listener_loop(
        ws_rx: Arc<Mutex<WebSocketRead<ReadHalf<TokioIo<Upgraded>>>>>,
        ws_tx: Arc<Mutex<WebSocketWrite<WriteHalf<TokioIo<Upgraded>>>>>,
        tx: UnboundedSender<String>,
    ) -> Result<(), WebSocketError> {
        tokio::spawn(async move {
            loop {
                let mut ws_rx_half = ws_rx.lock().await;
                let frame = match ws_rx_half
                    .read_frame(&mut |frame| async {
                        // Handles obligated send
                        let mut ws_write_half = ws_tx.lock().await;
                        return ws_write_half.write_frame(frame).await;
                    })
                    .await
                {
                    Ok(frame) => frame,
                    // Err(WebSocketError::IoError(e)) if e.kind() == std::io::ErrorKind::ConnectionAborted => {
                    //     tracing::warn!("WebSocket connection aborted: {}. Exiting listener loop.", e);
                    //     break;
                    // }
                    Err(WebSocketError::UnexpectedEOF) => {
                        tracing::warn!(
                            "WebSocket connection closed (unexpected EOF). Exiting listener loop."
                        );
                        break;
                    }
                    Err(e) => {
                        panic!("Unexpected WebSocket error: {:?}", e);
                    }
                };

                match frame.opcode {
                    OpCode::Close => break,
                    OpCode::Text | OpCode::Binary => {
                        let incoming = Frame::new(true, frame.opcode, None, frame.payload);
                        assert!(incoming.fin);
                        let string_payload = String::from_utf8(incoming.payload.to_owned());
                        if let Ok(str_payload) = string_payload {
                            tx.send(str_payload).unwrap()
                        }
                    }
                    _ => {}
                }
            }
        });
        Ok(())
    }
} //

struct SpawnExecutor;

impl<Fut> hyper::rt::Executor<Fut> for SpawnExecutor
where
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    fn execute(&self, fut: Fut) {
        tokio::task::spawn(fut);
    }
}
