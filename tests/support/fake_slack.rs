//! Clocked Slack Web API answers built from redacted captures. All scenario data is invented.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::fake_http::{self, Recorded, Response};
use super::fake_matrix::query;

pub const TOKEN: &str = "slack-fixture-access-token";
pub const USER: &str = "U0EXAMPLE01";
pub const METHODS: [&str; 5] = [
    "conversations.list",
    "conversations.history",
    "conversations.replies",
    "conversations.info",
    "users.info",
];

struct Message {
    at: DateTime<Utc>,
    ts: String,
    text: String,
    parent: Option<String>,
}

struct Channel {
    name: String,
    listed_at: DateTime<Utc>,
    messages: Vec<Message>,
}

struct World {
    clock: DateTime<Utc>,
    next_microsecond: u32,
    channels: BTreeMap<String, Channel>,
    requests: Vec<Recorded>,
    list: Value,
    history: Value,
    replies: Value,
    info: Value,
}

/// A Slack Web API on loopback, using the shared HTTP transport.
pub struct FakeSlack {
    address: SocketAddr,
    world: Arc<Mutex<World>>,
}

impl FakeSlack {
    /// Starts an empty workspace with its clock at the epoch.
    ///
    /// # Errors
    ///
    /// Returns an error if a capture is invalid or the loopback port cannot be bound.
    pub fn start() -> Result<Self> {
        let world = Arc::new(Mutex::new(World {
            clock: DateTime::UNIX_EPOCH,
            next_microsecond: 0,
            channels: BTreeMap::new(),
            requests: Vec::new(),
            list: serde_json::from_str(include_str!("../fixtures/slack/conversations.list.json"))?,
            history: serde_json::from_str(include_str!(
                "../fixtures/slack/conversations.history.json"
            ))?,
            replies: serde_json::from_str(include_str!(
                "../fixtures/slack/conversations.replies.json"
            ))?,
            info: serde_json::from_str(include_str!("../fixtures/slack/conversations.info.json"))?,
        }));
        let serving = Arc::clone(&world);
        let address = fake_http::serve("the fake Slack Web API", move |request, _| {
            let mut world = serving
                .lock()
                .map_err(|_| anyhow!("the fake Slack workspace was poisoned"))?;
            world.requests.push(request.clone());
            route(&world, request)
        })?;
        Ok(Self { address, world })
    }

    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn lock(&self) -> Result<MutexGuard<'_, World>> {
        self.world
            .lock()
            .map_err(|_| anyhow!("the fake Slack workspace was poisoned"))
    }

    /// Sets the visibility time for subsequent requests.
    pub fn clock(&self, at: DateTime<Utc>) -> Result<()> {
        self.lock()?.clock = at;
        Ok(())
    }

    /// Adds a member channel, listed from `listed_at` (the epoch when absent).
    pub fn channel(&self, id: &str, name: &str, listed_at: Option<DateTime<Utc>>) -> Result<()> {
        self.lock()?.channels.insert(
            id.to_owned(),
            Channel {
                name: name.to_owned(),
                listed_at: listed_at.unwrap_or(DateTime::UNIX_EPOCH),
                messages: Vec::new(),
            },
        );
        Ok(())
    }

    /// Adds a top-level message with a unique microsecond timestamp.
    pub fn text(&self, channel: &str, at: DateTime<Utc>, text: &str) -> Result<String> {
        self.message(channel, None, at, text)
    }

    /// Adds a reply. It becomes visible only when the clock reaches its timestamp.
    pub fn reply(
        &self,
        channel: &str,
        parent: &str,
        at: DateTime<Utc>,
        text: &str,
    ) -> Result<String> {
        self.message(channel, Some(parent), at, text)
    }

    fn message(
        &self,
        channel: &str,
        parent: Option<&str>,
        at: DateTime<Utc>,
        text: &str,
    ) -> Result<String> {
        let mut world = self.lock()?;
        world.next_microsecond += 1;
        if world.next_microsecond >= 1_000_000 {
            bail!("the fake Slack workspace exhausted its unique microseconds");
        }
        let at = DateTime::from_timestamp(at.timestamp(), world.next_microsecond * 1_000)
            .context("a fake Slack message timestamp in range")?;
        let ts = timestamp(at);
        let channel = world.channels.get_mut(channel).context("a known channel")?;
        if let Some(parent) = parent {
            assert!(channel
                .messages
                .iter()
                .any(|message| message.ts == parent && message.parent.is_none()));
        }
        channel.messages.push(Message {
            at,
            ts: ts.clone(),
            text: text.to_owned(),
            parent: parent.map(str::to_owned),
        });
        Ok(ts)
    }

    /// Every request, including unknown paths and its original query and headers.
    pub fn requests(&self) -> Result<Vec<Recorded>> {
        Ok(self.lock()?.requests.clone())
    }

    /// How many requests the stand-in has recorded.
    pub fn request_count(&self) -> Result<usize> {
        Ok(self.lock()?.requests.len())
    }

    /// The requests recorded after the first `start`, none when `start` is past the last.
    pub fn requests_since(&self, start: usize) -> Result<Vec<Recorded>> {
        Ok(self.lock()?.requests.iter().skip(start).cloned().collect())
    }

    /// Rejects unexpected calls even when a caller treated their 404 as a nonfatal error.
    pub fn assert_expected_requests(&self) -> Result<()> {
        for request in self.requests()? {
            assert_eq!(request.method, "GET", "{request:?}");
            let method = request.path.strip_prefix('/').unwrap_or_default();
            assert!(
                METHODS.contains(&method),
                "unexpected Slack call: {request:?}"
            );
            assert_eq!(
                request
                    .headers
                    .get("authorization")
                    .and_then(|header| header.strip_prefix("Bearer ")),
                Some(TOKEN),
                "{request:?}"
            );
        }
        Ok(())
    }
}

