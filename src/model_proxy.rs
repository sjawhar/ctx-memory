//! A loopback bridge for a runner that needs an API key even when the gateway uses identity.

use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use futures_util::{stream, StreamExt as _};
use reqwest::{Client, RequestBuilder, Url};
use tokio::fs::File;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::io::ReaderStream;

use crate::model_identity::Tokens;
use crate::output::Outcome;

struct Proxy {
    origin: String,
    http: Client,
    tokens: Tokens,
}

pub(crate) fn run(listen: SocketAddr, upstream: &Url, out: &mut dyn Write) -> Result<Outcome> {
    if !listen.ip().is_loopback() {
        bail!("model-proxy must listen on a loopback address");
    }
    if !matches!(upstream.scheme(), "http" | "https")
        || upstream.host().is_none()
        || !upstream.username().is_empty()
        || upstream.password().is_some()
        || upstream.path() != "/"
        || upstream.query().is_some()
        || upstream.fragment().is_some()
    {
        bail!("model-proxy upstream must be an HTTP or HTTPS origin");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let listener = runtime.block_on(tokio::net::TcpListener::bind(listen))?;
    let proxy = Arc::new(Proxy {
        origin: upstream.origin().ascii_serialization(),
        http: Client::builder()
            .http1_only()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .read_timeout(Duration::from_secs(600))
            .build()?,
        tokens: Tokens::new()?,
    });
    let app = axum::Router::new().fallback(forward).with_state(proxy);
    writeln!(out, "{}", listener.local_addr()?.port())?;
    out.flush()?;
    runtime.block_on(async { axum::serve(listener, app).await })?;
    Ok(Outcome::Code(0))
}

async fn forward(State(proxy): State<Arc<Proxy>>, request: Request) -> Response {
    match proxy.exchange(request).await {
        Ok(response) => response,
        Err(_) => (StatusCode::BAD_GATEWAY, "model gateway request failed").into_response(),
    }
}

impl Proxy {
    async fn exchange(&self, request: Request) -> Result<Response> {
        let (mut parts, body) = request.into_parts();
        let path = parts.uri.path_and_query().context("missing request path")?;
        if !path.as_str().starts_with('/') {
            bail!("model-proxy takes only requests with an absolute path");
        }
        let url = format!("{}{path}", self.origin);
        strip_hop_headers(&mut parts.headers);
        parts.headers.remove(header::HOST);
        parts.headers.remove(header::AUTHORIZATION);
        parts.headers.remove("x-api-key");
        let request = self.http.request(parts.method, url).headers(parts.headers);
        let token = self.tokens.get(None).await?;
        let mut replay = None;
        let mut first = authenticated(
            request
                .try_clone()
                .context("cloning model request headers")?,
            &token,
        )?;
        if body.size_hint().exact() != Some(0) {
            let (upload, stream) = Upload::start(body).await?;
            replay = Some(upload);
            first = first.body(stream);
        }
        let mut response = first.send().await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            drop(response);
            let token = self.tokens.get(Some(&token)).await?;
            let mut retry = authenticated(request, &token)?;
            if let Some(mut upload) = replay.take() {
                let copy = upload.replay().await?;
                retry = retry.body(reqwest::Body::wrap_stream(ReaderStream::new(copy)));
            }
            response = retry.send().await?;
            if response.status() == StatusCode::UNAUTHORIZED {
                self.tokens.forget(&token).await;
            }
        }
        let status = response.status();
        let mut headers = response.headers().clone();
        strip_hop_headers(&mut headers);
        let response_body = response.bytes_stream().inspect(move |_| {
            // An upstream response can start while the first upload is still being read.
            let _keep_upload_alive = &replay;
        });
        let mut downstream = Response::new(Body::from_stream(response_body));
        *downstream.status_mut() = status;
        *downstream.headers_mut() = headers;
        Ok(downstream)
    }
}

struct Upload(JoinHandle<Result<File>>);

impl Drop for Upload {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Upload {
    async fn start(body: Body) -> Result<(Self, reqwest::Body)> {
        // Keep an unlinked copy as chunks travel upstream. The producer owns the incoming
        // stream so an early 401 can close the first upload without losing any request bytes.
        let file = tokio::task::spawn_blocking(tempfile::tempfile).await??;
        let (sender, receiver) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            let mut copy = File::from_std(file);
            if let Err(error) = spool(body, &mut copy, &sender).await {
                let _ = sender
                    .send(Err(std::io::Error::other("reading model request body")))
                    .await;
                return Err(error);
            }
            Ok(copy)
        });
        let outbound = stream::unfold(receiver, |mut receiver| async {
            receiver.recv().await.map(|chunk| (chunk, receiver))
        });
        Ok((Self(task), reqwest::Body::wrap_stream(outbound)))
    }

    async fn replay(&mut self) -> Result<File> {
        let mut copy = tokio::time::timeout(Duration::from_secs(600), &mut self.0).await???;
        copy.rewind().await?;
        Ok(copy)
    }
}

async fn spool(
    body: Body,
    copy: &mut File,
    sender: &mpsc::Sender<std::io::Result<Bytes>>,
) -> Result<()> {
    let mut incoming = body.into_data_stream();
    while let Some(chunk) = incoming.next().await {
        let chunk = chunk?;
        copy.write_all(&chunk).await?;
        let _ = sender.send(Ok(chunk)).await;
    }
    copy.flush().await?;
    Ok(())
}

fn authenticated(request: RequestBuilder, token: &str) -> Result<RequestBuilder> {
    let mut bearer = HeaderValue::from_str(&format!("Bearer {token}"))?;
    let mut key = HeaderValue::from_str(token)?;
    bearer.set_sensitive(true);
    key.set_sensitive(true);
    Ok(request
        .header(header::AUTHORIZATION, bearer)
        .header("x-api-key", key))
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    let named: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}
