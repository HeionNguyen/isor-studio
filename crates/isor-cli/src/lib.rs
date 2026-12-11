//! Stateless Unix-domain-socket CLI client library for shell-first ACP Studio Crew agents.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use isor_protocol::{CrewRole, McpToolId};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation, Tool,
};
use rmcp::service::{RoleClient, RunningService, ServiceError, ServiceExt};
use serde_json::{Map, Value, json};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

/// Exit code returned for valid commands.
pub const EXIT_OK: u8 = 0;
/// Exit code returned for general runtime, transport, or tool execution failures.
pub const EXIT_RUNTIME_ERROR: u8 = 1;
/// Exit code returned for CLI usage or argument validation failures.
pub const EXIT_USAGE_ERROR: u8 = 2;
/// Exit code returned when a role permission check rejects a tool invocation.
pub const EXIT_PERMISSION_DENIED: u8 = 3;

const MCP_PERMISSION_DENIED_CODE: &str = "PERMISSION_DENIED";

/// Typed error surface for `isor-cli` parsing, Unix-socket transport, and MCP tool execution.
#[derive(Debug, Error)]
pub enum CliError {
    #[error("missing session socket path: pass `--socket <PATH>` or set `ISOR_SESSION_SOCKET`")]
    MissingSocket,

    #[error(
        "socket path '{}' is a directory; pass `--role <ROLE>` or set `ISOR_CREW_ROLE` to resolve `<role>.sock`",
        dir.display()
    )]
    MissingRoleForSocketDir { dir: PathBuf },

    #[error("invalid JSON `--args` for tool '{tool_name}': {reason}")]
    InvalidArguments { tool_name: String, reason: String },

    #[error("failed to connect to session Unix socket '{}': {source}", path.display())]
    SocketConnect {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("MCP client handshake failed on '{}': {reason}", path.display())]
    Handshake { path: PathBuf, reason: String },

    #[error("permission denied for {role} on '{target}': {reason}")]
    PermissionDenied {
        role: CrewRole,
        target: String,
        reason: String,
    },

    #[error("MCP JSON-RPC error ({code}): {message}")]
    McpRpc {
        code: i32,
        message: String,
        data: Option<Value>,
    },

    #[error("MCP transport error: {0}")]
    McpTransport(String),

    #[error("tool '{tool_name}' failed: {message}")]
    ToolExecution {
        tool_name: String,
        message: String,
        payload: Value,
    },

    #[error("failed to serialize CLI output: {0}")]
    Serialization(String),
}

impl CliError {
    /// Maps this error into a deterministic non-zero process exit status code.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::MissingSocket
            | Self::MissingRoleForSocketDir { .. }
            | Self::InvalidArguments { .. } => EXIT_USAGE_ERROR,
            Self::PermissionDenied { .. } => EXIT_PERMISSION_DENIED,
            Self::McpRpc { message, data, .. } => {
                let is_perm = data
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(Value::as_str)
                    == Some(MCP_PERMISSION_DENIED_CODE)
                    || message.to_ascii_lowercase().contains("permission denied");
                if is_perm {
                    EXIT_PERMISSION_DENIED
                } else {
                    EXIT_RUNTIME_ERROR
                }
            }
            Self::SocketConnect { .. }
            | Self::Handshake { .. }
            | Self::McpTransport(_)
            | Self::ToolExecution { .. }
            | Self::Serialization(_) => EXIT_RUNTIME_ERROR,
        }
    }

    /// Encodes this error as a deterministic JSON value for `--json` failure output.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        match self {
            Self::ToolExecution { payload, .. } => payload.clone(),
            Self::McpRpc {
                code,
                message,
                data,
            } => json!({
                "error": {
                    "code": code,
                    "data": data,
                    "message": message,
                }
            }),
            Self::PermissionDenied {
                role,
                target,
                reason,
            } => json!({
                "error": {
                    "code": MCP_PERMISSION_DENIED_CODE,
                    "message": reason,
                    "role": role.as_str(),
                    "target": target,
                }
            }),
            other => json!({
                "error": {
                    "message": other.to_string(),
                }
            }),
        }
    }
}

