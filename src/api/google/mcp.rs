//! Google's Gmail, Drive and Calendar MCP servers, called with the signed-in user's credential.
//!
//! Each product has its own server, and a call of one of its tools is one JSON-RPC 2.0
//! `tools/call` POST over stateless Streamable HTTP, as Google's MCP guide asks of a client that
//! is not an SDK: six headers on every request, the call's method and tool among them, and the
//! protocol version, the client's name and its capabilities in the request's own `_meta`, since
//! the server keeps no session. The answer is JSON or Server-Sent Events. ctx declares that it
//! takes forms (`elicitation.form`), which Google requires before it serves a tool that may ask a
//! person for approval, but it answers no prompt: a call Google pauses for approval
//! (`input_required`) fails, naming the tool and Google's question.
//!
//! Each request is counted before it is sent ([`super::usage`]), and an answer that says the
//! credential spent the product's daily allowance is never sent again: it is marked for the
//! Pacific date, and every later call of that credential and product fails with [`DailyLimit`]
//! before it sends anything, until the Pacific date changes.

use std::cell::Cell;

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, NaiveDate, Utc};
use reqwest::StatusCode;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use super::usage::Usage;
use super::{
    base_override, cached_token, error_message, refresh_form, with_retries, Refusal, CREDENTIAL,
};
use crate::api::client;
use crate::credentials::{self, Secret};

/// The MCP protocol version Google's servers speak, sent in a header and in each request.
const PROTOCOL_VERSION: &str = "2026-07-28";
/// What a request takes back: JSON, or the JSON-RPC response as Server-Sent Events.
const ACCEPT: &str = "application/json, text/event-stream";
/// The JSON-RPC method of a tool's call, in the request's body and its `Mcp-Method` header.
const TOOLS_CALL: &str = "tools/call";
/// The name the requests give their client, which Google writes into an approval question.
const CLIENT_NAME: &str = "ctx-memory";
/// Google's words for a failure on its side, which it can answer as an error result that names no
/// `google.com/error`, and the HTTP status each stands for.
const SERVER_FAILURES: [(&str, u16); 3] = [
    ("Internal error encountered.", 500),
    ("The service is currently unavailable.", 503),
    ("Deadline expired before operation could complete.", 504),
];
/// What a `search_threads` call costs of the daily allowance; every other tool ctx calls costs 1.
const SEARCH_THREADS_COST: u64 = 10;

/// A product whose MCP server ctx reads.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Product {
    Gmail,
    Drive,
    Calendar,
}

impl Product {
    /// Its name in the usage store and in `ctx status`: `gmail`, `drive` or `calendar`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Gmail => "gmail",
            Self::Drive => "drive",
            Self::Calendar => "calendar",
        }
    }

    /// The first label of its server's host, `<prefix>.googleapis.com`, and its path under
    /// `CTX_GOOGLE_API_BASE`: `gmailmcp`, `drivemcp` or `calendarmcp`.
    #[must_use]
    pub const fn host_prefix(self) -> &'static str {
        match self {
            Self::Gmail => "gmailmcp",
            Self::Drive => "drivemcp",
            Self::Calendar => "calendarmcp",
        }
    }

    /// Its name as Google writes it, for an error a person reads.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Gmail => "Gmail",
            Self::Drive => "Drive",
            Self::Calendar => "Calendar",
        }
    }

    /// Its server's endpoint: `https://<prefix>.googleapis.com/mcp/v1`, or with
    /// `CTX_GOOGLE_API_BASE` set, `<base>/<prefix>/mcp/v1`, so a test server tells the products
    /// apart by path.
    fn url(self) -> String {
        base_override().map_or_else(
            || format!("https://{}.googleapis.com/mcp/v1", self.host_prefix()),
            |base| self.url_under(&base),
        )
    }

    /// Its endpoint under the base `base`.
    fn url_under(self, base: &str) -> String {
        format!(
            "{}/{}/mcp/v1",
            base.trim_end_matches('/'),
            self.host_prefix()
        )
    }
}

/// The Pacific date (`America/Los_Angeles`) of `now`, by which Google turns over a daily
/// allowance.
#[must_use]
pub fn pacific_date(now: DateTime<Utc>) -> NaiveDate {
    now.with_timezone(&chrono_tz::America::Los_Angeles)
        .date_naive()
}

