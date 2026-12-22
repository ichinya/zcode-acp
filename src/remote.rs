//! One authenticated socket owns one ACP peer. No requests are replayed on reconnect.
use crate::{
    common::*,
    config::Config,
    rpc::{MAX_FRAME, read_frame},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{interval, timeout},
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        crypto::ring,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async_with_config, client_async_tls_with_config,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        handshake::server::{ErrorResponse, Request, Response},
        http::{HeaderValue, StatusCode},
        protocol::WebSocketConfig,
    },
};
use url::Url;

const HANDSHAKE: Duration = Duration::from_secs(12);
const MAX_CLIENTS: usize = 32;
#[derive(Clone, Default)]
pub struct Options {
    pub listen: Option<String>,
    pub workspace: Option<String>,
    pub desktop_projects: bool,
    pub projects: Vec<crate::projects::Project>,
    pub selected: Option<String>,
    pub pinned_cwd: Option<String>,
    pub listing: Option<String>,
    pub cursor: Option<String>,
    pub cert: Option<String>,
    pub key: Option<String>,
    pub url: Option<String>,
    pub token_file: Option<String>,
    bearer: String,
}
impl Options {
    pub fn validate(&self, command: &str) -> Result<()> {
        if self.desktop_projects && command != "serve" {
            return Err(Error::invalid("--desktop-projects requires serve"));
        }
        if self.listing.is_some()
            && (command != "connect"
                || !matches!(
                    self.listing.as_deref(),
                    Some("projects" | "sessions" | "models" | "tasks")
                ))
        {
            return Err(Error::invalid(
                "Use connect --list projects|sessions|models|tasks",
            ));
        }
        if self.cursor.is_some() && !matches!(self.listing.as_deref(), Some("sessions" | "tasks")) {
            return Err(Error::invalid("--cursor requires --list sessions or tasks"));
        }
        if command != "serve"
            && (self.listen.is_some()
                || self.workspace.is_some()
                || self.cert.is_some()
                || self.key.is_some())
        {
            return Err(Error::invalid(
                "Only serve accepts --listen, --workspace, --tls-cert and --tls-key",
            ));
        }
        if (command == "connect") != self.url.is_some() {
            return Err(Error::invalid("Only connect requires --url"));
        }
        if !matches!(command, "serve" | "connect") && self.token_file.is_some() {
            return Err(Error::invalid("--token-file requires serve or connect"));
        }
        Ok(())
    }
    pub fn load_token(&mut self, env: Option<String>) -> Result<()> {
        let token = match (&self.token_file, env) {
            (None, Some(value)) => value,
            (file, _) => {
                let path = file
                    .as_ref()
                    .map(PathBuf::from)
                    .or_else(|| dirs::home_dir().map(|dir| dir.join(".zcode-bridge/remote.token")))
                    .ok_or_else(|| Error::invalid("Set --token-file or ZCODE_ACP_TOKEN"))?;
                let mut token = String::new();
                use std::io::Read;
                std::fs::File::open(path)
                    .and_then(|f| f.take(1025).read_to_string(&mut token))
                    .map_err(|_| {
                        Error::new("Cannot read remote token. Set --token-file or ZCODE_ACP_TOKEN.")
                    })?;
                if token.len() > 1024 {
                    return Err(Error::invalid("Invalid remote token file"));
                }
                token
            }
        };
        let token = token.trim();
        if !(32..=512).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::invalid(
                "Remote token must contain 32 to 512 printable ASCII characters without spaces",
            ));
        }
        self.bearer = format!("Bearer {token}");
        Ok(())
    }
    fn tls(&self) -> Result<Option<TlsAcceptor>> {
        match (&self.cert, &self.key) {
            (None, None) => Ok(None),
            (Some(cert), Some(key)) => {
                let invalid = || {
                    Error::invalid("Invalid TLS certificate chain or private key (PEM required)")
                };
                let chain = CertificateDer::pem_file_iter(cert)
                    .map_err(|_| invalid())?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|_| invalid())?;
                let key = PrivateKeyDer::from_pem_file(key).map_err(|_| invalid())?;
                // Keep the single ring backend shared with reqwest and the WebSocket client.
                #[expect(
                    deprecated,
                    reason = "ring lacks post-quantum support; switching the shared TLS backend requires a separate migration"
                )]
                let provider = ring::default_provider();
                let config = ServerConfig::builder_with_provider(Arc::new(provider))
                    .with_safe_default_protocol_versions()
                    .map_err(|_| Error::new("Cannot configure TLS protocol versions"))?
                    .with_no_client_auth()
                    .with_single_cert(chain, key)
                    .map_err(|_| invalid())?;
                Ok(Some(TlsAcceptor::from(Arc::new(config))))
            }
            _ => Err(Error::invalid("Provide both --tls-cert and --tls-key")),
        }
    }
}
fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_frame_size(Some(MAX_FRAME))
        .max_message_size(Some(MAX_FRAME))
}
fn lost() -> Error {
    Error::new(
        "Remote ACP disconnected. Reconnect and load the session. The last request may have run.",
    )
}
fn endpoint(input: &str) -> Result<Url> {
    let invalid = || {
        Error::invalid(
            "Expected ws://loopback or wss://host URL without credentials, query or fragment",
        )
    };
    let url = Url::parse(input).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "ws" | "wss")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    if url.scheme() == "ws"
        && !match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain("localhost")) => true,
            _ => false,
        }
    {
        return Err(invalid());
    }
    Ok(url)
}
pub async fn connect(config: Config) -> Result<()> {
    let url = endpoint(config.network.url.as_deref().unwrap_or_default())?;
    let socket = timeout(HANDSHAKE, async {
        let host = url.host_str().unwrap().trim_matches(['[', ']']);
        let tcp = TcpStream::connect((host, url.port_or_known_default().unwrap()))
            .await
            .map_err(|_| Error::new("Cannot reach remote ACP server"))?;
        if url.scheme() == "ws" && !tcp.peer_addr()?.ip().is_loopback() {
            return Err(Error::invalid("Remote ACP requires wss://"));
        }
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|_| Error::invalid("Invalid remote ACP URL"))?;
        let mut bearer = HeaderValue::from_str(&config.network.bearer)
            .map_err(|_| Error::invalid("Invalid remote token"))?;
        bearer.set_sensitive(true);
        request.headers_mut().insert("authorization", bearer);
        if let Some(id) = &config.network.selected {
            request.headers_mut().insert(
                "x-zcode-project",
                HeaderValue::from_str(id).map_err(|_| Error::invalid("Invalid project ID"))?,
            );
        }
        if config.permission.as_deref() == Some("full") {
            request
                .headers_mut()
                .insert("x-zcode-permission", HeaderValue::from_static("full"));
        }
        let (socket, response) = client_async_tls_with_config(request, tcp, Some(limits()), None)
            .await
            .map_err(|e| match e {
                tokio_tungstenite::tungstenite::Error::Http(r)
                    if r.status() == StatusCode::UNAUTHORIZED =>
                {
                    Error::new("Remote ACP authentication failed. Check the token.")
                }
                tokio_tungstenite::tungstenite::Error::Http(r)
                    if r.status() == StatusCode::NOT_FOUND =>
                {
                    Error::new("Remote project not found. Check the server URL and project ID.")
                }
                _ => Error::new("Remote ACP handshake failed. Check the URL and TLS certificate."),
            })?;
        if let Some(id) = &config.network.selected
            && response
                .headers()
                .get("x-zcode-project")
                .and_then(|v| v.to_str().ok())
                != Some(id.as_str())
        {
            return Err(Error::new(
                "Server did not confirm the project. Upgrade zcode-acp to 0.4.1 or later.",
            ));
        }
        Ok(socket)
    })
    .await
    .map_err(|_| Error::new("Remote ACP connection timed out"))??;
    if let Some(listing) = config.network.listing {
        let mut socket = socket;
        let method = match listing.as_str() {
            "projects" => "project/list",
            "models" => "model/list",
            "sessions" | "tasks" => "session/list",
            _ => unreachable!(),
        };
        let mut params = json!({});
        if listing == "tasks" {
            params["_meta"] = json!({"zcode":{"source":"desktop"}});
        }
        if let Some(cursor) = config.network.cursor {
            params["cursor"] = json!(cursor);
        }
        let result = timeout(Duration::from_secs(60), async {
            let init = query(
                &mut socket,
                1,
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            )
            .await?;
            let capabilities = &init["agentCapabilities"];
            if listing == "tasks" && capabilities["_meta"]["zcode"]["desktopProjects"] != true {
                return Err(Error::new(
                    "Desktop tasks require zcode-acp 0.4.2+ and serve --desktop-projects.",
                ));
            }
            let supported = match method {
                "session/list" => capabilities["sessionCapabilities"]["list"].is_object(),
                "project/list" => capabilities["_meta"]["zcode"]["projectList"] == true,
                _ => capabilities["_meta"]["zcode"]["modelList"] == true,
            };
            if !supported {
                return Err(Error::new(
                    "Server does not advertise this list. Upgrade zcode-acp to 0.4.1 or later.",
                ));
            }
            query(&mut socket, 2, method, params).await
        })
        .await
        .map_err(|_| Error::new("Remote ACP list request timed out"))??;
        println!("{result}");
        let _ = timeout(HANDSHAKE, socket.close(None)).await;
        return Ok(());
    }
    relay(socket, tokio::io::stdin(), tokio::io::stdout(), true).await
}

