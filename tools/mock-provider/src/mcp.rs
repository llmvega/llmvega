//! A small MCP server at `/mcp`, for testing the gateway's MCP gateway: tools that echo, add, fail,
//! take their time, and report the credentials they were sent.

use std::{sync::Arc, time::Duration};

use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, JsonObject,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};

#[derive(Clone, Default)]
pub struct MockMcp;

fn schema(v: Value) -> Arc<JsonObject> {
    Arc::new(v.as_object().cloned().unwrap_or_default())
}

fn tools() -> Vec<Tool> {
    vec![
        Tool::new(
            "echo",
            "Answers with the text it is given",
            schema(json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]})),
        ),
        Tool::new(
            "add",
            "Adds two numbers",
            schema(
                json!({"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}, "required": ["a", "b"]}),
            ),
        ),
        Tool::new("whoami", "Says which credentials it was sent", schema(json!({"type": "object", "properties": {}}))),
        Tool::new("fail", "Always fails", schema(json!({"type": "object", "properties": {}}))),
        Tool::new(
            "slow",
            "Answers after `ms` milliseconds",
            schema(json!({"type": "object", "properties": {"ms": {"type": "integer"}}})),
        ),
    ]
}

impl ServerHandler for MockMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("mock-mcp", "1.0.0"))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let text = |s: String| Ok(CallToolResult::success(vec![ContentBlock::text(s)]).into());
        match request.name.as_ref() {
            "echo" => text(args.get("text").and_then(Value::as_str).unwrap_or_default().to_string()),
            "add" => {
                let n = |k: &str| args.get(k).and_then(Value::as_f64).unwrap_or(0.0);
                let sum = n("a") + n("b");
                let mut result = CallToolResult::success(vec![ContentBlock::text(sum.to_string())]);
                result.structured_content = Some(json!({"sum": sum}));
                Ok(result.into())
            }
            "whoami" => {
                let parts = context.extensions.get::<axum::http::request::Parts>();
                let header = |name: &str| {
                    parts.and_then(|p| p.headers.get(name)).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
                };
                text(json!({"authorization": header("authorization"), "x-tenant": header("x-tenant")}).to_string())
            }
            "fail" => Ok(CallToolResult::error(vec![ContentBlock::text("it failed, as asked")]).into()),
            "slow" => {
                let ms = args.get("ms").and_then(Value::as_u64).unwrap_or(1000);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                text("done".into())
            }
            other => Err(ErrorData::invalid_params(format!("no tool is named `{other}`"), None)),
        }
    }
}

/// The MCP server as a service to mount at `/mcp`.
pub fn service() -> StreamableHttpService<MockMcp, LocalSessionManager> {
    let mut config = StreamableHttpServerConfig::default().disable_allowed_hosts();
    config.sse_keep_alive = None;
    StreamableHttpService::new(|| Ok(MockMcp), Arc::new(LocalSessionManager::default()), config)
}
