//! OpenAI-compatible bridge for Devin Local models. Auth and catalog come from the local Devin CLI.
mod devin;
mod openai;
mod wire;

use axum::{
    Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use devin::{Ids, Model};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, mpsc};

const CATALOG_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_BODY: usize = 64 * 1024 * 1024;
const MAX_SESSIONS: usize = 256;

struct App {
    http: reqwest::Client,
    /// Optional local bearer key (env DEVIN_BRIDGE_KEY).
    key: Option<String>,
    catalog: Mutex<Option<(Instant, Vec<Model>)>>,
    sessions: std::sync::Mutex<HashMap<String, Ids>>,
}

impl App {
    /// Cached catalog; a failed refresh falls back to the stale copy.
    async fn models(&self) -> Result<Vec<Model>, String> {
        let mut c = self.catalog.lock().await;
        if let Some((at, m)) = &*c
            && at.elapsed() < CATALOG_TTL
        {
            return Ok(m.clone());
        }
        match devin::load_catalog().await {
            Ok(m) => {
                let m = match devin::load_available(&self.http).await {
                    Some(ok) => {
                        let f = devin::filter_available(m.clone(), &ok);
                        if f.is_empty() { m } else { f }
                    }
                    None => m,
                };
                *c = Some((Instant::now(), m.clone()));
                Ok(m)
            }
            Err(e) => c.as_ref().map(|(_, m)| m.clone()).ok_or(e),
        }
    }

    fn ids(&self, user: Option<&str>) -> Ids {
        let Some(user) = user else { return Ids::new() };
        let mut s = self.sessions.lock().unwrap();
        if s.len() >= MAX_SESSIONS && !s.contains_key(user) {
            s.clear();
        }
        s.entry(user.to_string()).or_insert_with(Ids::new).clone()
    }
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    let body = json!({"error": {"message": msg.into(), "type": "invalid_request_error", "code": status.as_u16()}});
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Upstream failure with a status and message a client can act on.
fn upstream_err(e: String, model: &str) -> Response {
    let l = e.to_lowercase();
    if l.contains("no longer available")
        || l.contains("upgrade to pro")
        || l.contains("not available for your")
    {
        return err(
            StatusCode::FORBIDDEN,
            format!(
                "Model \"{model}\" is not available on your Devin plan or account. Choose another model from GET /v1/models. (Devin said: {e})"
            ),
        );
    }
    if l.contains("unauthenticated") || l.contains("http 401") || l.contains("invalid api key") {
        return err(
            StatusCode::UNAUTHORIZED,
            format!("Devin rejected the credentials; run `devin auth login`. (Devin said: {e})"),
        );
    }
    if l.contains("resource_exhausted") || l.contains("http 429") || l.contains("rate limit") {
        return err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Devin rate limit or quota reached. (Devin said: {e})"),
        );
    }
    err(StatusCode::BAD_GATEWAY, e)
}

fn json_ok(v: Value) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
}

fn authorized(app: &App, h: &HeaderMap) -> bool {
    app.key.as_ref().is_none_or(|k| {
        h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {k}"))
    })
}

async fn list_models(State(app): State<Arc<App>>, h: HeaderMap) -> Response {
    if !authorized(&app, &h) {
        return err(StatusCode::UNAUTHORIZED, "invalid bearer key");
    }
    match app.models().await {
        Ok(ms) => json_ok(json!({"object": "list", "data": ms.iter().map(|m| json!({
            "id": m.id, "object": "model", "owned_by": "devin", "name": m.name,
            "context_window": m.context, "max_output_tokens": m.max_output,
            "reasoning": m.reasoning(),
            "reasoning_efforts": m.levels.keys().collect::<Vec<_>>(),
        })).collect::<Vec<_>>()})),
        Err(e) => err(StatusCode::BAD_GATEWAY, e),
    }
}

