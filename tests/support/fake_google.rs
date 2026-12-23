//! A fake Google for tests that exercise the Gmail, Drive and Calendar sources: the three
//! products' MCP servers, the REST APIs the sources called before them, and the token exchange.
//!
//! A `POST` to `/<product>mcp/mcp/v1`, where `CTX_GOOGLE_API_BASE` puts each product's server,
//! is a `tools/call` of that product's MCP server: the first [`McpRoute`] that names the product
//! and the tool, and whose argument predicate takes the call's arguments when it has one,
//! answers it, and every call is recorded ([`McpCall`]) for a test to assert. Any other request
//! is a REST route's: a path fragment the request line contains, and the reply it answers with.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use super::fake_http::{self, Recorded, Response};

#[derive(Default)]
struct Seen {
    /// The request lines the server answered, as `GET /path?query`.
    requests: Vec<String>,
    /// The bearer token of every request that carried one, in the order they arrived.
    bearers: Vec<String>,
    /// Every MCP `tools/call` the server answered, in the order they arrived.
    calls: Vec<McpCall>,
}

/// A fake Google: MCP routes answer the products' `tools/call`s by tool, and REST routes answer
/// any other request by a path fragment. A REST request no route matches is answered as Google
/// answers for something that does not exist, and a call no MCP route takes as an MCP server
/// answers a tool it does not have.
pub struct FakeGoogle {
    base: String,
    seen: Arc<Mutex<Seen>>,
}