async fn query<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    id: u32,
    method: &str,
    params: Value,
) -> Result<Value> {
    let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    socket
        .send(Message::text(request.to_string()))
        .await
        .map_err(|_| lost())?;
    loop {
        match socket.next().await.ok_or_else(lost)?.map_err(|_| lost())? {
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Text(s) => {
                let mut reply = parse_object(s.as_bytes())?;
                if reply.get("id").is_none() {
                    continue;
                }
                if reply["id"] != id
                    || reply.get("method").is_some()
                    || reply.get("error").is_some()
                    || !reply["result"].is_object()
                {
                    return Err(Error::new(format!(
                        "Remote ACP {method} failed. Check the server configuration and requested filter."
                    )));
                }
                return Ok(reply["result"].take());
            }
            _ => return Err(lost()),
        }
    }
}

pub async fn listen(config: Config) -> Result<()> {
    let addr: SocketAddr = config
        .network
        .listen
        .as_deref()
        .unwrap_or("127.0.0.1:8080")
        .parse()
        .map_err(|_| Error::invalid("Expected IP:port for --listen"))?;
    let tls = config.network.tls()?;
    if tls.is_none() && !addr.ip().is_loopback() {
        return Err(Error::invalid(
            "Non-loopback listeners require --tls-cert and --tls-key",
        ));
    }
    let listener = TcpListener::bind(addr).await?;
    eprintln!(
        "Remote ACP listening on {}://{}",
        if tls.is_some() { "wss" } else { "ws" },
        listener.local_addr()?
    );
    let mut tasks = tokio::task::JoinSet::new();
    let stop = tokio_util::sync::CancellationToken::new();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            Some(_) = tasks.join_next() => {},
            accepted = listener.accept(), if tasks.len() < MAX_CLIENTS => {
                let (stream, _) = accepted?;
                let tls = tls.clone();
                let config = config.clone();
                let stop = stop.clone();
                tasks.spawn(async move {
                    if let Some(tls) = tls {
                        if let Ok(Ok(stream)) = timeout(HANDSHAKE, tls.accept(stream)).await {
                            handle(stream, config, stop).await;
                        }
                    } else {
                        handle(stream, config, stop).await;
                    }
                });
            }
        }
    }
    stop.cancel();
    while tasks.join_next().await.is_some() {}
    Ok(())
}

