//! Test double for the model provider (and for a local rewriter). Returns a fixed completion
//! with fixed usage and remembers the last request so tests can inspect what was forwarded.
//! Never used outside tests.

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Seen {
    count: u64,
    rewrites: u64,
    authorization: String,
    header_names: Vec<String>,
    body: Value,
}

type Shared = Arc<Mutex<Seen>>;

fn json_resp(status: u16, v: Value) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(v.to_string()))
        .unwrap()
}

async fn chat(State(seen): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let first = body["messages"][0]["content"].as_str().unwrap_or("");
    if first.starts_with("Rewrite the user's text") {
        seen.lock().unwrap().rewrites += 1;
        return json_resp(200, json!({"choices": [{"index": 0, "message": {"role": "assistant", "content": "What is the capital of France?"}}]}));
    }
    {
        let mut s = seen.lock().unwrap();
        s.count += 1;
        s.authorization = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        s.header_names = headers.keys().map(|k| k.as_str().to_string()).collect();
        s.body = body.clone();
    }
    let model = body["model"].as_str().unwrap_or("");
    if model == "mock-fail" {
        return json_resp(500, json!({"error": {"message": "upstream exploded: secret internal detail"}}));
    }
    let usage = json!({"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18});
    if body["stream"] == json!(true) {
        let mut out = String::new();
        for piece in ["Hello", " from", " mock"] {
            let ev = json!({"id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": model,
                "choices": [{"index": 0, "delta": {"content": piece}, "finish_reason": null}]});
            out.push_str(&format!("data: {ev}\n\n"));
        }
        let fin = json!({"id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": model,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
        out.push_str(&format!("data: {fin}\n\n"));
        let u = json!({"id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": model, "choices": [], "usage": usage});
        out.push_str(&format!("data: {u}\n\ndata: [DONE]\n\n"));
        return Response::builder().status(200).header(header::CONTENT_TYPE, "text/event-stream").body(Body::from(out)).unwrap();
    }
    json_resp(
        200,
        json!({"id": "chatcmpl-mock", "object": "chat.completion", "model": model,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hello from the mock upstream."}, "finish_reason": "stop"}],
            "usage": usage}),
    )
}

/// Model list of the mock provider. `mock-fail` is left out on purpose so the gateway's
/// start-up check has something to warn about; `mock-extra` is listed but not configured.
async fn models() -> Response {
    json_resp(200, json!({"object": "list", "data": [{"id": "mock-model"}, {"id": "mock-cheap"}, {"id": "mock-extra"}]}))
}

async fn last(State(seen): State<Shared>) -> Response {
    let s = seen.lock().unwrap();
    json_resp(200, json!({"count": s.count, "rewrites": s.rewrites, "authorization": s.authorization, "headers": s.header_names, "body": s.body}))
}

#[tokio::main]
async fn main() {
    let addr = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:18601".into());
    let seen: Shared = Arc::default();
    let app = Router::new().route("/v1/chat/completions", post(chat)).route("/v1/models", get(models)).route("/_last", get(last)).with_state(seen);
    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind");
    eprintln!("mock-upstream on {addr}");
    axum::serve(listener, app).await.expect("serve");
}
