//! Model Context Protocol server exposing the CLI's session workflow as typed tools and resources.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use execute::{execute, Failure};
use miette::{IntoDiagnostic as _, Result, WrapErr as _};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, ContentBlock, Implementation, ListResourceTemplatesResult,
        ListResourcesResult, PaginatedRequestParams, ReadResourceRequestParams,
        ReadResourceResponse, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::stdio,
    ErrorData, RoleServer, ServiceExt as _,
};
use serde_json::{json, Value};
use std::{
    error::Error as StdError, ffi::OsString, os::unix::ffi::OsStringExt as _, path::PathBuf,
    process::ExitCode, result::Result as StdResult,
};
use termtrace_model::error::format_error_chain;
use termtrace_model::value::path_bytes::PathValue;
use tokio::runtime::Builder;
use tools::{
    AnalyzeInput, BundleInput, CompareInput, FrameInput, GcInput, Invocation, RestartInput,
    ScreenInput, ScreenshotInput, SendInput, StartInput, StatusInput, StopInput, Structure,
    WaitInput,
};

mod execute;
mod outputs;
mod resources;
mod tools;

const INSTRUCTIONS: &str = "Termtrace records terminal programs and lets you drive them. \
Call `start` to launch a program in a recorded terminal, `send` to type keys and wait for the \
screen to react, `screen` or `wait` to read it, and `stop` when done. A completed session can \
be relaunched with `restart`, and `gc` deletes old completed recordings. Sessions support \
`screenshot`, `frame`, `compare`, and completed sessions also support `analyze` and `bundle`. \
Sessions are shared with the `termtrace` CLI by name, and each one is also readable as \
`termtrace://sessions/{session}` resources. \
Use these tools instead of the `termtrace` CLI for everything they cover. \
`start` and `send` results include the new screen, so they need no follow-up `screen` call. \
Wait for the text you expect with `until` of kind `screen` instead of sleeping, and keep \
`timeout_ms` below the client's tool timeout. When `send` fails, follow its `retry` field and \
never resend input that already applied. To drive several sessions at once, send without \
`until`, then call `wait` on each session in parallel. Mutating `send` calls may be serialized \
by the MCP client.";

pub(in crate::cli) fn run_mcp() -> Result<ExitCode> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .into_diagnostic()?;
    return runtime.block_on(serve());
}

async fn serve() -> Result<ExitCode> {
    let service = Server::new()
        .serve(stdio())
        .await
        .into_diagnostic()
        .wrap_err("MCP initialization failed")?;

    service.waiting().await.into_diagnostic()?;

    return Ok(ExitCode::SUCCESS);
}