/// Google answered that the credential spent a product's daily allowance of MCP requests. The
/// mark stands in the usage store for the Pacific date, so every later call of that credential
/// and product fails with this until the date changes, before it sends anything.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DailyLimit {
    pub product: Product,
    /// The Pacific date the limit was reached on.
    pub date: NaiveDate,
    /// The source whose call was refused.
    pub source: String,
    /// Google's own words.
    pub message: String,
}

impl std::fmt::Display for DailyLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Google's daily limit of {} MCP requests for this credential was reached on {} \
             (Pacific); {} is not read again until the Pacific date changes: {}",
            self.product.title(),
            self.date,
            self.source,
            self.message
        )
    }
}

impl std::error::Error for DailyLimit {}

/// A tool's error result (`isError`): Google ran the call and refused it, in the words of its
/// `content` and, where the server gives it, the structured error of `_meta["google.com/error"]`.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolError {
    /// The tool that was called.
    pub tool: String,
    /// The text of the result's content, its items joined by newlines.
    pub text: String,
    /// `_meta["google.com/error"]`, when the server gives it: `code`, `message`, `status` and
    /// `details`.
    pub error: Option<Value>,
}

impl ToolError {
    /// The error of `result`, an `isError` result of `tool`.
    fn of(tool: &str, mut result: Value) -> Self {
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        Self {
            tool: tool.to_owned(),
            text,
            error: result
                .get_mut("_meta")
                .and_then(|meta| meta.get_mut("google.com/error"))
                .map(Value::take),
        }
    }

    /// The HTTP status code `google.com/error` names, such as `403` or `404`.
    #[must_use]
    pub fn code(&self) -> Option<i64> {
        self.error.as_ref()?.get("code")?.as_i64()
    }

    /// The status `google.com/error` names, such as `NOT_FOUND`.
    #[must_use]
    pub fn status(&self) -> Option<&str> {
        self.error.as_ref()?.get("status")?.as_str()
    }

