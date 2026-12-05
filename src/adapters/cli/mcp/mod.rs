//! Stdio MCP server that exposes CLI commands as tools.
//!
//! Each tool call runs the same command composition as `venmo --json <command>` without a
//! terminal, and returns the CLI's JSON envelope as the structured result.

use std::io;
use std::pin::{Pin, pin};
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, ServerInitializeError};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use serde_json::Value;
use tokio::sync::RwLock;

use super::args::{CLI_VERSION, Command};
use super::error::AppError;
use super::output::write_usage_failure;
use catalog::{ArgumentError, Catalog, Entry};

mod catalog;

#[cfg(test)]
mod tests;

/// The outcome of one tool call: the CLI's JSON success or failure envelope.
pub(super) struct ToolRun {
    pub(super) succeeded: bool,
    pub(super) envelope: Vec<u8>,
}

pub(super) type ToolFuture = Pin<Box<dyn Future<Output = ToolRun> + Send>>;

/// Runs a parsed command for a tool call. A function pointer keeps the server's future type
/// independent of the command composition that also starts the server.
pub(super) type ToolExecutor = fn(Command) -> ToolFuture;

const INSTRUCTIONS: &str = "Unofficial Venmo client. Each tool is one `venmo` CLI command with the same arguments, and returns that command's JSON envelope: {command, ok, data} on success or {command, ok: false, error: {code, category, message, exit_code, outcome}, context, partial_result} on failure.

Authentication happens only in a terminal. If a tool fails with error.code authentication_required or credential_error, ask the user to run `venmo auth login` in their own terminal. Never ask the user for their login identifier, password, v_id or device ID, bearer token, or SMS verification code.

Resolve exact usernames, IDs, amounts, funding sources, and visibility with read tools, and ask the user whenever more than one interpretation remains.

Tools that change Venmo state accept dry_run and yes. yes=true performs the change. dry_run=true validates the call and returns the exact plan without performing it; use it when a preview is wanted. The two cannot be combined. Without yes or dry_run the call is refused with error.outcome not_performed, because a tool call cannot ask for confirmation.

Never retry a failed mutation blindly. error.outcome is not_performed, partial, completed, or unknown. For unknown, check activity_list, requests_list, and the official Venmo app before doing anything else.

If Venmo requires SMS verification for a payment or request, the tool fails because it cannot prompt. Ask the user to run the same command in their own terminal.";

const UNREADABLE_RESULT: &str = "venmo did not produce a readable result for this call. If it was a mutation, verify its outcome with activity_list, requests_list, or the official Venmo app before retrying.";

struct VenmoServer {
    catalog: Catalog,
    execute: ToolExecutor,
    /// Each tool call holds a read guard so shutdown can wait for in-flight calls to finish
    /// rather than dropping a Venmo write partway through.
    calls: Arc<RwLock<()>>,
}

impl ServerHandler for VenmoServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("venmo", CLI_VERSION).with_title("Venmo CLI"))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.catalog.tools()))
    }

    /// Ignores client cancellation: a Venmo write that has started must run to completion so
    /// its outcome is never left unknown by the server itself.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let Some(entry) = self.catalog.find(&request.name) else {
            return Err(McpError::invalid_params(
                format!("unknown tool `{}`", request.name),
                None,
            ));
        };
        let command = match entry.command(request.arguments.as_ref()) {
            Ok(command) => command,
            Err(error) => return Ok(tool_result(argument_failure(entry, &error)).into()),
        };
        let _call = Arc::clone(&self.calls).read_owned().await;
        Ok(tool_result((self.execute)(command).await).into())
    }
}

fn tool_result(run: ToolRun) -> CallToolResult {
    match serde_json::from_slice::<Value>(&run.envelope) {
        Ok(envelope) if run.succeeded => CallToolResult::structured(envelope),
        Ok(envelope) => CallToolResult::structured_error(envelope),
        Err(_) => CallToolResult::error(vec![ContentBlock::text(UNREADABLE_RESULT)]),
    }
}

/// Reports refused tool arguments in the CLI's failure envelope, so callers handle them like any
/// other `usage_error`.
fn argument_failure(entry: &Entry, error: &ArgumentError) -> ToolRun {
    let mut envelope = Vec::new();
    if write_usage_failure(&mut envelope, &entry.command_name(), &error.to_string()).is_err() {
        envelope.clear();
    }
    ToolRun {
        succeeded: false,
        envelope,
    }
}

/// Serves tools over the process stdio streams until the client disconnects or the process
/// receives a shutdown signal, then waits for in-flight tool calls.
pub(super) async fn serve(execute: ToolExecutor) -> Result<(), AppError> {
    let mut shutdown = pin!(shutdown_signal().map_err(server_error)?);
    let calls = Arc::new(RwLock::new(()));
    let server = VenmoServer {
        catalog: Catalog::from_cli(),
        execute,
        calls: Arc::clone(&calls),
    };

    let running = tokio::select! {
        running = server.serve(rmcp::transport::stdio()) => {
            running.map_err(|error| server_error(initialization_failure(&error)))?
        }
        signal = &mut shutdown => return signal.map_err(server_error),
    };
    let cancel = running.cancellation_token();
    let mut waiting = pin!(running.waiting());
    let result = tokio::select! {
        quit = &mut waiting => quit.map(drop).map_err(server_error),
        signal = &mut shutdown => {
            cancel.cancel();
            let quit = waiting.await;
            signal.map_err(server_error).and(quit.map(drop).map_err(server_error))
        }
    };
    drop(calls.write().await);
    result
}

/// Describes a failed handshake without rmcp's own message, which can quote the client's
/// entire first message, including tool arguments such as payment notes.
fn initialization_failure(error: &ServerInitializeError) -> &'static str {
    match error {
        ServerInitializeError::ExpectedInitializeRequest(_) => {
            "the client sent another message before initializing the session"
        }
        ServerInitializeError::ConnectionClosed(_) => {
            "the client disconnected before initializing the session"
        }
        _ => "the session could not be initialized",
    }
}

fn server_error(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> AppError {
    AppError::McpServer {
        source: source.into(),
    }
}

#[cfg(unix)]
fn shutdown_signal() -> io::Result<impl Future<Output = io::Result<()>>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupts = signal(SignalKind::interrupt())?;
    let mut terminations = signal(SignalKind::terminate())?;
    let mut hangups = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = interrupts.recv() => {}
            _ = terminations.recv() => {}
            _ = hangups.recv() => {}
        }
        Ok(())
    })
}

#[cfg(not(unix))]
fn shutdown_signal() -> io::Result<impl Future<Output = io::Result<()>>> {
    Ok(tokio::signal::ctrl_c())
}
