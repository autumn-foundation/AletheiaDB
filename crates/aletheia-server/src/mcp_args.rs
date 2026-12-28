//! One argument shape for both MCP transports (Issue #4009).
//!
//! autumn derives a tool from its HTTP route, so it wraps the arguments: a
//! query string goes in `query`, a JSON body in `body`, and a path parameter is
//! a string named after the route's placeholder. The stdio server and the docs
//! use one flat object instead.
//!
//! [`McpArgsLayer`] sits between the security gate and autumn's `/mcp`
//! endpoint and translates in both directions:
//!
//! - **`tools/call`** (direct, or through `call_tool`): flat arguments are moved
//!   to where the route reads them. The wrapped shape is still accepted.
//! - **`tools/list`** and **`search_tools`**: each `inputSchema` is replaced by
//!   the stdio server's schema for that tool.
//!
//! A `tools/call` with an `as_of_*` argument that the tool does not take is
//! answered here with the stdio server's refusal (Issue #4045). So is a create
//! or update with any other argument that the tool does not take.
//!
//! The shapes come from [`all_routes`](crate::app::all_routes) and
//! [`AletheiaMcpServer::tool_input_schemas`], so a new tool needs no entry here.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::LazyLock;
use std::task::{Context, Poll};

use aletheiadb::mcp::AletheiaMcpServer;
use axum::body::Body;
use axum::http::header::CONTENT_LENGTH;
use axum::http::{Request, Response};
use axum::response::IntoResponse;
use serde_json::{Map, Value, json};

use crate::security::mcp_gate::{
    CALL_TOOL, MAX_MCP_REQUEST_BYTES, SEARCH_TOOL, mcp_payload_too_large_response,
};

/// JSON-RPC error code for invalid parameters.
const INVALID_PARAMS: i64 = -32602;

/// Where a route reads a tool's arguments, and how the tool describes them.
#[derive(Debug)]
struct ToolShape {
    /// The stdio server's `inputSchema`.
    schema: Value,
    /// Each path parameter: its documented argument name, then the route's name.
    path_params: Vec<(&'static str, &'static str)>,
    /// The key autumn reads the other arguments from: `query`, `body`, or none.
    wrapper: Option<&'static str>,
}

static SHAPES: LazyLock<HashMap<String, ToolShape>> = LazyLock::new(|| {
    let mut schemas: HashMap<_, _> = AletheiaMcpServer::tool_input_schemas()
        .into_iter()
        .collect();
    crate::app::all_routes()
        .into_iter()
        .filter(|route| route.api_doc.mcp_tool)
        .filter_map(|route| {
            let doc = route.api_doc;
            let schema = schemas.remove(doc.operation_id)?;
            let path_params = doc
                .path_params
                .iter()
                .map(|param| (documented_name(doc.path, param), *param))
                .collect();
            let wrapper = if doc.request_body.is_some() {
                Some("body")
            } else {
                doc.query_schema.is_some().then_some("query")
            };
            let shape = ToolShape {
                schema: Value::Object(schema),
                path_params,
                wrapper,
            };
            Some((doc.operation_id.to_owned(), shape))
        })
        .collect()
});