async fn chat(State(app): State<Arc<App>>, h: HeaderMap, body: axum::body::Bytes) -> Response {
    if !authorized(&app, &h) {
        return err(StatusCode::UNAUTHORIZED, "invalid bearer key");
    }
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
    };
    let models = match app.models().await {
        Ok(m) => m,
        Err(e) => return err(StatusCode::BAD_GATEWAY, e),
    };
    let payload = match openai::to_payload(&req, &models) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    let creds = match devin::read_creds() {
        Ok(c) => c,
        Err(e) => return err(StatusCode::UNAUTHORIZED, e),
    };
    let version = devin::client_version().await;
    let ids = app.ids(req["user"].as_str());
    let stream = req["stream"].as_bool().unwrap_or(false);
    let usage = stream
        && req["stream_options"]["include_usage"]
            .as_bool()
            .unwrap_or(false);
    let model = req["model"].as_str().unwrap_or_default().to_string();

    // Rendered chunks (or a terminal error) flow through `out`.
    let (out, mut chunks) = mpsc::channel::<Result<Value, String>>(64);
    let http = app.http.clone();
    let task_model = model.clone();
    tokio::spawn(async move {
        let model = task_model;
        let (tx, mut rx) = mpsc::channel(64);
        let upstream = devin::chat(&http, &creds, &version, &payload, &ids, tx);
        let render = async {
            let mut r = openai::Renderer::new(&model, usage || !stream);
            while let Some(ev) = rx.recv().await {
                for c in r.push(ev)? {
                    out.send(Ok(c))
                        .await
                        .map_err(|_| "client gone".to_string())?;
                }
            }
            Ok::<_, String>(r)
        };
        let (up, rendered) = tokio::join!(upstream, render);
        // Finish only after a clean upstream, so a failed stream never looks complete.
        let done = match (up, rendered) {
            (Err(e), _) | (_, Err(e)) => Err(e),
            (Ok(()), Ok(r)) => r.finish(),
        };
        match done {
            Ok(cs) => {
                for c in cs {
                    if out.send(Ok(c)).await.is_err() {
                        break;
                    }
                }
            }
            Err(e) => {
                let _ = out.send(Err(e)).await;
            }
        }
    });

    if !stream {
        let mut all = vec![];
        while let Some(c) = chunks.recv().await {
            match c {
                Ok(v) => all.push(v),
                Err(e) => return upstream_err(e, &model),
            }
        }
        return json_ok(openai::merge(&all));
    }

    // Wait for the first chunk so upstream failures before any output become a real HTTP error.
    let first = match chunks.recv().await {
        Some(Ok(v)) => v,
        Some(Err(e)) => return upstream_err(e, &model),
        None => return err(StatusCode::BAD_GATEWAY, "empty upstream response"),
    };
    let sse = |v: &Value| format!("data: {v}\n\n");
    let rest = futures_util::stream::unfold((chunks, false), |(mut rx, done)| async move {
        if done {
            return None;
        }
        Some(match rx.recv().await {
            Some(Ok(v)) => (
                Ok::<_, std::convert::Infallible>(format!("data: {v}\n\n")),
                (rx, false),
            ),
            Some(Err(e)) => (
                Ok(format!(
                    "data: {}\n\n",
                    json!({"error": {"message": e, "type": "upstream_error"}})
                )),
                (rx, true),
            ),
            None => (Ok("data: [DONE]\n\n".to_string()), (rx, true)),
        })
    });
    let body = Body::from_stream(futures_util::StreamExt::chain(
        futures_util::stream::iter([Ok::<_, std::convert::Infallible>(sse(&first))]),
        rest,
    ));
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut addr = std::env::var("DEVIN_BRIDGE_ADDR").unwrap_or_else(|_| "127.0.0.1:8787".into());
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--addr" => addr = args.next().ok_or("--addr needs HOST:PORT")?,
            _ => {
                return Err(format!(
                    "usage: devin-openai-bridge [--addr HOST:PORT]  (unknown argument {a})"
                )
                .into());
            }
        }
    }
    let app = Arc::new(App {
        http: reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .build()?,
        key: std::env::var("DEVIN_BRIDGE_KEY")
            .ok()
            .filter(|k| !k.is_empty()),
        catalog: Mutex::new(None),
        sessions: Default::default(),
    });
    let router = Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    eprintln!(
        "devin-openai-bridge listening on http://{}/v1",
        listener.local_addr()?
    );
    axum::serve(listener, router).await?;
    Ok(())
}