#[must_use]
pub fn timestamp(at: DateTime<Utc>) -> String {
    format!("{}.{:06}", at.timestamp(), at.timestamp_subsec_micros())
}

fn parse_timestamp(value: &str) -> Result<DateTime<Utc>> {
    let (seconds, micros) = value.split_once('.').context("a Slack timestamp")?;
    if micros.len() != 6 {
        bail!("a Slack timestamp needs six fractional digits");
    }
    DateTime::from_timestamp(seconds.parse()?, micros.parse::<u32>()? * 1_000)
        .context("a Slack timestamp in range")
}

fn channel_body(template: &Value, id: &str, channel: &Channel) -> Result<Value> {
    let mut body = template.clone();
    let object = body.as_object_mut().context("a captured channel object")?;
    object.insert("id".to_owned(), json!(id));
    object.insert("name".to_owned(), json!(channel.name));
    object.insert("is_member".to_owned(), json!(true));
    object.insert("is_private".to_owned(), json!(false));
    object.insert("is_archived".to_owned(), json!(false));
    Ok(body)
}

fn message_body(
    world: &World,
    channel: &Channel,
    message: &Message,
    template: &Value,
) -> Result<Value> {
    let mut body = template.clone();
    let object = body.as_object_mut().context("a captured message object")?;
    for field in [
        "thread_ts",
        "reply_count",
        "reply_users",
        "reply_users_count",
        "latest_reply",
    ] {
        object.remove(field);
    }
    object.insert("type".to_owned(), json!("message"));
    object.insert("ts".to_owned(), json!(message.ts));
    object.insert("user".to_owned(), json!(USER));
    object.insert("text".to_owned(), json!(message.text));
    if let Some(parent) = &message.parent {
        object.insert("thread_ts".to_owned(), json!(parent));
        object.insert("parent_user_id".to_owned(), json!(USER));
    } else {
        let mut count = 0;
        let mut latest = None;
        for reply in &channel.messages {
            if reply.parent.as_deref() == Some(message.ts.as_str()) && reply.at <= world.clock {
                count += 1;
                if latest.is_none_or(|held: &Message| reply.at > held.at) {
                    latest = Some(reply);
                }
            }
        }
        if let Some(latest) = latest {
            object.insert("thread_ts".to_owned(), json!(message.ts));
            object.insert("reply_count".to_owned(), json!(count));
            object.insert("reply_users".to_owned(), json!([USER]));
            object.insert("reply_users_count".to_owned(), json!(1));
            object.insert("latest_reply".to_owned(), json!(latest.ts));
        }
    }
    Ok(body)
}

fn page(mut body: Value, field: &str, values: Vec<Value>) -> Result<Response> {
    let object = body.as_object_mut().context("a captured page object")?;
    object.insert("ok".to_owned(), json!(true));
    object.insert(field.to_owned(), Value::Array(values));
    object.insert("has_more".to_owned(), json!(false));
    object.insert("response_metadata".to_owned(), json!({"next_cursor": ""}));
    Ok(Response::json(200, body.to_string()))
}