/// The documented argument name of a path parameter. Routes such as
/// `/nodes/{id}` say `id` where the tools say `node_id` or `edge_id`.
fn documented_name(path: &str, param: &'static str) -> &'static str {
    match param {
        "id" if path.starts_with("/nodes/") => "node_id",
        "id" if path.starts_with("/edges/") => "edge_id",
        _ => param,
    }
}

impl ToolShape {
    fn is_cursorable(&self) -> bool {
        self.schema["properties"].get("cursor").is_some()
    }

    /// Move flat `args` to where the route reads them.
    ///
    /// # Errors
    ///
    /// Returns the reason when an argument is missing or given twice.
    fn route_arguments(&self, mut args: Map<String, Value>) -> Result<Map<String, Value>, String> {
        let mut routed = Map::new();
        for &(name, param) in &self.path_params {
            let documented = args.remove(name);
            let value = match (documented, args.remove(param)) {
                (Some(_), Some(_)) => return Err(format!("`{name}` is also given as `{param}`")),
                (Some(value), None) | (None, Some(value)) => Some(value),
                (None, None) => None,
            };
            routed.insert(param.to_owned(), value.unwrap_or(Value::Null));
        }

        // The wrapped shape: lift its fields, so both shapes take one path.
        if let Some(wrapper) = self.wrapper
            && args.get(wrapper).is_some_and(Value::is_object)
            && let Some(Value::Object(nested)) = args.remove(wrapper)
        {
            for (key, value) in nested {
                if args.contains_key(&key) {
                    return Err(format!("`{key}` is also given in `{wrapper}`"));
                }
                args.insert(key, value);
            }
        }

        for &(name, param) in &self.path_params {
            if routed[param].is_null() {
                // A cursor token carries the scan's node id and supersedes the
                // path, so any id fills the path.
                if self.is_cursorable() && args.get("cursor").is_some_and(Value::is_string) {
                    routed.insert(param.to_owned(), json!(0));
                } else {
                    return Err(format!("missing required argument `{name}`"));
                }
            }
        }

        if let Some(wrapper) = self.wrapper {
            if wrapper == "query" {
                fit_query_string(&mut args);
            }
            routed.insert(wrapper.to_owned(), Value::Object(args));
        }
        Ok(routed)
    }
}

/// Adjust the two arguments that a query string cannot carry as they are.
fn fit_query_string(args: &mut Map<String, Value>) {
    // `30` and `"30"` are different property values, and a query string has
    // only the second.
    if let Some(value) = args.get("property_value")
        && !value.is_string()
        && !value.is_null()
    {
        let text = value.to_string();
        args.remove("property_value");
        args.insert("property_value_json".to_owned(), Value::String(text));
    }
    // autumn refuses an empty array. Here it means the same as no argument.
    if args
        .get("priority_properties")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        args.remove("priority_properties");
    }
}

/// What to do with a request, and with its response.
enum Plan {
    /// Forward the request bytes as they are.
    Forward,
    /// Forward this frame in place of the request.
    Rewrite(Value),
    /// Forward the request, then replace the schemas in its response.
    Describe,
    /// Answer with this JSON-RPC response.
    Refuse(Value),
}

fn plan(bytes: &[u8]) -> Plan {
    let Ok(frame) = serde_json::from_slice::<Value>(bytes) else {
        return Plan::Forward;
    };
    if let Some(batch) = frame.as_array() {
        // The gate refuses a batch with a `tools/call`.
        let lists = batch.iter().any(|f| f["method"] == "tools/list");
        return if lists { Plan::Describe } else { Plan::Forward };
    }
    match frame["method"].as_str() {
        Some("tools/list") => Plan::Describe,
        Some("tools/call") => plan_call(frame),
        _ => Plan::Forward,
    }
}

/// Answer a call with a tool error, like the stdio server.
fn refuse_in_band(id: &Value, text: &str) -> Plan {
    Plan::Refuse(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "isError": true,
        },
    }))
}

fn plan_call(mut frame: Value) -> Plan {
    let id = frame["id"].clone();
    let outer = &mut frame["params"];
    let call = match outer["name"].as_str() {
        Some(SEARCH_TOOL) => return Plan::Describe,
        Some(CALL_TOOL) => &mut outer["arguments"],
        _ => outer,
    };
    let Some(shape) = call["name"].as_str().and_then(|name| SHAPES.get(name)) else {
        return Plan::Forward;
    };
    // Most routes have no field for an `as_of_*` key, so it would be dropped
    // and the caller would read current state as history (Issue #4045).
    let refusal = call["name"].as_str().and_then(|name| {
        let args = &call["arguments"];
        [args, &args["query"], &args["body"]]
            .into_iter()
            .find_map(|args| AletheiaMcpServer::unsupported_as_of(name, args))
    });
    if let Some(text) = refusal
        && (id.is_string() || id.is_number())
    {
        return refuse_in_band(&id, &text);
    }
    let args = match call.get_mut("arguments") {
        None => Map::new(),
        Some(Value::Object(args)) => std::mem::take(args),
        // autumn refuses arguments that are not an object.
        Some(_) => return Plan::Forward,
    };
    match shape.route_arguments(args) {
        Ok(routed) => {
            // The body is flat here, whichever shape the caller sent.
            let refusal = call["name"].as_str().and_then(|name| {
                AletheiaMcpServer::unknown_write_argument(name, routed.get("body")?)
            });
            if let Some(text) = refusal
                && (id.is_string() || id.is_number())
            {
                return refuse_in_band(&id, &text);
            }
            call["arguments"] = Value::Object(routed);
            Plan::Rewrite(frame)
        }
        Err(message) => match id {
            Value::String(_) | Value::Number(_) => Plan::Refuse(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": INVALID_PARAMS, "message": message },
            })),
            // A notification gets no answer. autumn handles it.
            _ => Plan::Forward,
        },
    }
}