/// Parses a Studio Crew role identifier (`producer`, `composer`, `sound`, `mixer`, with optional `@`).
pub fn parse_crew_role(raw: &str) -> Result<CrewRole, String> {
    CrewRole::parse_role(raw).map_err(|err| err.to_string())
}

/// Command-line interface definition for `isor-cli`.
#[derive(Clone, Debug, PartialEq, Eq, Parser)]
#[command(
    name = "isor-cli",
    version,
    about = "Stateless Unix-domain-socket MCP CLI client for ISOR Studio Crew"
)]
pub struct Cli {
    /// Path to the active session Unix domain socket (or runtime socket directory).
    #[arg(long, env = "ISOR_SESSION_SOCKET", global = true)]
    pub socket: Option<PathBuf>,

    /// Studio Crew role scoping available MCP tools and write permissions.
    #[arg(
        long,
        env = "ISOR_CREW_ROLE",
        value_parser = parse_crew_role,
        global = true
    )]
    pub role: Option<CrewRole>,

    /// Emit deterministic machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    /// Subcommand to execute against the connected MCP session.
    #[command(subcommand)]
    pub command: Commands,
}

/// Subcommands supported by `isor-cli`.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum Commands {
    /// List all MCP tools exposed to the connected Studio Crew role.
    #[command(name = "list-tools")]
    ListTools,

    /// Invoke an MCP tool by wire name with optional JSON object arguments.
    #[command(name = "call")]
    Call(CallArgs),

    /// Bidirectionally bridge raw MCP JSON-RPC frames between stdio and the session Unix socket.
    #[command(name = "mcp-stdio")]
    McpStdio,
}

/// Arguments for `isor-cli call <tool_name> [--args <json>]`.
#[derive(Clone, Debug, PartialEq, Eq, Args)]
pub struct CallArgs {
    /// Wire name of the MCP tool (for example `session.inspect_range`).
    pub tool_name: String,

    /// JSON object string of tool input parameters (defaults to `{}` when omitted).
    #[arg(long)]
    pub args: Option<String>,
}

impl Cli {
    /// Resolves the target Unix domain socket file path from `--socket` / `ISOR_SESSION_SOCKET`.
    pub fn resolve_socket_path(&self) -> Result<PathBuf, CliError> {
        let Some(ref raw_path) = self.socket else {
            return Err(CliError::MissingSocket);
        };
        if raw_path.as_os_str().is_empty() {
            return Err(CliError::MissingSocket);
        }
        if raw_path.is_dir() {
            let Some(role) = self.role else {
                return Err(CliError::MissingRoleForSocketDir {
                    dir: raw_path.clone(),
                });
            };
            return Ok(raw_path.join(format!("{}.sock", role.as_str())));
        }
        Ok(raw_path.clone())
    }
}

/// Parses an optional JSON `--args` string into an MCP tool argument object (`Map<String, Value>`).
pub fn parse_tool_args_object(
    tool_name: &str,
    raw_args: Option<&str>,
) -> Result<Map<String, Value>, CliError> {
    let Some(raw) = raw_args else {
        return Ok(Map::new());
    };
    let parsed: Value = serde_json::from_str(raw).map_err(|err| CliError::InvalidArguments {
        tool_name: tool_name.to_owned(),
        reason: err.to_string(),
    })?;
    match parsed {
        Value::Object(map) => Ok(map),
        other => Err(CliError::InvalidArguments {
            tool_name: tool_name.to_owned(),
            reason: format!(
                "expected a JSON object (`{{...}}`), got {}",
                json_kind_label(&other)
            ),
        }),
    }
}