    /// The reason of the first `ErrorInfo` in `google.com/error`, such as `UserDeniedAction`.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        details(self.error.as_ref()?).find_map(|detail| detail.get("reason")?.as_str())
    }

    /// Google's message: `google.com/error`'s, or the content's text when it gives none.
    #[must_use]
    pub fn message(&self) -> &str {
        self.error
            .as_ref()
            .and_then(|error| error.get("message")?.as_str())
            .filter(|message| !message.trim().is_empty())
            .unwrap_or(&self.text)
    }

    /// This error as a refusal of what was asked for itself: its code, `0` when Google names none,
    /// and its message.
    fn refusal(&self) -> Refusal {
        Refusal {
            status: self
                .code()
                .and_then(|code| u16::try_from(code).ok())
                .unwrap_or_default(),
            message: self.message().to_owned(),
        }
    }

    /// Google's words, when this error says the daily allowance is spent.
    fn daily_limit(&self) -> Option<String> {
        let errors: Vec<&Value> = self.error.iter().collect();
        daily_limit(None, &errors, &[&self.text]).then(|| self.message().to_owned())
    }

    /// The HTTP status this error stands for when it is about the moment and not about what was
    /// asked, so the same call can succeed a little later: a quota of a minute (`429`) or a
    /// failure on Google's side (`5xx`).
    fn passing(&self) -> Option<StatusCode> {
        if self.daily_limit().is_some() {
            return None;
        }
        let words = || {
            SERVER_FAILURES
                .iter()
                .find(|(words, _)| self.text.trim() == *words)
                .map(|(_, status)| *status)
        };
        self.code()
            .map_or_else(words, |code| u16::try_from(code).ok())
            .and_then(|code| StatusCode::from_u16(code).ok())
            .filter(|status| *status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Google's {} answered an error: {}",
            self.tool, self.text
        )?;
        if let Some(error) = &self.error {
            write!(formatter, " (google.com/error {error})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ToolError {}

/// What the clock reads, which a test moves.
type Clock = Box<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// An authenticated client of one product's MCP server, which counts each request it sends.
pub struct Mcp {
    product: Product,
    url: String,
    token: String,
    /// The credential's fingerprint ([`fingerprint`]), by which its requests are counted.
    fingerprint: String,
    usage: Usage,
    now: Clock,
    /// The JSON-RPC id of the next request.
    next_id: Cell<u64>,
    transient_retries: client::RetryRun,
}

impl Mcp {
    /// A client of `product`'s server with the `google` credential, counting its requests in
    /// `usage`.
    ///
    /// # Errors
    ///
    /// Returns an error when no credential is configured or it cannot be exchanged for an
    /// access token.
    pub fn load(product: Product, usage: Usage) -> Result<Self> {
        let credential = credentials::load(CREDENTIAL)?;
        let fingerprint = fingerprint(&credential)?;
        let token = cached_token(&credential)?;
        Ok(Self::connected(
            product,
            product.url(),
            token,
            fingerprint,
            usage,
            Box::new(Utc::now),
        ))
    }

    fn connected(
        product: Product,
        url: String,
        token: String,
        fingerprint: String,
        usage: Usage,
        now: Clock,
    ) -> Self {
        Self {
            product,
            url,
            token,
            fingerprint,
            usage,
            now,
            next_id: Cell::new(1),
            transient_retries: client::RetryRun::new(),
        }
    }

    /// A client of `product`'s server under the test server `base`, as `CTX_GOOGLE_API_BASE`
    /// names it, with the access token `token`, counting as the credential `fingerprint` in
    /// `usage`, on the clock `now`.
    #[cfg(test)]
    pub(crate) fn for_test(
        product: Product,
        base: &str,
        token: &str,
        fingerprint: &str,
        usage: Usage,
        now: impl Fn() -> DateTime<Utc> + Send + Sync + 'static,
    ) -> Self {
        Self::connected(
            product,
            product.url_under(base),
            token.to_owned(),
            fingerprint.to_owned(),
            usage,
            Box::new(now),
        )
    }

    /// Calls `tool` with `arguments`, answering its result: `structuredContent`, or the JSON of
    /// the text of its first content item (`{}` when it is empty, which Google says means no
    /// items).
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails after the retries Google's quota and server
    /// errors allow; when Google answers an HTTP error, a JSON-RPC error, a request for a
    /// person's approval, or an error result ([`ToolError`], which the error carries by type);
    /// when it answers no response to the request; and with [`DailyLimit`] when the credential
    /// spent the product's daily allowance, now or earlier on this Pacific date.
    pub fn call(&self, tool: &str, arguments: Value) -> Result<Value> {
        self.exchange(tool, arguments)?.map_err(anyhow::Error::new)
    }

    /// [`Self::call`], answering as a [`Refusal`] an error result that `refused` says is about
    /// what was asked for itself, such as a file Drive will not give.
    ///
    /// # Errors
    ///
    /// Returns an error as [`Self::call`] does, but for the error results `refused` takes.
    pub fn call_unless_refused(
        &self,
        tool: &str,
        arguments: Value,
        refused: impl Fn(&ToolError) -> bool,
    ) -> Result<std::result::Result<Value, Refusal>> {
        match self.exchange(tool, arguments)? {
            Ok(result) => Ok(Ok(result)),
            Err(error) if refused(&error) => Ok(Err(error.refusal())),
            Err(error) => Err(anyhow::Error::new(error)),
        }
    }

    /// Calls `tool` for every page of a listing, collecting the `items_key` items of each: each
    /// page after the first asks with `pageToken` set to the `nextPageToken` of the page before.
    ///
    /// # Errors
    ///
    /// Returns an error when a page fails, as [`Self::call`] says, when Google repeats a page
    /// token, or when `arguments` is not a JSON object, which a page token can be added to.
    pub fn pages(&self, tool: &str, arguments: Value, items_key: &str) -> Result<Vec<Value>> {
        pages_with(tool, arguments, items_key, |arguments| {
            self.call(tool, arguments)
        })
    }

    /// Sends one `tools/call` of `tool`, counting each attempt before it goes, and answers its
    /// result or its error result.
    fn exchange(
        &self,
        tool: &str,
        arguments: Value,
    ) -> Result<std::result::Result<Value, ToolError>> {
        let date = pacific_date((self.now)());
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1));
        let request = request(id, tool, arguments);
        // Google's servers refuse a request whose `Mcp-Method` and `Mcp-Name` headers are missing
        // or do not name the JSON-RPC method and the tool of its body (`-32020`, "Header missing"
        // or "Header mismatch"), as the protocol version of 2026-07-28 has a server do.
        let headers = [
            ("Accept", ACCEPT.to_owned()),
            ("MCP-Protocol-Version", PROTOCOL_VERSION.to_owned()),
            ("Mcp-Method", TOOLS_CALL.to_owned()),
            ("Mcp-Name", tool.to_owned()),
        ];
        let title = self.product.title();
        // Whether the last answer is an error result that only stands for its status.
        let stands_for = Cell::new(false);
        let (status, body) = with_retries(
            &self.transient_retries,
            |deadline| {
                if let Some(limit) =
                    self.usage
                        .charge(&self.fingerprint, self.product, date, cost(tool))?
                {
                    return Err(anyhow::Error::new(self.limit(date, limit)));
                }
                let answer = client::post_read_json_answer(
                    &self.url,
                    &self.token,
                    &request,
                    &headers,
                    deadline,
                )
                .with_context(|| format!("calling Google's {title} MCP tool {tool}"))?;
                // A refusal of the day's allowance is final, whatever its status: it is not
                // sent again until the Pacific date changes. A tool's error result comes in a
                // `200`; one that is about the moment is sent again as the status it stands for,
                // and is still the tool's error result once no attempt is left.
                stands_for.set(false);
                if let (status, headers, Ok(body)) = answer {
                    if status.is_success() {
                        let passing = passing_failure(tool, &body, id);
                        stands_for.set(passing.is_some());
                        return Ok((passing.unwrap_or(status), headers, Ok(body)));
                    }
                    if let Some(message) = http_daily_limit(status.as_u16(), &body) {
                        return Err(self.reached(date, message));
                    }
                    return Ok((status, headers, Ok(body)));
                }
                Ok(answer)
            },
            std::thread::sleep,
        )?;
        if !(200..300).contains(&status) && !stands_for.get() {
            // Google answers a refusal such as a token it does not take (`401`) with a JSON-RPC
            // error result in the body, whose words are its first content item's text.
            let words = body
                .pointer("/result/content/0/text")
                .and_then(Value::as_str)
                .map_or_else(|| error_message(&body), str::to_owned);
            bail!("Google's {title} MCP server answered {tool} with {status}: {words}");
        }
        let mut response = response_to(body, id).ok_or_else(|| {
            anyhow!("Google's {title} MCP server answered {tool} with no response to request {id}")
        })?;
        if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
            if let Some(message) = rpc_daily_limit(error) {
                return Err(self.reached(date, message));
            }
            bail!(
                "Google's {title} MCP server refused {tool}: JSON-RPC error {}: {}",
                error.get("code").unwrap_or(&Value::Null),
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message")
            );
        }
        let result = response
            .get_mut("result")
            .map(Value::take)
            .ok_or_else(|| anyhow!("Google's {title} MCP server answered {tool} with no result"))?;
        if result.get("resultType").and_then(Value::as_str) == Some("input_required") {
            bail!(
                "Google asked for a person's approval of {tool}, and ctx answers no prompt: {}",
                question(&result)
            );
        }
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let error = ToolError::of(tool, result);
            if let Some(message) = error.daily_limit() {
                return Err(self.reached(date, message));
            }
            return Ok(Err(error));
        }
        content(tool, result).map(Ok)
    }

    /// The daily limit Google stated in `message`, reached on the Pacific date `date`.
    fn limit(&self, date: NaiveDate, message: String) -> DailyLimit {
        DailyLimit {
            product: self.product,
            date,
            source: self.usage.source().to_owned(),
            message,
        }
    }

    /// Marks the daily limit Google stated in `message` for the Pacific date `date`, and answers
    /// it as the call's error; a mark that cannot be written is said under it.
    fn reached(&self, date: NaiveDate, message: String) -> anyhow::Error {
        let marked = self
            .usage
            .mark(&self.fingerprint, self.product, date, &message);
        let limit = self.limit(date, message);
        match marked {
            Ok(()) => anyhow::Error::new(limit),
            Err(error) => error.context(limit),
        }
    }
}

