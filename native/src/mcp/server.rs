use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::channel::{mpsc, oneshot};
use rmcp::ErrorData;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, DiscoverResult, GetPromptRequestParams, GetPromptResponse, GetSkillRequestParams,
    GetSkillResult, Implementation, InitializeResult, ListPromptsResult, ListResourcesResult, ListSkillsResult, ListToolsResult, PaginatedRequestParams,
    ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::Value;

use super::{Call, prompts, skill, tools, url};

const INSTRUCTIONS: &str = "Filmlab is the raw photo editor open on this Mac; these tools drive it live, and each \
change is one undo step saved to the photo's XMP sidecar. Before editing, load skill://filmlab/develop/SKILL.md; if you \
can't read resources, call guide workflow. Edits answer with only the numbers that moved, so don't re-measure.";

// why: the tools, prompts and skill never change while Filmlab runs, so clients may keep them for an hour
const TTL_MS: u64 = 3_600_000;

const CALL_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone)]
struct Filmlab {
    calls: mpsc::UnboundedSender<Call>,
}

impl ServerHandler for Filmlab {
    fn get_info(&self) -> InitializeResult {
        let capabilities = ServerCapabilities::builder().enable_tools().enable_prompts().enable_resources().enable_skills().build();
        let mut info = InitializeResult::new(capabilities);
        info.server_info = Implementation::new("filmlab", env!("CARGO_PKG_VERSION"));
        info.instructions = Some(INSTRUCTIONS.into());
        info
    }

    async fn discover(&self, _: RequestContext<RoleServer>) -> Result<DiscoverResult, ErrorData> {
        Ok(DiscoverResult::from_server_info(self.supported_protocol_versions().into_owned(), self.get_info()).with_ttl_ms(TTL_MS).with_cache_scope(CacheScope::Public))
    }

    async fn list_tools(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools::definitions()).with_ttl_ms(TTL_MS).with_cache_scope(CacheScope::Public))
    }

    async fn list_prompts(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListPromptsResult, ErrorData> {
        Ok(ListPromptsResult::with_all_items(prompts::list()).with_ttl_ms(TTL_MS).with_cache_scope(CacheScope::Public))
    }

    async fn list_resources(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListResourcesResult, ErrorData> {
        Ok(skill::list_resources())
    }

    async fn read_resource(&self, request: ReadResourceRequestParams, _: RequestContext<RoleServer>) -> Result<ReadResourceResponse, ErrorData> {
        skill::read_resource(&request.uri).map(Into::into)
    }

    async fn list_skills(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListSkillsResult, ErrorData> {
        Ok(skill::list_skills())
    }

    async fn get_skill(&self, request: GetSkillRequestParams, _: RequestContext<RoleServer>) -> Result<GetSkillResult, ErrorData> {
        skill::get_skill(&request.uri)
    }

    async fn get_prompt(&self, request: GetPromptRequestParams, _: RequestContext<RoleServer>) -> Result<GetPromptResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        prompts::get(&request.name, &args).map(Into::into).ok_or_else(|| ErrorData::invalid_params(format!("unknown prompt {}", request.name), None))
    }

    async fn call_tool(&self, request: CallToolRequestParams, context: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        if !tools::exists(&name) {
            return Err(ErrorData::invalid_params(format!("unknown tool {name}"), None));
        }
        let args = request.arguments.map_or(Value::Object(Default::default()), Value::Object);
        let (reply, answer) = oneshot::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        // why: a request without client info reports rmcp's own default name, which isn't the agent
        let client = context.client_info().map(|i| i.title.clone().unwrap_or_else(|| i.name.clone())).filter(|n| n != "rmcp");
        self.calls.unbounded_send(Call { name, args, client, cancel: cancel.clone(), reply }).map_err(|_| ErrorData::internal_error("Filmlab is closing", None))?;
        let output = tokio::select! {
            _ = context.ct.cancelled() => {
                cancel.store(true, Ordering::Relaxed);
                return Err(ErrorData::internal_error("request cancelled", None));
            }
            res = tokio::time::timeout(CALL_TIMEOUT, answer) => match res {
                Ok(Ok(output)) => output,
                Ok(Err(_)) => {
                    cancel.store(true, Ordering::Relaxed);
                    return Err(ErrorData::internal_error("Filmlab dropped the call", None));
                }
                Err(_) => {
                    cancel.store(true, Ordering::Relaxed);
                    tools::Output::error(format!("timed out after {} s; the call may still finish and change the photo, so read status before repeating it, or send it again with the same request_id and retry: true", CALL_TIMEOUT.as_secs()))
                }
            },
        };
        let mut content = vec![ContentBlock::text(output.text)];
        content.extend(output.images.into_iter().map(|bytes| {
            use base64::Engine as _;
            let kind = if bytes.starts_with(b"\x89PNG") { "image/png" } else { "image/jpeg" };
            ContentBlock::image(base64::engine::general_purpose::STANDARD.encode(bytes), kind)
        }));
        Ok(if output.error { CallToolResult::error(content) } else { CallToolResult::success(content) }.into())
    }
}

fn write_discovery(port: u16) {
    let Some(home) = std::env::var_os("HOME") else { return };
    let dir = std::path::PathBuf::from(home).join("Library/Application Support/Filmlab");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("mcp.json"), discovery(port).to_string());
}

