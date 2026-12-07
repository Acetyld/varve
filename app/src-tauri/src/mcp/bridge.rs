//! `varve mcp`: the tools of the running app over stdio, for MCP clients
//! that start a command.
//!
//! The bridge holds no records or settings itself. It reads the token and
//! the server URL from the data directory and forwards `tools/list` and
//! `tools/call` to the app's local server, so every change still goes
//! through the app ([`super`] says why). It connects on the first request
//! and connects again when the app was restarted in between.
//!
//! The URL may be stale: when Varve was killed, [`ENDPOINT_FILE`] stays, and
//! another program (another user's, on a shared computer) may listen on the
//! port by now. So before it sends the token, the bridge asks the server to
//! prove it holds it ([`IDENTITY_PATH`]).

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RunningService, ServiceError};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ErrorData, RoleClient, RoleServer, ServerHandler, ServiceExt};
use tokio::sync::Mutex;

use super::{ENDPOINT_FILE, Identity, check_identity, http_client, read_token};

/// What a client is told while the app or its server is not running.
const NOT_RUNNING: &str = "Varve is not running, or its local MCP server is off. Open Varve, \
turn on Settings > Local MCP server, and try again.";

type Remote = RunningService<RoleClient, Forward>;

/// The MCP client on stdio, once it sent a request.
type Downstream = Arc<std::sync::Mutex<Option<rmcp::Peer<RoleServer>>>>;

/// The bridge's side of the connection to the app: passes the app's
/// questions for the user (MCP elicitation) on to the client on stdio, which
/// shows them in its chat. It offers elicitation only when that client does.
#[derive(Clone)]
pub struct Forward {
    downstream: Downstream,
}

impl Forward {
    fn client(&self) -> Option<rmcp::Peer<RoleServer>> {
        self.downstream.lock().ok().and_then(|peer| peer.clone())
    }
}

impl rmcp::ClientHandler for Forward {
    fn get_info(&self) -> rmcp::model::ClientConfig {
        let elicitation = self
            .client()
            .and_then(|peer| peer.peer_info())
            .and_then(|info| info.capabilities.elicitation.clone());
        let mut config = rmcp::model::ClientConfig::default();
        config.capabilities.elicitation = elicitation;
        config.client_info = Implementation::new("varve-bridge", env!("CARGO_PKG_VERSION"));
        config
    }

    async fn create_elicitation(
        &self,
        request: rmcp::model::ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<rmcp::model::ElicitResult, ErrorData> {
        let Some(client) = self.client() else {
            return Err(ErrorData::internal_error(
                "no MCP client is connected to the bridge",
                None,
            ));
        };
        client
            .create_elicitation_with_timeout(request, Some(super::ask::ANSWER_TIMEOUT))
            .await
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))
    }
}

/// The stdio side of the bridge.
pub struct Bridge {
    dir: PathBuf,
    /// The project folder sent with every request (`--project`).
    project: Option<String>,
    /// The MCP client on stdio, for passing questions on.
    downstream: Downstream,
    remote: Mutex<Option<Remote>>,
}