/// Bidirectionally copies raw MCP JSON-RPC frames between `input`/`output` (such as
/// `tokio::io::stdin()` and `tokio::io::stdout()`) and a connected [`UnixStream`] until EOF.
pub async fn bridge_mcp_stream<R, W>(
    stream: UnixStream,
    mut input: R,
    mut output: W,
) -> Result<(), CliError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut sock_read, mut sock_write) = stream.into_split();

    let client_to_socket = async {
        let mut buf = [0_u8; 16 * 1024];
        loop {
            let n = input
                .read(&mut buf)
                .await
                .map_err(|err| CliError::McpTransport(format!("stdio read error: {err}")))?;
            if n == 0 {
                break;
            }
            sock_write
                .write_all(&buf[..n])
                .await
                .map_err(|err| CliError::McpTransport(format!("socket write error: {err}")))?;
            sock_write
                .flush()
                .await
                .map_err(|err| CliError::McpTransport(format!("socket flush error: {err}")))?;
        }
        let _ = sock_write.shutdown().await;
        Ok::<(), CliError>(())
    };

    let socket_to_client = async {
        let mut buf = [0_u8; 16 * 1024];
        loop {
            let n = sock_read
                .read(&mut buf)
                .await
                .map_err(|err| CliError::McpTransport(format!("socket read error: {err}")))?;
            if n == 0 {
                break;
            }
            if let Err(err) = output.write_all(&buf[..n]).await {
                if err.kind() == std::io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(CliError::McpTransport(format!("stdio write error: {err}")));
            }
            if let Err(err) = output.flush().await {
                if err.kind() == std::io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(CliError::McpTransport(format!("stdio flush error: {err}")));
            }
        }
        if let Err(err) = output.flush().await
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(CliError::McpTransport(format!("stdio flush error: {err}")));
        }
        Ok::<(), CliError>(())
    };

    tokio::pin!(client_to_socket);
    tokio::pin!(socket_to_client);

    tokio::select! {
        c2s_res = &mut client_to_socket => {
            c2s_res?;
            socket_to_client.await?;
        }
        s2c_res = &mut socket_to_client => {
            s2c_res?;
        }
    }

    Ok(())
}

/// Connects to the Unix-socket MCP server, executes `cli.command`, formats deterministic output,
/// and cancels the `rmcp` client cleanly on every exit path.
pub async fn execute_cli(cli: &Cli) -> Result<String, CliError> {
    let pre_parsed_args = match &cli.command {
        Commands::ListTools | Commands::McpStdio => None,
        Commands::Call(call_args) => Some(parse_tool_args_object(
            &call_args.tool_name,
            call_args.args.as_deref(),
        )?),
    };

    let socket_path = cli.resolve_socket_path()?;
    let stream =
        UnixStream::connect(&socket_path)
            .await
            .map_err(|source| CliError::SocketConnect {
                path: socket_path.clone(),
                source,
            })?;

    if matches!(cli.command, Commands::McpStdio) {
        bridge_mcp_stream(stream, tokio::io::stdin(), tokio::io::stdout()).await?;
        return Ok(String::new());
    }

    let client_cfg = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("isor-cli", env!("CARGO_PKG_VERSION")),
    );
    let client = client_cfg
        .serve(stream)
        .await
        .map_err(|err| CliError::Handshake {
            path: socket_path.clone(),
            reason: err.to_string(),
        })?;

    // Unconditionally cancel the RunningService on every post-connect exit path before returning.
    let command_result = run_connected_command(&client, cli, pre_parsed_args).await;
    let cancel_result = client.cancel().await;

    let rendered_output = command_result?;
    cancel_result.map_err(|err| {
        CliError::McpTransport(format!("failed to close MCP client session cleanly: {err}"))
    })?;

    Ok(rendered_output)
}