/// One route: the path fragment it matches, and the status and body it answers with.
pub type Route = (&'static str, u16, String);

/// The access token [`FakeGoogle::start_mcp`]'s token route answers with.
pub const ACCESS_TOKEN: &str = "ya29.fake-google";

/// One answer of an MCP server to a `tools/call`, which the fake puts in a JSON-RPC response
/// with the request's id unless it is an HTTP answer of its own.
#[derive(Clone, Debug)]
pub enum McpReply {
    /// A complete result whose `structuredContent` is this value, with the same JSON as the text
    /// of its content, as Google's servers answer.
    Structured(Value),
    /// A complete result with this text as its only content and no `structuredContent`.
    Text(String),
    /// This value as the response's `result`, exactly.
    Result(Value),
    /// A complete error result (`isError`) whose content is `text`, with `_meta`'s
    /// `google.com/error` when one is given.
    ToolError {
        text: String,
        google_error: Option<Value>,
    },
    /// An `input_required` result asking a person's approval: `params.message` is this text,
    /// and the schema's `title` asks to allow the tool.
    InputRequired(String),
    /// A JSON-RPC error.
    RpcError {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    /// An HTTP answer with this status, these headers beside `Content-Type: application/json`,
    /// and this body, in no JSON-RPC response.
    Http {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    /// The JSON-RPC response of the reply inside as Server-Sent Events: a progress notification
    /// first, then the response, its pretty-printed JSON on several `data:` lines. An HTTP
    /// answer inside is answered as it is.
    Events(Box<Self>),
}

impl McpReply {
    /// An HTTP answer with `status` and `body`.
    #[must_use]
    pub fn http(status: u16, body: impl Into<String>) -> Self {
        Self::Http {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// This HTTP answer with one more header; any other reply unchanged.
    #[must_use]
    pub fn with_header(self, name: &str, value: &str) -> Self {
        match self {
            Self::Http {
                status,
                mut headers,
                body,
            } => {
                headers.push((name.to_owned(), value.to_owned()));
                Self::Http {
                    status,
                    headers,
                    body,
                }
            }
            other => other,
        }
    }

    /// This reply as Server-Sent Events.
    #[must_use]
    pub fn events(self) -> Self {
        Self::Events(Box::new(self))
    }

    /// An error result with `text` as its content and no `google.com/error`.
    #[must_use]
    pub fn tool_error(text: &str) -> Self {
        Self::ToolError {
            text: text.to_owned(),
            google_error: None,
        }
    }

    /// Google's refusal of a call because the credential spent `product`'s daily allowance: HTTP
    /// `429` with [`daily_limit_error`] as its `error`.
    #[must_use]
    pub fn daily_limit(product: &str) -> Self {
        Self::http(
            429,
            json!({"error": daily_limit_error(product)}).to_string(),
        )
    }
}

/// A Google error of a daily quota spent, in the form Google's APIs answer `RESOURCE_EXHAUSTED`:
/// a message that names the limit `Queries per day`, and an `ErrorInfo` whose `quota_limit`,
/// `quota_limit_name` and `quota_unit` name the day. The MCP servers' own wording of it has not
/// been seen; this is the form Google's quota errors take elsewhere.
#[must_use]
pub fn daily_limit_error(product: &str) -> Value {
    let service = format!("{product}mcp.googleapis.com");
    json!({
        "code": 429,
        "message": format!(
            "Quota exceeded for quota metric 'Queries' and limit 'Queries per day' of service \
             '{service}' for consumer 'project_number:000000000000'."
        ),
        "status": "RESOURCE_EXHAUSTED",
        "details": [{
            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
            "reason": "RATE_LIMIT_EXCEEDED",
            "domain": "googleapis.com",
            "metadata": {
                "service": service,
                "quota_metric": format!("{service}/queries"),
                "quota_limit": "QueriesPerDay",
                "quota_limit_name": "Queries per day",
                "quota_unit": "1/d/{project}",
                "consumer": "projects/000000000000"
            }
        }]
    })
}

/// A predicate the arguments of a call must meet.
type Arguments = Arc<dyn Fn(&Value) -> bool + Send + Sync>;

/// One MCP route: the product (`gmail`, `drive`, `calendar`) and tool it answers, the predicate
/// the call's arguments must meet when it has one, and its replies, which answer its calls in
/// order, the last one every call after it.
pub struct McpRoute {
    product: String,
    tool: String,
    matches: Option<Arguments>,
    replies: Vec<McpReply>,
    answered: usize,
}

impl McpRoute {
    /// Answers every call of `product`'s `tool` with `reply`.
    #[must_use]
    pub fn new(product: &str, tool: &str, reply: McpReply) -> Self {
        Self {
            product: product.to_owned(),
            tool: tool.to_owned(),
            matches: None,
            replies: vec![reply],
            answered: 0,
        }
    }

    /// This route, answering only the calls whose arguments `matches` takes.
    #[must_use]
    pub fn when(mut self, matches: impl Fn(&Value) -> bool + Send + Sync + 'static) -> Self {
        self.matches = Some(Arc::new(matches));
        self
    }

    /// This route, answering its next call with `reply` once every reply before it answered one.
    #[must_use]
    pub fn then(mut self, reply: McpReply) -> Self {
        self.replies.push(reply);
        self
    }

    fn takes(&self, product: &str, tool: &str, arguments: &Value) -> bool {
        self.product == product
            && self.tool == tool
            && self
                .matches
                .as_ref()
                .is_none_or(|matches| matches(arguments))
    }

    fn next_reply(&mut self) -> Option<McpReply> {
        let reply = self
            .replies
            .get(self.answered)
            .or_else(|| self.replies.last())
            .cloned();
        self.answered += 1;
        reply
    }
}

/// One `tools/call` the fake answered.
#[derive(Clone, Debug)]
pub struct McpCall {
    /// The product whose server was called: `gmail`, `drive` or `calendar`.
    pub product: String,
    pub tool: String,
    pub arguments: Value,
    /// The bearer token the request presented.
    pub bearer: Option<String>,
    /// The whole JSON-RPC request.
    pub request: Value,
    /// The request's headers, each name lowercased.
    pub headers: HashMap<String, String>,
}

impl FakeGoogle {
    /// Starts a server on loopback that answers the first route its request line contains with
    /// `200` and that route's JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when the loopback port cannot be bound.
    pub fn start(routes: Vec<(&'static str, Value)>) -> Result<Self> {
        Self::start_answering(
            routes
                .into_iter()
                .map(|(fragment, body)| (fragment, 200, body.to_string()))
                .collect(),
        )
    }

    /// Starts a server whose routes answer with their own status and body, which need not be
    /// JSON: a proxy in front of Google answers with its own page.
    ///
    /// # Errors
    ///
    /// Returns an error when the loopback port cannot be bound.
    pub fn start_answering(routes: Vec<Route>) -> Result<Self> {
        Self::start_with(routes, Vec::new())
    }

    /// Starts a server whose MCP routes answer the products' calls, and whose token route
    /// answers an `authorized_user` credential's exchange with [`ACCESS_TOKEN`].
    ///
    /// # Errors
    ///
    /// Returns an error when the loopback port cannot be bound.
    pub fn start_mcp(mcp: Vec<McpRoute>) -> Result<Self> {
        let token = json!({"access_token": ACCESS_TOKEN, "expires_in": 3599}).to_string();
        Self::start_with(vec![("/token", 200, token)], mcp)
    }

    /// Starts a server whose MCP routes answer the products' calls and whose REST routes answer
    /// every other request.
    ///
    /// # Errors
    ///
    /// Returns an error when the loopback port cannot be bound.
    pub fn start_with(rest: Vec<Route>, mcp: Vec<McpRoute>) -> Result<Self> {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let serving = Arc::clone(&seen);
        let mcp = Mutex::new(mcp);
        let address = fake_http::serve("the fake Google API", move |request, _| {
            route(&rest, &mcp, &serving, request)
        })?;
        Ok(Self {
            base: format!("http://127.0.0.1:{}", address.port()),
            seen,
        })
    }

    /// The base URL `CTX_GOOGLE_API_BASE` is pointed at.
    #[must_use]
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Every request the server has answered so far.
    ///
    /// # Errors
    ///
    /// Returns an error when the recording lock cannot be taken.
    pub fn requests(&self) -> Result<Vec<String>> {
        self.seen
            .lock()
            .map(|seen| seen.requests.clone())
            .map_err(|error| anyhow!("reading fake Google requests: {error}"))
    }

    /// The bearer token every request so far presented, which is what authenticates a call.
    ///
    /// # Errors
    ///
    /// Returns an error when the recording lock cannot be taken.
    pub fn bearers(&self) -> Result<Vec<String>> {
        self.seen
            .lock()
            .map(|seen| seen.bearers.clone())
            .map_err(|error| anyhow!("reading fake Google bearer tokens: {error}"))
    }

    /// Every MCP `tools/call` the server has answered so far, oldest first.
    ///
    /// # Errors
    ///
    /// Returns an error when the recording lock cannot be taken.
    pub fn mcp_calls(&self) -> Result<Vec<McpCall>> {
        self.seen
            .lock()
            .map(|seen| seen.calls.clone())
            .map_err(|error| anyhow!("reading fake Google MCP calls: {error}"))
    }

    /// Points ctx at this server with a bare access token.
    pub fn use_in_environment(&self, token: &str) {
        std::env::set_var("CTX_GOOGLE_API_BASE", &self.base);
        std::env::set_var("CTX_CREDENTIAL_GOOGLE", token);
    }
}

/// Removes the variables [`FakeGoogle::use_in_environment`] set.
pub fn clear_google_environment() {
    std::env::remove_var("CTX_GOOGLE_API_BASE");
    std::env::remove_var("CTX_CREDENTIAL_GOOGLE");
}

/// Records the request and its bearer token, and answers an MCP call by the MCP routes and any
/// other request with the first REST route whose fragment the request line contains.
fn route(
    rest: &[Route],
    mcp: &Mutex<Vec<McpRoute>>,
    seen: &Mutex<Seen>,
    request: &Recorded,
) -> Result<Response> {
    let line = format!("{} {}", request.method, request.target);
    let bearer = request
        .headers
        .get("authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(|bearer| bearer.trim().to_owned());
    {
        let mut seen = seen
            .lock()
            .map_err(|error| anyhow!("recording a fake Google request: {error}"))?;
        seen.requests.push(line.clone());
        if let Some(bearer) = &bearer {
            seen.bearers.push(bearer.clone());
        }
    }
    if let Some(product) = mcp_product(request) {
        return answer_mcp(product, bearer, mcp, seen, request);
    }
    let (status, body) = rest
        .iter()
        .find(|(fragment, _, _)| line.contains(fragment))
        .map_or_else(
            || (404, not_found(&format!("no route for {line}"))),
            |(_, status, body)| (*status, body.clone()),
        );
    Ok(Response::json(status, body))
}

/// The product whose MCP server `request` calls: `gmail` for `POST /gmailmcp/mcp/v1`.
fn mcp_product(request: &Recorded) -> Option<&str> {
    if request.method != "POST" {
        return None;
    }
    request
        .path
        .strip_prefix('/')?
        .strip_suffix("mcp/mcp/v1")
        .filter(|product| !product.is_empty() && !product.contains('/'))
}

/// Records the `tools/call` `request` of `product`'s server and answers it with the next reply
/// of the first route that takes it.
fn answer_mcp(
    product: &str,
    bearer: Option<String>,
    routes: &Mutex<Vec<McpRoute>>,
    seen: &Mutex<Seen>,
    request: &Recorded,
) -> Result<Response> {
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let tool = body
        .pointer("/params/name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let arguments = body
        .pointer("/params/arguments")
        .cloned()
        .unwrap_or(Value::Null);
    let reply = routes
        .lock()
        .map_err(|error| anyhow!("reading the fake MCP routes: {error}"))?
        .iter_mut()
        .find(|route| route.takes(product, &tool, &arguments))
        .and_then(McpRoute::next_reply);
    seen.lock()
        .map_err(|error| anyhow!("recording a fake MCP call: {error}"))?
        .calls
        .push(McpCall {
            product: product.to_owned(),
            tool: tool.clone(),
            arguments,
            bearer,
            request: body,
            headers: request.headers.clone(),
        });
    let reply = reply.unwrap_or_else(|| McpReply::RpcError {
        code: -32602,
        message: format!(
            "Unknown tool: the fake {product} MCP server has no route for {tool} with these \
             arguments"
        ),
        data: None,
    });
    Ok(respond(&reply, &id, &tool))
}

/// The HTTP answer of `reply` to the request `id` of `tool`.
fn respond(reply: &McpReply, id: &Value, tool: &str) -> Response {
    match reply {
        McpReply::Http {
            status,
            headers,
            body,
        } => headers.iter().fold(
            Response::json(*status, body.clone()),
            |response, (name, value)| response.header(name, value),
        ),
        McpReply::Events(inner) if matches!(**inner, McpReply::Http { .. }) => {
            respond(inner, id, tool)
        }
        McpReply::Events(inner) => {
            let progress = json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progressToken": id, "progress": 1}
            });
            let response =
                serde_json::to_string_pretty(&envelope(inner, id, tool)).unwrap_or_default();
            let data: Vec<String> = response
                .lines()
                .map(|line| format!("data: {line}"))
                .collect();
            let body = format!(
                ": the fake streams its answer\nevent: message\ndata: {progress}\n\nevent: message\n{}\n\n",
                data.join("\n")
            );
            Response {
                status: 200,
                headers: vec![("Content-Type".to_owned(), "text/event-stream".to_owned())],
                body: body.into_bytes(),
            }
        }
        _ => Response::json(200, envelope(reply, id, tool).to_string()),
    }
}

/// The JSON-RPC response of `reply` to the request `id` of `tool`.
fn envelope(reply: &McpReply, id: &Value, tool: &str) -> Value {
    let result = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
    match reply {
        McpReply::Structured(value) => result(json!({
            "resultType": "complete",
            "content": [{"type": "text", "text": value.to_string()}],
            "structuredContent": value,
            "isError": false
        })),
        McpReply::Text(text) => result(json!({
            "resultType": "complete",
            "content": [{"type": "text", "text": text}],
            "isError": false
        })),
        McpReply::Result(value) => result(value.clone()),
        McpReply::ToolError { text, google_error } => {
            let mut answer = json!({
                "resultType": "complete",
                "isError": true,
                "content": [{"type": "text", "text": text}]
            });
            if let (Some(error), Some(fields)) = (google_error, answer.as_object_mut()) {
                fields.insert("_meta".to_owned(), json!({"google.com/error": error}));
            }
            result(answer)
        }
        McpReply::InputRequired(message) => result(json!({
            "resultType": "input_required",
            "inputRequests": {"approval_choice": {
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": message,
                    "requestedSchema": {
                        "type": "object",
                        "required": ["approval_choice"],
                        "properties": {"approval_choice": {
                            "type": "string",
                            "title": format!("Allow ctx-memory to use {tool}?"),
                            "enum": ["ALLOW_ONCE", "DENY_ONCE"],
                            "enumNames": ["Allow once", "Don't allow"]
                        }}
                    }
                }
            }},
            "requestState": "{\"elicitationId\":\"fake\",\"requestBinding\":\"fake\"}"
        })),
        McpReply::RpcError {
            code,
            message,
            data,
        } => {
            let mut error = json!({"code": code, "message": message});
            if let (Some(data), Some(fields)) = (data, error.as_object_mut()) {
                fields.insert("data".to_owned(), data.clone());
            }
            json!({"jsonrpc": "2.0", "id": id, "error": error})
        }
        McpReply::Events(inner) => envelope(inner, id, tool),
        McpReply::Http { status, .. } => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32603,
                "message": format!("an HTTP {status} answer has no JSON-RPC response")
            }
        }),
    }
}

/// Google's answer for something that does not exist: `404` with the reason `notFound`, as Drive
/// documents it (developers.google.com/workspace/drive/api/guides/handle-errors#notfound) and
/// Gmail answers for a message the mailbox no longer holds.
#[must_use]
pub fn not_found(message: &str) -> String {
    json!({"error": {
        "code": 404,
        "errors": [{"domain": "global", "reason": "notFound", "message": message}],
        "message": message
    }})
    .to_string()
}