#[allow(clippy::result_large_err)] // tungstenite's callback requires an HTTP response on rejection.
async fn handle<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    mut config: Config,
    stop: tokio_util::sync::CancellationToken,
) {
    let mut full = false;
    let check = |req: &Request, mut res: Response| {
        let auth = req
            .headers()
            .get("authorization")
            .map_or(&[][..], |v| v.as_bytes());
        if req.headers().contains_key("origin")
            || !bool::from(config.network.bearer.as_bytes().ct_eq(auth))
        {
            let mut denied = ErrorResponse::new(None);
            *denied.status_mut() = StatusCode::UNAUTHORIZED;
            return Err(denied);
        }
        if let Some(header) = req.headers().get("x-zcode-project") {
            config.network.selected = Some(header.to_str().unwrap_or_default().to_owned());
            // Only consult the local index after authenticating the connection.
            let Ok(projects) = tokio::task::block_in_place(|| config.project_catalog()) else {
                let mut missing = ErrorResponse::new(None);
                *missing.status_mut() = StatusCode::NOT_FOUND;
                return Err(missing);
            };
            config.network.pinned_cwd = Some(projects[0].cwd.clone());
            res.headers_mut().insert("x-zcode-project", header.clone());
        }
        full = req
            .headers()
            .get("x-zcode-permission")
            .is_some_and(|s| s == "full");
        Ok(res)
    };
    let Ok(Ok(socket)) = timeout(
        HANDSHAKE,
        accept_hdr_async_with_config(stream, check, Some(limits())),
    )
    .await
    else {
        return;
    };
    config.network.bearer.clear();
    if !full || config.permission.as_deref() != Some("full") {
        config.permission = Some("accept-edits".into());
        if config
            .env
            .get("ZCODE_NATIVE_MODE")
            .is_some_and(|s| s == "yolo")
        {
            config.env.remove("ZCODE_NATIVE_MODE");
        }
    }
    let (a, b) = tokio::io::duplex(128 * 1024);
    let (input, output) = tokio::io::split(a);
    let (read, write) = tokio::io::split(b);
    // Drop both halves on network loss, then allow normal Agent::close to reap the CLI.
    let pipe = async move {
        tokio::select! {
            _ = stop.cancelled() => {},
            _ = relay(socket, read, write, false) => {}
        }
    };
    let _ = tokio::join!(crate::serve(config, input, output), pipe);
}