impl Bridge {
    /// A bridge to the app whose data directory is `dir`.
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self::for_project(dir, None)
    }

    /// A bridge that tells the app it works in `project` (an absolute
    /// folder), so the project's approved query policy applies.
    #[must_use]
    pub fn for_project(dir: PathBuf, project: Option<String>) -> Self {
        Self {
            dir,
            project,
            downstream: Arc::default(),
            remote: Mutex::new(None),
        }
    }

    /// Remembers the client on stdio from a request's context.
    fn note_client(&self, context: &RequestContext<RoleServer>) {
        if let Ok(mut downstream) = self.downstream.lock() {
            *downstream = Some(context.peer.clone());
        }
    }

    /// Headers the app reads: the project.
    fn headers(
        &self,
    ) -> std::collections::HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue> {
        use reqwest::header::{HeaderName, HeaderValue};
        let mut headers = std::collections::HashMap::new();
        if let Some(project) = &self.project
            && let Ok(value) = HeaderValue::from_bytes(project.as_bytes())
        {
            headers.insert(
                HeaderName::from_static(super::policy::PROJECT_HEADER),
                value,
            );
        }
        headers
    }

    /// Runs `f` against the app's server, connecting first when needed;
    /// after a broken connection the next request connects again (rmcp
    /// itself starts a new session when the app restarted on the same port).
    /// A failed request is sent once more on a new connection when that
    /// cannot do anything twice: `idempotent` requests, and requests that
    /// never ran ([`never_ran`]). Otherwise the client hears that the call
    /// may have been carried out.
    async fn with_remote<T, F, Fut>(&self, idempotent: bool, f: F) -> Result<T, ErrorData>
    where
        F: Fn(rmcp::Peer<RoleClient>) -> Fut,
        Fut: Future<Output = Result<T, ServiceError>>,
    {
        let mut remote = self.remote.lock().await;
        let mut attempt = 0;
        loop {
            attempt += 1;
            if remote.as_ref().is_none_or(RunningService::is_closed) {
                let forward = Forward {
                    downstream: Arc::clone(&self.downstream),
                };
                *remote = Some(connect(&self.dir, self.headers(), forward).await?);
            }
            let Some(peer) = remote.as_ref().map(|running| running.peer().clone()) else {
                return Err(ErrorData::internal_error(NOT_RUNNING, None));
            };
            let error = match f(peer).await {
                Ok(value) => return Ok(value),
                Err(ServiceError::McpError(error)) => return Err(error),
                Err(error) => error,
            };
            tracing::debug!(%error, attempt, "the MCP connection to Varve failed");
            if let Some(stale) = remote.take() {
                let _ = stale.cancel().await;
            }
            let safe = idempotent || never_ran(&error);
            if safe && attempt < 2 {
                continue;
            }
            return Err(ErrorData::internal_error(
                if safe {
                    NOT_RUNNING.to_string()
                } else {
                    format!(
                        "Lost the connection to Varve during the call ({error}): Varve is not \
                         running any more, or it restarted. The call may or may not have been \
                         carried out; check with a get_ tool before you try again."
                    )
                },
                None,
            ));
        }
    }
}

/// Connects to the server named in [`ENDPOINT_FILE`] with the token, once
/// the server proved it is Varve.
async fn connect(
    dir: &Path,
    headers: std::collections::HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
    forward: Forward,
) -> Result<Remote, ErrorData> {
    let not_running = || ErrorData::internal_error(NOT_RUNNING, None);
    let url = std::fs::read_to_string(dir.join(ENDPOINT_FILE)).map_err(|_| not_running())?;
    let url = url.trim().to_string();
    let token = read_token(dir).ok().flatten().ok_or_else(not_running)?;
    let client =
        http_client().map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    verify_identity(&client, &url, &token).await?;
    let transport = StreamableHttpClientTransport::with_client(
        client,
        StreamableHttpClientTransportConfig::with_uri(url)
            .auth_header(token)
            .custom_headers(headers),
    );
    forward.serve(transport).await.map_err(|error| {
        tracing::debug!(%error, "could not connect to Varve's MCP server");
        not_running()
    })
}

/// Checks that the server at `url` holds `token`, without sending it.
async fn verify_identity(
    client: &reqwest::Client,
    url: &str,
    token: &str,
) -> Result<(), ErrorData> {
    match check_identity(client, url, token).await {
        Identity::Varve => Ok(()),
        Identity::Nothing => Err(ErrorData::internal_error(NOT_RUNNING, None)),
        Identity::NotVarve => Err(ErrorData::internal_error(
            format!(
                "Another program answers at {url}, not Varve (it does not know the token), so the \
                 token was not sent. Open Varve, or pick another port in Settings > Local MCP server."
            ),
            None,
        )),
    }
}