/// The fingerprint of `credential` its requests are counted by: the first 12 hexadecimal digits
/// of the SHA-256 of its `client_id`, a newline and its `refresh_token` for an `authorized_user`
/// JSON, or of the trimmed value of a bare access token. It names the credential without holding
/// it.
///
/// # Errors
///
/// Returns an error when the credential is empty, or JSON that is not an `authorized_user`.
pub(super) fn fingerprint(credential: &Secret) -> Result<String> {
    let mut digest = Sha256::new();
    match refresh_form(credential)? {
        Some(form) => {
            let field = |name: &str| {
                form.iter()
                    .find(|(key, _)| *key == name)
                    .map_or("", |(_, value)| value.as_str())
            };
            digest.update(field("client_id"));
            digest.update(b"\n");
            digest.update(field("refresh_token"));
        }
        None => digest.update(credential.expose().trim()),
    }
    Ok(format!("{:x}", digest.finalize())
        .chars()
        .take(12)
        .collect())
}

/// What one call of `tool` costs of the daily allowance.
fn cost(tool: &str) -> u64 {
    if tool == "search_threads" {
        SEARCH_THREADS_COST
    } else {
        1
    }
}

/// The JSON-RPC request of one call of `tool` with `arguments`, with the `_meta` Google's servers
/// need on every request.
fn request(id: u64, tool: &str, arguments: Value) -> Value {
    let mut request = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": TOOLS_CALL,
        "params": {
            "name": tool,
            "arguments": null,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientInfo": {
                    "name": CLIENT_NAME,
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}},
            },
        },
    });
    if let Some(slot) = request.pointer_mut("/params/arguments") {
        *slot = arguments;
    }
    request
}