fn route(world: &World, request: &Recorded) -> Result<Response> {
    let method = request.path.strip_prefix('/').unwrap_or_default();
    if request.method != "GET" || !METHODS.contains(&method) {
        return Ok(Response::json(
            404,
            json!({"ok": false, "error": "unexpected_path"}).to_string(),
        ));
    }
    if request
        .headers
        .get("authorization")
        .and_then(|header| header.strip_prefix("Bearer "))
        != Some(TOKEN)
    {
        return Ok(Response::json(
            401,
            json!({"ok": false, "error": "invalid_auth"}).to_string(),
        ));
    }
    let params = query(&request.target);
    if method == "users.info" {
        let user = params.get("user").context("users.info names a user")?;
        // Invented: the capture token lacks users:read. See the fixture README.
        return Ok(Response::json(
            200,
            json!({
                "ok": true,
                "user": {
                    "id": user, "name": "alice", "real_name": "Alice Example",
                    "profile": {"display_name": "Alice", "real_name": "Alice Example"}
                }
            })
            .to_string(),
        ));
    }
    if method == "conversations.list" {
        let template = world
            .list
            .pointer("/channels/0")
            .context("a captured channel")?;
        let channels = world
            .channels
            .iter()
            .filter(|(_, channel)| channel.listed_at <= world.clock)
            .map(|(id, channel)| channel_body(template, id, channel))
            .collect::<Result<Vec<_>>>()?;
        return page(world.list.clone(), "channels", channels);
    }
    let id = params
        .get("channel")
        .context("the request names a channel")?;
    let channel = world.channels.get(id).context("a known Slack channel")?;
    match method {
        "conversations.info" => {
            let mut body = world.info.clone();
            let captured = body.get_mut("channel").context("a captured channel")?;
            *captured = channel_body(captured, id, channel)?;
            Ok(Response::json(200, body.to_string()))
        }
        "conversations.history" => history(world, channel, &params),
        "conversations.replies" => replies(world, channel, &params),
        _ => unreachable!("the method inventory is handled above"),
    }
}

fn history(
    world: &World,
    channel: &Channel,
    params: &BTreeMap<String, String>,
) -> Result<Response> {
    let oldest = parse_timestamp(params.get("oldest").context("history oldest")?)?;
    let latest = parse_timestamp(params.get("latest").context("history latest")?)?;
    let mut messages: Vec<_> = channel
        .messages
        .iter()
        .filter(|message| {
            message.parent.is_none()
                && message.at >= oldest
                && message.at <= latest
                && message.at <= world.clock
        })
        .collect();
    messages.sort_by_key(|message| std::cmp::Reverse(message.at));
    let messages = messages
        .into_iter()
        .map(|message| {
            let has_replies = channel.messages.iter().any(|reply| {
                reply.parent.as_deref() == Some(message.ts.as_str()) && reply.at <= world.clock
            });
            let path = if has_replies {
                "/messages/0"
            } else {
                "/messages/1"
            };
            message_body(
                world,
                channel,
                message,
                world
                    .history
                    .pointer(path)
                    .context("a captured history message")?,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    page(world.history.clone(), "messages", messages)
}

fn replies(
    world: &World,
    channel: &Channel,
    params: &BTreeMap<String, String>,
) -> Result<Response> {
    let ts = params.get("ts").context("replies names a timestamp")?;
    let parent = channel
        .messages
        .iter()
        .find(|message| message.ts == *ts && message.parent.is_none() && message.at <= world.clock);
    let Some(parent) = parent else {
        return Ok(Response::json(
            200,
            json!({"ok": false, "error": "thread_not_found"}).to_string(),
        ));
    };
    let mut replies: Vec<_> = channel
        .messages
        .iter()
        .filter(|message| {
            message.parent.as_deref() == Some(ts.as_str()) && message.at <= world.clock
        })
        .collect();
    replies.sort_by_key(|message| message.at);
    let mut messages = vec![message_body(
        world,
        channel,
        parent,
        world
            .replies
            .pointer("/messages/0")
            .context("a captured replies parent")?,
    )?];
    for reply in replies {
        messages.push(message_body(
            world,
            channel,
            reply,
            world
                .replies
                .pointer("/messages/1")
                .context("a captured reply")?,
        )?);
    }
    page(world.replies.clone(), "messages", messages)
}