/// Whether `error` means the request never ran: the server refused the
/// token (it was replaced) or nothing listened. Such a request can be sent
/// again on a new connection without doing anything twice.
fn never_ran(error: &ServiceError) -> bool {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    let ServiceError::TransportSend(error) = error else {
        return false;
    };
    match error
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()
    {
        Some(StreamableHttpError::AuthRequired(_)) => true,
        Some(StreamableHttpError::Client(error)) => error.is_connect(),
        _ => false,
    }
}

impl ServerHandler for Bridge {
    fn supported_protocol_versions(
        &self,
    ) -> std::borrow::Cow<'static, [rmcp::model::ProtocolVersion]> {
        super::ask::session_protocols()
    }

    fn get_info(&self) -> ServerConfig {
        let mut implementation = Implementation::new("varve", env!("CARGO_PKG_VERSION"));
        implementation.title = Some("Varve".into());
        implementation.website_url = Some("https://getvarve.com".into());
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(implementation)
            .with_instructions(super::tools::INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.note_client(&context);
        self.with_remote(true, |peer| {
            let request = request.clone();
            async move { peer.list_tools(request).await }
        })
        .await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.note_client(&context);
        self.with_remote(false, |peer| {
            let request = request.clone();
            async move { peer.call_tool(request).await }
        })
        .await
        .map(Into::into)
    }
}

/// Serves the bridge on `transport` until the client hangs up.
///
/// # Errors
/// The client did not complete the handshake, or the stream failed.
pub async fn serve<T, E, A>(transport: T, dir: PathBuf) -> Result<(), Box<dyn std::error::Error>>
where
    T: rmcp::transport::IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    serve_project(transport, dir, None).await
}

/// [`serve`] for a client that works in `project` (an absolute folder).
///
/// # Errors
/// As [`serve`].
pub async fn serve_project<T, E, A>(
    transport: T,
    dir: PathBuf,
    project: Option<String>,
) -> Result<(), Box<dyn std::error::Error>>
where
    T: rmcp::transport::IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let bridge = Bridge::for_project(dir, project);
    let running = bridge.serve(transport).await?;
    running.waiting().await?;
    Ok(())
}

/// The data directory the app uses: [`crate::DATA_DIR_ENV`], or `Varve` in
/// the OS data directory (the same folder Tauri's `data_dir` gives the app).
fn data_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(crate::DATA_DIR_ENV) {
        return Some(PathBuf::from(dir));
    }
    dirs::data_dir().map(|base| base.join("Varve"))
}

/// `--project <folder>` (or `--project=<folder>`) from the arguments after
/// `mcp`, as an absolute path: a relative one is taken from the current
/// folder, which is the project when a client starts the bridge from the
/// project's own `.mcp.json`.
fn project_arg(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<Option<String>, String> {
    let mut project = None;
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy().into_owned();
        let value = if arg == "--project" {
            args.next()
                .map(|v| v.to_string_lossy().into_owned())
                .ok_or("--project needs a folder")?
        } else if let Some(value) = arg.strip_prefix("--project=") {
            value.to_string()
        } else {
            return Err(format!(
                "unknown argument {arg}; use `varve mcp [--project <folder>]`"
            ));
        };
        let path = PathBuf::from(&value);
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map_err(|e| format!("cannot read the current folder: {e}"))?
                .join(path)
        };
        project = Some(path.to_string_lossy().into_owned());
    }
    Ok(project)
}

/// Entry point of `varve mcp`. Logs go to stderr: stdout is the protocol.
pub fn main() -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_env("VARVE_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
    let project = match project_arg(std::env::args_os().skip(2)) {
        Ok(project) => project,
        Err(message) => {
            eprintln!("varve mcp: {message}");
            return ExitCode::FAILURE;
        }
    };
    let Some(dir) = data_dir() else {
        eprintln!(
            "varve mcp: cannot find the data directory; set {}",
            crate::DATA_DIR_ENV
        );
        return ExitCode::FAILURE;
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("varve mcp: {error}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(serve_project(
        rmcp::transport::io::stdio_pipes(),
        dir,
        project,
    )) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("varve mcp: {error}");
            ExitCode::FAILURE
        }
    }
}