/// Runs `isor-cli` end-to-end from raw CLI arguments, writing deterministic output to `stdout` /
/// `stderr` and returning the process exit code without terminating the host process.
pub async fn run_cli_with_io<I, T, Out, ErrOut>(
    args: I,
    stdout: &mut Out,
    stderr: &mut ErrOut,
) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
    Out: Write,
    ErrOut: Write,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(parsed) => parsed,
        Err(clap_err) => {
            if clap_err.use_stderr() {
                let _ = write!(stderr, "{clap_err}");
                return EXIT_USAGE_ERROR;
            }
            let _ = write!(stdout, "{clap_err}");
            return EXIT_OK;
        }
    };

    let is_mcp_stdio = matches!(cli.command, Commands::McpStdio);
    match execute_cli(&cli).await {
        Ok(output) => {
            if !is_mcp_stdio {
                if writeln!(stdout, "{output}").is_err() {
                    return EXIT_RUNTIME_ERROR;
                }
                let _ = stdout.flush();
            }
            EXIT_OK
        }
        Err(err) => {
            let code = err.exit_code();
            let _ = writeln!(stderr, "error: {err}");
            let _ = stderr.flush();
            if cli.json
                && !is_mcp_stdio
                && let Ok(json_err) = serde_json::to_string_pretty(&err.to_json_value())
            {
                let _ = writeln!(stdout, "{json_err}");
                let _ = stdout.flush();
            }
            code
        }
    }
}

async fn run_connected_command(
    client: &RunningService<RoleClient, ClientConfig>,
    cli: &Cli,
    pre_parsed_args: Option<Map<String, Value>>,
) -> Result<String, CliError> {
    let server_role = detect_server_authoritative_role(client);
    if let (Some(cli_role), Some(srv_role)) = (cli.role, server_role)
        && cli_role != srv_role
    {
        return Err(CliError::PermissionDenied {
            role: cli_role,
            target: format!("isor-mcp-{}", srv_role.as_str()),
            reason: format!(
                "requested role {} does not match socket role {}",
                cli_role.mention_tag(),
                srv_role.mention_tag()
            ),
        });
    }

    match &cli.command {
        Commands::ListTools => {
            let mut tools = client
                .peer()
                .list_all_tools()
                .await
                .map_err(map_service_error)?;

            if server_role.is_none()
                && let Some(cli_role) = cli.role
            {
                tools.retain(|tool| {
                    McpToolId::from_wire_name(tool.name.as_ref())
                        .is_none_or(|id| id.is_allowed_for(cli_role))
                });
            }

            format_tools_output(&tools, cli.json)
        }
        Commands::Call(call_args) => {
            if server_role.is_none()
                && let Some(cli_role) = cli.role
                && let Some(tool_id) = McpToolId::from_wire_name(&call_args.tool_name)
                && !tool_id.is_allowed_for(cli_role)
            {
                return Err(CliError::PermissionDenied {
                    role: cli_role,
                    target: call_args.tool_name.clone(),
                    reason: format!(
                        "permission denied: role {} is not permitted to invoke '{}'",
                        cli_role.mention_tag(),
                        tool_id.as_str()
                    ),
                });
            }

            let args_map = pre_parsed_args.unwrap_or_default();
            let params =
                CallToolRequestParams::new(call_args.tool_name.clone()).with_arguments(args_map);
            let result = client.call_tool(params).await.map_err(map_service_error)?;

            if result.is_error == Some(true) {
                return Err(build_tool_execution_error(&call_args.tool_name, &result));
            }

            format_call_result_output(&call_args.tool_name, &result, cli.json)
        }
        Commands::McpStdio => Ok(String::new()),
    }
}

fn detect_server_authoritative_role(
    client: &RunningService<RoleClient, ClientConfig>,
) -> Option<CrewRole> {
    let info = client.peer().peer_info()?;
    let srv = info.server_info.as_ref()?;
    let suffix = srv.name.strip_prefix("isor-mcp-")?;
    CrewRole::parse_role(suffix).ok()
}