async fn relay<S: AsyncRead + AsyncWrite + Unpin, R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    socket: WebSocketStream<S>,
    read: R,
    mut write: W,
    client: bool,
) -> Result<()> {
    let (mut sink, mut stream) = socket.split();
    let send = async {
        let mut reader = BufReader::new(read);
        let mut ticks = interval(Duration::from_secs(20));
        ticks.tick().await;
        loop {
            let frame = read_frame(&mut reader, MAX_FRAME);
            tokio::pin!(frame);
            let line = loop {
                tokio::select! {
                    line = &mut frame => break line?,
                    _ = ticks.tick() => {
                        timeout(HANDSHAKE, sink.send(Message::Ping(Default::default())))
                            .await.map_err(|_| lost())?.map_err(|_| lost())?;
                    }
                }
            };
            let Some(line) = line else {
                let _ = timeout(HANDSHAKE, sink.close()).await;
                return Ok(());
            };
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let mut object = parse_object(&line)?;
            if client
                && matches!(
                    object["method"].as_str(),
                    Some("session/new" | "session/load")
                )
                && let Some(params) = object["params"].as_object_mut()
            {
                // Never upload a local MCP launch command, auth headers or environment.
                params.insert("mcpServers".into(), json!([]));
                params.remove("cwd");
            }
            timeout(HANDSHAKE, sink.send(Message::text(object.to_string())))
                .await
                .map_err(|_| lost())?
                .map_err(|_| lost())?;
        }
    };
    let receive = async {
        loop {
            let msg = timeout(Duration::from_secs(65), stream.next())
                .await
                .map_err(|_| lost())?
                .ok_or_else(lost)?
                .map_err(|_| lost())?;
            match msg {
                Message::Text(s) => {
                    let mut line = parse_object(s.as_bytes())?.to_string();
                    line.push('\n');
                    if line.len() > MAX_FRAME {
                        return Err(Error::invalid("Remote ACP frame too large"));
                    }
                    timeout(Duration::from_secs(65), async {
                        write.write_all(line.as_bytes()).await?;
                        write.flush().await
                    })
                    .await
                    .map_err(|_| lost())??;
                }
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Close(_) if !client => return Ok(()),
                _ => return Err(lost()),
            }
        }
    };
    tokio::select! {r=send=>r,r=receive=>r}
}
fn parse_object(line: &[u8]) -> Result<Value> {
    serde_json::from_slice::<Value>(line)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| Error::invalid("Expected one JSON object per remote ACP message"))
}