/// Replace each `inputSchema` in a `tools/list` or `search_tools` response, or
/// in a batch of them.
fn describe(message: &mut Value) {
    if let Some(batch) = message.as_array_mut() {
        batch.iter_mut().for_each(describe);
        return;
    }
    let Some(result) = message.get_mut("result") else {
        return;
    };
    if let Some(tools) = result.get_mut("tools") {
        describe_tools(tools);
    }
    if let Some(found) = result.get_mut("structuredContent") {
        if let Some(tools) = found.get_mut("tools") {
            describe_tools(tools);
        }
        // `search_tools` gives the same JSON as text.
        let text = found.to_string();
        if let Some(content) = result.pointer_mut("/content/0/text") {
            *content = Value::String(text);
        }
    }
}

fn describe_tools(tools: &mut Value) {
    for tool in tools.as_array_mut().into_iter().flatten() {
        let shape = tool["name"].as_str().and_then(|name| SHAPES.get(name));
        if let (Some(shape), Some(schema)) = (shape, tool.get_mut("inputSchema")) {
            *schema = shape.schema.clone();
        }
    }
}

/// Tower layer that gives `/mcp` the stdio argument shape. See the
/// [module docs](self).
#[derive(Clone, Copy, Debug, Default)]
pub struct McpArgsLayer;

impl<S> tower::Layer<S> for McpArgsLayer {
    type Service = McpArgsService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        McpArgsService { inner }
    }
}

/// The tower [`Service`](tower::Service) produced by [`McpArgsLayer`].
#[derive(Clone, Debug)]
pub struct McpArgsService<S> {
    inner: S,
}

impl<S> tower::Service<Request<Body>> for McpArgsService<S>
where
    S: tower::Service<Request<Body>, Response = Response<Body>, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        // Drive the service that `poll_ready` made ready, not the clone.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);

        Box::pin(async move {
            let (mut parts, body) = req.into_parts();
            let Ok(bytes) = axum::body::to_bytes(body, MAX_MCP_REQUEST_BYTES).await else {
                return Ok(mcp_payload_too_large_response());
            };
            let (body, describes) = match plan(&bytes) {
                Plan::Forward => (Body::from(bytes), false),
                Plan::Describe => (Body::from(bytes), true),
                Plan::Rewrite(frame) => {
                    parts.headers.remove(CONTENT_LENGTH);
                    (Body::from(frame.to_string()), false)
                }
                Plan::Refuse(error) => return Ok(axum::Json(error).into_response()),
            };
            let response = inner.call(Request::from_parts(parts, body)).await?;
            if describes {
                Ok(describe_response(response).await)
            } else {
                Ok(response)
            }
        })
    }
}

/// Apply [`describe`] to a buffered JSON response.
async fn describe_response(response: Response<Body>) -> Response<Body> {
    let (mut parts, body) = response.into_parts();
    // The server builds this body from its own catalog, so it needs no cap.
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return aletheiadb::http::AletheiaHttpError::Internal(error.to_string())
                .into_response();
        }
    };
    let Ok(mut message) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    describe(&mut message);
    parts.headers.remove(CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(message.to_string()))
}

#[cfg(test)]
mod tests;