/// The response to the request `id` in `body`: the JSON answer itself, or one of the messages of
/// an event stream or a batch. A notification or a request of the server's is none, and an error
/// whose id is null, which JSON-RPC answers when it could not read the request's, is the
/// response.
fn response_to(body: Value, id: u64) -> Option<Value> {
    let messages = match body {
        Value::Array(messages) => messages,
        message => vec![message],
    };
    messages.into_iter().find(|message| responds(message, id))
}

/// Whether `message` is the response to the request `id`, as [`response_to`] says.
fn responds(message: &Value, id: u64) -> bool {
    let answered = message.get("id");
    message.get("method").is_none()
        && (answered.and_then(Value::as_u64) == Some(id)
            || (answered.is_none_or(Value::is_null) && message.get("error").is_some()))
}

/// The status that the error result of `tool` in `body`, the answer to the request `id`, stands
/// for when it is about the moment ([`ToolError::passing`]).
fn passing_failure(tool: &str, body: &Value, id: u64) -> Option<StatusCode> {
    let messages = match body {
        Value::Array(messages) => messages.as_slice(),
        message => std::slice::from_ref(message),
    };
    let result = messages
        .iter()
        .find(|message| responds(message, id))?
        .get("result")?;
    if result.get("isError").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    ToolError::of(tool, result.clone()).passing()
}

/// What a complete `result` of `tool` answers: its `structuredContent`, or the JSON of the text
/// of its first content item, `{}` when that is empty.
fn content(tool: &str, mut result: Value) -> Result<Value> {
    if let Some(structured) = result
        .get_mut("structuredContent")
        .map(Value::take)
        .filter(|structured| !structured.is_null())
    {
        return Ok(structured);
    }
    let text = result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(text).with_context(|| {
        let excerpt: String = text.chars().take(200).collect();
        format!("Google's {tool} answered text that is not JSON: {excerpt}")
    })
}

/// The question of an `input_required` result: each input request's `params.message`, or the
/// `title` of the property its schema asks for when it has no message.
fn question(result: &Value) -> String {
    let asked: Vec<&str> = result
        .get("inputRequests")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(serde_json::Map::values)
        .filter_map(|asked| {
            let params = asked.get("params")?;
            params
                .get("message")
                .and_then(Value::as_str)
                .filter(|message| !message.trim().is_empty())
                .or_else(|| {
                    params
                        .pointer("/requestedSchema/properties")?
                        .as_object()?
                        .values()
                        .find_map(|property| property.get("title")?.as_str())
                })
        })
        .collect();
    if asked.is_empty() {
        "Google gave no question".to_owned()
    } else {
        asked.join("; ")
    }
}