fn discovery(port: u16) -> Value {
    serde_json::json!({
        "url": url(port),
        "pid": std::process::id(),
        "version": env!("CARGO_PKG_VERSION"),
        "protocolVersions": [ProtocolVersion::V_2026_07_28.as_str(), ProtocolVersion::V_2025_11_25.as_str()],
    })
}

pub fn remove_discovery() {
    let Some(home) = std::env::var_os("HOME") else { return };
    let path = std::path::PathBuf::from(home).join("Library/Application Support/Filmlab/mcp.json");
    let _ = std::fs::remove_file(path);
}

// why: MCP's Streamable HTTP on loopback only, with Host and Origin checks against DNS rebinding; requests carrying any
// browser Origin are refused, since only local agents (which send none) should drive the editor
pub fn serve(
    port: u16,
    calls: mpsc::UnboundedSender<Call>,
    prev_done: Option<tokio::sync::oneshot::Receiver<()>>,
    shutdown: tokio::sync::oneshot::Receiver<()>,
    done: tokio::sync::oneshot::Sender<()>,
    is_current: impl Fn() -> bool + Send + 'static,
    on_status: impl Fn(super::ServerState) + Send + 'static,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("filmlab-mcp-io").enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            let msg = format!("unable to start runtime: {e}");
            eprintln!("mcp: {msg}");
            on_status(super::ServerState::Error(msg));
            let _ = done.send(());
            return;
        }
    };
    runtime.block_on(async move {
        if let Some(prev) = prev_done {
            let _ = prev.await;
        }
        if !is_current() {
            let _ = done.send(());
            return;
        }
        let config = StreamableHttpServerConfig::default().with_json_response(true).with_legacy_session_mode(false).enforce_origin_validation();
        let service = StreamableHttpService::new(move || Ok(Filmlab { calls: calls.clone() }), LocalSessionManager::default().into(), config);
        let router = axum::Router::new().nest_service("/mcp", service);
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => l,
            Err(e) => {
                let msg = format!("port {port}: {e}");
                eprintln!("mcp: unable to listen on 127.0.0.1:{port}: {e}");
                on_status(super::ServerState::Error(msg));
                let _ = done.send(());
                return;
            }
        };
        if !is_current() {
            drop(listener);
            let _ = done.send(());
            return;
        }
        write_discovery(port);
        eprintln!("mcp: serving {}", url(port));
        on_status(super::ServerState::Listening(port));
        let result = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown.await;
            })
            .await;
        if is_current() {
            remove_discovery();
        }
        if let Err(e) = result {
            let msg = e.to_string();
            eprintln!("mcp: the server stopped: {msg}");
            on_status(super::ServerState::Error(msg));
        }
        let _ = done.send(());
    });
}