fn map_service_error(err: ServiceError) -> CliError {
    match err {
        ServiceError::McpError(err_data) => CliError::McpRpc {
            code: err_data.code.0,
            message: err_data.message.into_owned(),
            data: err_data.data,
        },
        other => CliError::McpTransport(other.to_string()),
    }
}

fn build_tool_execution_error(tool_name: &str, result: &CallToolResult) -> CliError {
    let payload = if let Some(ref structured) = result.structured_content {
        structured.clone()
    } else {
        serde_json::to_value(result).unwrap_or_else(|_| json!({ "is_error": true }))
    };

    let message = extract_error_summary(&payload, result);
    CliError::ToolExecution {
        tool_name: tool_name.to_owned(),
        message,
        payload,
    }
}

fn extract_error_summary(payload: &Value, result: &CallToolResult) -> String {
    if let Some(msg) = payload.get("message").and_then(Value::as_str) {
        return msg.to_owned();
    }
    if let Some(msg) = payload
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
    {
        return msg.to_owned();
    }
    let text_lines = collect_text_blocks(result);
    if !text_lines.is_empty() {
        return text_lines.join("; ");
    }
    serde_json::to_string(payload).unwrap_or_else(|_| "tool returned is_error=true".to_owned())
}

fn collect_text_blocks(result: &CallToolResult) -> Vec<String> {
    let mut texts = Vec::new();
    for block in &result.content {
        if let Some(text_content) = block.as_text() {
            texts.push(text_content.text.clone());
        }
    }
    texts
}

fn format_tools_output(tools: &[Tool], as_json: bool) -> Result<String, CliError> {
    if as_json {
        return serde_json::to_string_pretty(tools)
            .map_err(|err| CliError::Serialization(err.to_string()));
    }
    if tools.is_empty() {
        return Ok("No tools available.".to_owned());
    }
    let mut lines = Vec::with_capacity(tools.len());
    for tool in tools {
        let mode = if tool
            .annotations
            .as_ref()
            .and_then(|ann| ann.read_only_hint)
            .unwrap_or(false)
        {
            "read-only"
        } else {
            "write"
        };
        let description = tool.description.as_deref().unwrap_or("");
        lines.push(format!("{}\t[{}]\t{}", tool.name, mode, description));
    }
    Ok(lines.join("\n"))
}

fn format_call_result_output(
    tool_name: &str,
    result: &CallToolResult,
    as_json: bool,
) -> Result<String, CliError> {
    if as_json {
        if let Some(ref structured) = result.structured_content {
            return serde_json::to_string_pretty(structured)
                .map_err(|err| CliError::Serialization(err.to_string()));
        }
        return serde_json::to_string_pretty(result)
            .map_err(|err| CliError::Serialization(err.to_string()));
    }

    if let Some(ref structured) = result.structured_content {
        return format_human_value(tool_name, structured);
    }

    let text_blocks = collect_text_blocks(result);
    if !text_blocks.is_empty() {
        return Ok(text_blocks.join("\n"));
    }

    serde_json::to_string_pretty(result).map_err(|err| CliError::Serialization(err.to_string()))
}

fn format_human_value(tool_name: &str, value: &Value) -> Result<String, CliError> {
    match value {
        Value::Object(map) => {
            let mut lines = Vec::with_capacity(map.len() + 1);
            lines.push(format!("tool: {tool_name}"));
            for (key, val) in map {
                let rendered = match val {
                    Value::String(s) => s.clone(),
                    Value::Null => "null".to_owned(),
                    Value::Bool(b) => b.to_string(),
                    Value::Number(n) => n.to_string(),
                    Value::Array(_) | Value::Object(_) => serde_json::to_string(val)
                        .map_err(|err| CliError::Serialization(err.to_string()))?,
                };
                lines.push(format!("{key}: {rendered}"));
            }
            Ok(lines.join("\n"))
        }
        Value::String(s) => Ok(s.clone()),
        other => serde_json::to_string_pretty(other)
            .map_err(|err| CliError::Serialization(err.to_string())),
    }
}

const fn json_kind_label(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