/// [`Mcp::pages`], with `page` answering each page's arguments.
fn pages_with(
    tool: &str,
    mut arguments: Value,
    items_key: &str,
    mut page: impl FnMut(Value) -> Result<Value>,
) -> Result<Vec<Value>> {
    let mut items = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    loop {
        let mut answer = page(arguments.clone())?;
        if let Some(Value::Array(listed)) = answer.get_mut(items_key).map(Value::take) {
            items.extend(listed);
        }
        let Some(next) = answer
            .get("nextPageToken")
            .and_then(Value::as_str)
            .filter(|next| !next.is_empty())
        else {
            return Ok(items);
        };
        if seen.iter().any(|token| token == next) {
            bail!("Google's {tool} repeated page token {next:?}");
        }
        seen.push(next.to_owned());
        arguments
            .as_object_mut()
            .ok_or_else(|| {
                anyhow!("the arguments of {tool} are not a JSON object, which a page token needs")
            })?
            .insert("pageToken".to_owned(), Value::String(next.to_owned()));
    }
}

/// Google's words, when an HTTP refusal with the status `status` and the body `body` says the
/// daily allowance is spent.
fn http_daily_limit(status: u16, body: &Value) -> Option<String> {
    let error = body.get("error")?;
    daily_limit(Some(status), &[error], &[]).then(|| error_message(body))
}

/// Google's words, when the JSON-RPC error `error` says the daily allowance is spent: in itself,
/// or in the Google error its `data` carries.
fn rpc_daily_limit(error: &Value) -> Option<String> {
    let errors: Vec<&Value> = [Some(error), error.get("data"), error.pointer("/data/error")]
        .into_iter()
        .flatten()
        .collect();
    daily_limit(None, &errors, &[]).then(|| {
        error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| error.to_string(), str::to_owned)
    })
}

/// Whether an answer says the daily allowance is spent: a quota is spent (an HTTP `429`, a Google
/// error of code `429` or status `RESOURCE_EXHAUSTED`, or words or a reason that name a quota or
/// a limit), and it is counted per day (words, a reason, or an `ErrorInfo`'s `quota_limit`,
/// `quota_limit_name` or `quota_unit` that name a day). `errors` are the Google error objects of
/// the answer and `texts` its other words.
///
/// A quota of a minute, which Google answers the same way, names no day, so the retries wait it
/// out; a day's is not sent again before the Pacific date changes.
fn daily_limit(status: Option<u16>, errors: &[&Value], texts: &[&str]) -> bool {
    let spent = status == Some(429)
        || errors.iter().any(|error| exhausted(error))
        || texts.iter().any(|text| names_a_quota(text));
    let daily =
        errors.iter().any(|error| per_day(error)) || texts.iter().any(|text| names_a_day(text));
    spent && daily
}

/// Whether the Google error `error` says a quota is spent.
fn exhausted(error: &Value) -> bool {
    error.get("code").and_then(Value::as_i64) == Some(429)
        || error.get("status").and_then(Value::as_str) == Some("RESOURCE_EXHAUSTED")
        || error
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(names_a_quota)
        || reasons(error).any(|reason| {
            let reason = reason.to_ascii_lowercase();
            reason.contains("quota") || reason.contains("limit")
        })
}

/// Whether the quota the Google error `error` names is counted per day.
fn per_day(error: &Value) -> bool {
    error
        .get("message")
        .and_then(Value::as_str)
        .is_some_and(names_a_day)
        || reasons(error).any(names_a_day)
        || details(error).any(|detail| {
            let Some(metadata) = detail.get("metadata") else {
                return false;
            };
            let named = |key: &str| metadata.get(key).and_then(Value::as_str);
            named("quota_limit").is_some_and(names_a_day)
                || named("quota_limit_name").is_some_and(names_a_day)
                || named("quota_unit")
                    .is_some_and(|unit| unit.contains("/d/") || unit.ends_with("/d"))
        })
}

/// Whether `text` names a quota spent.
fn names_a_quota(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("quota")
        || text.contains("resource_exhausted")
        || text.contains("resource exhausted")
}

/// Whether `text` names a day's allowance: "per day", `PerDay` or "daily limit", in any case.
fn names_a_day(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    ["per day", "perday", "daily limit", "dailylimit"]
        .iter()
        .any(|named| text.contains(named))
}

/// The `details` of the Google error `error`.
fn details(error: &Value) -> impl Iterator<Item = &Value> {
    error
        .get("details")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The reasons the Google error `error` gives: those of its `errors`, as Google's REST APIs list
/// them, and those of its `ErrorInfo` details.
fn reasons(error: &Value) -> impl Iterator<Item = &str> {
    error
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .chain(details(error))
        .filter_map(|entry| entry.get("reason")?.as_str())
}

#[cfg(test)]
mod tests;