#[derive(Clone)]
struct Server {
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl Server {
    fn new() -> Self {
        return Self {
            tool_router: Self::tool_router(),
        };
    }

    #[tool(
        title = "Start session",
        description = "Launch a command in a new recorded background terminal session. Returns the session name to use in other tools.",
        output_schema = outputs::start(),
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn start(
        &self,
        Parameters(input): Parameters<StartInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(input.invocation(), &context).await;
    }

    #[tool(
        title = "Send input",
        description = "Send input to a live session, optionally wait for a condition and settle the screen. Returns full screen text by default. For several sessions, send without `until`, then call `wait` in parallel.",
        output_schema = outputs::send(),
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn send(
        &self,
        Parameters(input): Parameters<SendInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(input.invocation(), &context).await;
    }

    #[tool(
        title = "Read screen",
        description = "Read the latest presented screen of a session, or an earlier state.",
        output_schema = outputs::screen(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn screen(
        &self,
        Parameters(input): Parameters<ScreenInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(Ok(input.invocation()), &context).await;
    }

    #[tool(
        title = "Wait for condition",
        description = "Wait until a session's screen or output meets a condition, then return the screen. To drive several sessions, send without `until`, then run these read-only waits in parallel.",
        output_schema = outputs::wait(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn wait(
        &self,
        Parameters(input): Parameters<WaitInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(Ok(input.invocation()), &context).await;
    }

    #[tool(
        title = "Session status",
        description = "Show one session's status, or list all sessions.",
        output_schema = outputs::status(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn status(
        &self,
        Parameters(input): Parameters<StatusInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(Ok(input.invocation()), &context).await;
    }

    #[tool(
        title = "Stop session",
        description = "Stop a live session and wait until its recording is complete.",
        output_schema = outputs::stop(),
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn stop(
        &self,
        Parameters(input): Parameters<StopInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(Ok(input.invocation()), &context).await;
    }

    #[tool(
        title = "Restart session",
        description = "Relaunch a completed session's command in a new recorded terminal session with the same name, optionally overriding geometry, working directory, or terminal type.",
        output_schema = outputs::restart(),
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn restart(
        &self,
        Parameters(input): Parameters<RestartInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(Ok(input.invocation()), &context).await;
    }

    #[tool(
        title = "Delete old sessions",
        description = "Delete completed recordings that have no session name and are older than `older_than_days`, keeping the newest `keep_latest`. Deletes the recordings and their names permanently; there is no dry run.",
        output_schema = outputs::gc(),
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn gc(
        &self,
        Parameters(input): Parameters<GcInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(Ok(input.invocation()), &context).await;
    }

    #[tool(
        title = "Analyze recording",
        description = "Analyze a completed session: last-action triage, timeline, state diff, explain, diagnostics, integrity verification, or output text.",
        output_schema = outputs::analyze(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn analyze(
        &self,
        Parameters(input): Parameters<AnalyzeInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(input.invocation(), &context).await;
    }

    #[tool(
        title = "Capture screenshot",
        description = "Capture a PNG, SVG, or WebP screenshot of a live or completed session (optionally scaled, padded, cursor-hidden, or framed) and return the image.",
        output_schema = outputs::screenshot(),
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn screenshot(
        &self,
        Parameters(input): Parameters<ScreenshotInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(input.invocation(), &context).await;
    }

    #[tool(
        title = "Frame terminal capture",
        description = "Wrap a capture PNG or a live/completed session state in window chrome, title bar, padding, shadows, optional row highlight, and background, returning the rendered image.",
        output_schema = outputs::frame(),
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn frame(
        &self,
        Parameters(input): Parameters<FrameInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(input.invocation(), &context).await;
    }

    #[tool(
        title = "Compare terminal captures",
        description = "Render a before/after side-by-side or stacked comparison of two capture PNGs or two live/completed session states, returning the rendered image.",
        output_schema = outputs::compare(),
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn compare(
        &self,
        Parameters(input): Parameters<CompareInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(input.invocation(), &context).await;
    }

    #[tool(
        title = "Write evidence bundle",
        description = "Write an evidence bundle for a completed session.",
        output_schema = outputs::bundle(),
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn bundle(
        &self,
        Parameters(input): Parameters<BundleInput>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<CallToolResult, ErrorData> {
        return call(Ok(input.invocation()), &context).await;
    }
}

#[tool_handler(router = self.tool_router)]
impl rmcp::ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        return ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new("termtrace", env!("CARGO_PKG_VERSION")))
        .with_instructions(INSTRUCTIONS);
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> StdResult<ListResourcesResult, ErrorData> {
        return resources::list(&context).await;
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> StdResult<ListResourceTemplatesResult, ErrorData> {
        return Ok(resources::templates());
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> StdResult<ReadResourceResponse, ErrorData> {
        return resources::read(&request.uri, &context)
            .await
            .map(ReadResourceResponse::from);
    }
}

async fn call(
    invocation: StdResult<Invocation, String>,
    context: &RequestContext<RoleServer>,
) -> StdResult<CallToolResult, ErrorData> {
    let invocation = match invocation {
        Ok(invocation) => invocation,
        Err(message) => return Ok(error_result(&message)),
    };

    let completed = match execute(&invocation.arguments, context).await {
        Ok(completed) => completed,
        Err(Failure::Cancelled) => {
            return Err(ErrorData::internal_error("request cancelled", None));
        }
        Err(Failure::Unavailable(message)) => return Ok(error_result(&message)),
    };

    drop(invocation.environment);

    let text = String::from_utf8_lossy(&completed.stdout).into_owned();
    let Some(structured) = invocation
        .structure
        .parse(&completed.stdout, completed.succeeded)
    else {
        let message = if completed.stderr.is_empty() { text } else { completed.stderr };

        return Ok(error_result(&message));
    };

    let mut content = vec![ContentBlock::text(text)];
    if invocation.structure == Structure::Screenshot && completed.succeeded {
        match screenshot_image(&structured) {
            Ok((bytes, mime)) => content.push(ContentBlock::image(STANDARD.encode(bytes), mime)),
            Err(message) => return Ok(error_result(&message)),
        }
    }

    let mut result = if completed.succeeded {
        CallToolResult::success(content)
    } else {
        CallToolResult::error(content)
    };
    result.structured_content = Some(structured);
    return Ok(result);
}

fn error_result(message: &str) -> CallToolResult {
    let structured = json!({ "ok": false, "error": message });
    let mut result = CallToolResult::error(vec![ContentBlock::text(structured.to_string())]);
    result.structured_content = Some(structured);
    return result;
}

fn internal_error(error: &(dyn StdError + 'static)) -> ErrorData {
    return ErrorData::internal_error(format_error_chain(error), None);
}

fn screenshot_png(output: &Value) -> StdResult<Vec<u8>, String> {
    let (bytes, _) = screenshot_image(output)?;
    return Ok(bytes);
}

fn screenshot_image(output: &Value) -> StdResult<(Vec<u8>, &'static str), String> {
    let path = output
        .get("image")
        .or_else(|| return output.get("output"))
        .ok_or_else(|| return "image output has no `image` or `output` path".to_owned())?;
    let path: PathValue =
        serde_json::from_value(path.clone()).map_err(|error| return format_error_chain(&error))?;
    let path = PathBuf::from(OsString::from_vec(path.into_bytes().into_bytes()));
    let mime = match path.extension().and_then(|ext| return ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("webp") => "image/webp",
        Some(ext) if ext.eq_ignore_ascii_case("svg") => "image/svg+xml",
        _ => "image/png",
    };

    let bytes = fs_err::read(path).map_err(|error| return format_error_chain(&error))?;
    return Ok((bytes, mime));
}
