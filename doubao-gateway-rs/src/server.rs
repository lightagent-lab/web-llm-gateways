use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use axum::routing::any;
use bytes::Bytes;
use serde_json::{json, Value};

use crate::browser::BrowserHttp;
use crate::config::Config;
use crate::error::GatewayError;
use crate::ids;
use crate::protocol::{
    anthropic_message_response, chat_chunk_base, chat_usage_chunk, completion_response, estimate_tokens,
    is_truthy, model_object, request_text, request_text_with_attachments, responses_result, ResponsesStreamBuilder,
};
use crate::worker::Pool;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApiKind {
    OpenAiChat,
    OpenAiResponses,
    Anthropic,
}

#[derive(Clone)]
pub struct AppState {
    pub pool: Arc<Pool>,
    pub cfg: Arc<Config>,
    pub browser: Arc<BrowserHttp>,
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", any(health))
        .route("/v1/models", any(models))
        .route("/v1/models/{model}", any(model_by_id))
        .route("/v1/chat/completions", any(chat_completions))
        .route("/v1/responses", any(responses))
        .route("/v1/messages", any(anthropic_messages))
        .route("/v1/messages/count_tokens", any(anthropic_count_tokens))
        .fallback(not_found)
        .with_state(state)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff: usize = a.len() ^ b.len();
    let max = a.len().max(b.len());
    for i in 0..max {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

fn check_auth(cfg: &Config, headers: &HeaderMap) -> Result<(), GatewayError> {
    let Some(key) = cfg.gateway_key.as_deref().filter(|k| !k.is_empty()) else {
        return Ok(());
    };
    let expected = format!("Bearer {}", key);
    let given = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    let bearer_ok = constant_time_eq(expected.as_bytes(), given.as_bytes());
    let given_x = headers.get("x-api-key").and_then(|v| v.to_str().ok()).unwrap_or("");
    let x_api_key_ok = !given_x.is_empty() && constant_time_eq(key.as_bytes(), given_x.as_bytes());
    if bearer_ok || x_api_key_ok {
        Ok(())
    } else {
        Err(GatewayError::unauthorized())
    }
}

fn json_response(status: u16, body: String) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut res = Response::new(Body::from(body));
    *res.status_mut() = code;
    res.headers_mut().insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/json; charset=utf-8"));
    res
}

fn sse_frame(data: &str) -> Bytes {
    Bytes::from(format!("data: {}\n\n", data))
}

fn named_sse_frame(event: &str, data: &str) -> Bytes {
    Bytes::from(format!("event: {}\ndata: {}\n\n", event, data))
}

fn sse_response(stream: impl futures_util::Stream<Item = Result<Bytes, Infallible>> + Send + 'static) -> Response {
    let mut res = Response::new(Body::from_stream(stream));
    *res.status_mut() = StatusCode::OK;
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("text/event-stream; charset=utf-8"));
    h.insert(header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-cache"));
    h.insert(header::CONNECTION, axum::http::HeaderValue::from_static("keep-alive"));
    h.insert("x-accel-buffering", axum::http::HeaderValue::from_static("no"));
    res
}

fn anthropic_error_body(status: u16, message: &str) -> String {
    let kind = match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        _ => "api_error",
    };
    json!({
        "type": "error",
        "error": { "type": kind, "message": message },
    })
    .to_string()
}

fn error_response_for(kind: ApiKind, err: &GatewayError) -> Response {
    if kind == ApiKind::Anthropic {
        json_response(err.status, anthropic_error_body(err.status, &err.message))
    } else {
        err.clone().into_response()
    }
}

async fn health(State(state): State<AppState>, headers: HeaderMap, method: Method) -> Response {
    if let Err(e) = check_auth(&state.cfg, &headers) {
        return e.into_response();
    }
    if method != Method::GET {
        return GatewayError::not_found("not found").into_response();
    }
    let browser_reachable = state.browser.version_ok().await;
    let mut connected = false;
    if browser_reachable {
        if let Ok(Ok(pages)) = tokio::time::timeout(Duration::from_secs(3), state.browser.list_pages()).await {
            connected = pages.iter().any(|t| state.cfg.is_doubao_page_url(&t.url));
        }
    }
    json_response(
        200,
        json!({
            "ok": true,
            "connected": connected,
            "logged_in_tab": connected,
            "model": state.cfg.model_id,
            "engine": "rust",
            "streaming": true,
            "browser_reachable": browser_reachable,
            "active_jobs": state.pool.stats.active.load(std::sync::atomic::Ordering::Relaxed),
            "queued_jobs": state.pool.stats.queued.load(std::sync::atomic::Ordering::Relaxed),
            "completed_jobs": state.pool.stats.completed.load(std::sync::atomic::Ordering::Relaxed),
            "failed_jobs": state.pool.stats.failed.load(std::sync::atomic::Ordering::Relaxed),
            "max_concurrency": state.cfg.max_concurrency,
        })
        .to_string(),
    )
}

async fn models(State(state): State<AppState>, headers: HeaderMap, method: Method) -> Response {
    if let Err(e) = check_auth(&state.cfg, &headers) {
        return e.into_response();
    }
    if method != Method::GET {
        return GatewayError::not_found("not found").into_response();
    }
    let now = ids::unix_secs();
    let ids_list = state.cfg.allowed_models();
    let first_id = ids_list.first().cloned().unwrap_or_default();
    let last_id = ids_list.last().cloned().unwrap_or_default();
    let data: Vec<Value> = ids_list.iter().map(|m| model_object(m, now)).collect();
    json_response(
        200,
        json!({
            "object": "list",
            "data": data,
            "has_more": false,
            "first_id": first_id,
            "last_id": last_id,
        })
        .to_string(),
    )
}

async fn model_by_id(
    State(state): State<AppState>,
    Path(model): Path<String>,
    headers: HeaderMap,
    method: Method,
) -> Response {
    if let Err(e) = check_auth(&state.cfg, &headers) {
        return e.into_response();
    }
    if method != Method::GET || !state.cfg.model_allowed(&model) {
        return GatewayError::not_found("model not found").into_response();
    }
    json_response(200, model_object(&model, ids::unix_secs()).to_string())
}

async fn not_found(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(e) = check_auth(&state.cfg, &headers) {
        return e.into_response();
    }
    GatewayError::not_found("not found").into_response()
}

async fn chat_completions(State(state): State<AppState>, headers: HeaderMap, req: Request) -> Response {
    handle_completion(state, headers, req, ApiKind::OpenAiChat).await
}

async fn responses(State(state): State<AppState>, headers: HeaderMap, req: Request) -> Response {
    handle_completion(state, headers, req, ApiKind::OpenAiResponses).await
}

async fn anthropic_messages(State(state): State<AppState>, headers: HeaderMap, req: Request) -> Response {
    handle_completion(state, headers, req, ApiKind::Anthropic).await
}

async fn anthropic_count_tokens(State(state): State<AppState>, headers: HeaderMap, req: Request) -> Response {
    if let Err(e) = check_auth(&state.cfg, &headers) {
        return error_response_for(ApiKind::Anthropic, &e);
    }
    if req.method() != Method::POST {
        return error_response_for(ApiKind::Anthropic, &GatewayError::not_found("not found"));
    }
    let body = match to_bytes(req.into_body(), state.cfg.max_body_bytes).await {
        Ok(b) => b,
        Err(_) => return error_response_for(ApiKind::Anthropic, &GatewayError::bad_request("request body too large")),
    };
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return error_response_for(ApiKind::Anthropic, &GatewayError::bad_request("invalid JSON")),
    };
    match request_text(&parsed) {
        Ok(prompt) => json_response(200, json!({ "input_tokens": estimate_tokens(&prompt).max(1) }).to_string()),
        Err(msg) => error_response_for(ApiKind::Anthropic, &GatewayError::bad_request(msg)),
    }
}

async fn handle_completion(state: AppState, headers: HeaderMap, req: Request, kind: ApiKind) -> Response {
    match handle_completion_inner(state, headers, req, kind).await {
        Ok(res) => res,
        Err(e) => error_response_for(kind, &e),
    }
}

async fn handle_completion_inner(
    state: AppState,
    headers: HeaderMap,
    req: Request,
    kind: ApiKind,
) -> Result<Response, GatewayError> {
    check_auth(&state.cfg, &headers)?;
    if req.method() != Method::POST {
        return Err(GatewayError::not_found("not found"));
    }
    let body = to_bytes(req.into_body(), state.cfg.max_body_bytes)
        .await
        .map_err(|_| GatewayError::bad_request("request body too large"))?;
    let parsed: Value = if body.iter().all(|b| b.is_ascii_whitespace()) {
        json!({})
    } else {
        serde_json::from_slice(&body).map_err(|_| GatewayError::bad_request("invalid JSON"))?
    };

    let model = if is_truthy(parsed.get("model")) {
        match parsed.get("model").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() && state.cfg.model_allowed(s) => s.to_string(),
            _ => return Err(GatewayError::bad_request(format!("model must be {}", state.cfg.model_id))),
        }
    } else {
        state.cfg.model_id.clone()
    };

    let (prompt, att_specs) = request_text_with_attachments(&parsed).map_err(GatewayError::bad_request)?;
    let prompt_tokens = estimate_tokens(&prompt).max(1);
    let uploads = if att_specs.is_empty() {
        None
    } else {
        Some(crate::attachment::prepare_uploads(att_specs, &state.cfg).await?)
    };

    let stream = is_truthy(parsed.get("stream"));
    let include_usage = parsed
        .get("stream_options")
        .map(|so| is_truthy(so.get("include_usage")))
        .unwrap_or(false);
    let mut out_rx = state.pool.submit_with_attachments(prompt, uploads)?;

    if !stream {
        let mut text = String::new();
        loop {
            match out_rx.recv().await {
                Some(Ok(piece)) => text.push_str(&piece),
                Some(Err(e)) => return Err(e),
                None => break,
            }
        }
        let payload = match kind {
            ApiKind::OpenAiResponses => responses_result(&model, &text, prompt_tokens),
            ApiKind::OpenAiChat => completion_response(&model, &text, prompt_tokens),
            ApiKind::Anthropic => anthropic_message_response(&model, &text, prompt_tokens),
        };
        return Ok(json_response(200, payload.to_string()));
    }

    let first_wait = state.cfg.queue_timeout + state.cfg.request_timeout;
    let first = match tokio::time::timeout(first_wait, out_rx.recv()).await {
        Ok(Some(Ok(piece))) => piece,
        Ok(Some(Err(e))) => return Err(e),
        Ok(None) => return Err(GatewayError::upstream("Doubao stream closed unexpectedly")),
        Err(_) => return Err(GatewayError::upstream("Doubao response timeout")),
    };

    if kind == ApiKind::OpenAiChat {
        let id = format!("chatcmpl-doubao-{}", ids::new_uuid());
        let created = ids::unix_secs();
        let stream = async_stream::stream! {
            yield Ok::<Bytes, Infallible>(sse_frame(&chat_chunk_base(
                &id, created, &model, json!({"role": "assistant", "content": first}), None,
            )));
            let mut acc_text = first;
            let mut hb = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(15),
                Duration::from_secs(15),
            );
            loop {
                tokio::select! {
                    item = out_rx.recv() => match item {
                        Some(Ok(piece)) => {
                            acc_text.push_str(&piece);
                            yield Ok(sse_frame(&chat_chunk_base(&id, created, &model, json!({"content": piece}), None)));
                        }
                        Some(Err(e)) => {
                            yield Ok(sse_frame(&e.error_body()));
                            break;
                        }
                        None => {
                            yield Ok(sse_frame(&chat_chunk_base(&id, created, &model, json!({}), Some("stop"))));
                            if include_usage {
                                yield Ok(sse_frame(&chat_usage_chunk(
                                    &id, created, &model, prompt_tokens, estimate_tokens(&acc_text).max(1),
                                )));
                            }
                            yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
                            break;
                        }
                    },
                    _ = hb.tick() => {
                        yield Ok(Bytes::from_static(b": keep-alive\n\n"));
                    }
                }
            }
        };
        return Ok(sse_response(stream));
    }

    if kind == ApiKind::OpenAiResponses {
        let mut builder = ResponsesStreamBuilder::new(&model, prompt_tokens);
        let preamble = builder.preamble();
        let stream = async_stream::stream! {
            for (kind, data) in [
                "response.created",
                "response.in_progress",
                "response.output_item.added",
                "response.content_part.added",
            ].iter().zip(preamble.into_iter()) {
                yield Ok::<Bytes, Infallible>(named_sse_frame(kind, &data));
            }
            yield Ok(named_sse_frame("response.output_text.delta", &builder.delta(&first)));
            let mut hb = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(15),
                Duration::from_secs(15),
            );
            loop {
                tokio::select! {
                    item = out_rx.recv() => match item {
                        Some(Ok(piece)) => {
                            yield Ok(named_sse_frame("response.output_text.delta", &builder.delta(&piece)));
                        }
                        Some(Err(e)) => {
                            yield Ok(sse_frame(&e.error_body()));
                            break;
                        }
                        None => {
                            for (kind, data) in [
                                "response.output_text.done",
                                "response.content_part.done",
                                "response.output_item.done",
                                "response.completed",
                            ].iter().zip(builder.complete().into_iter()) {
                                yield Ok(named_sse_frame(kind, &data));
                            }
                            break;
                        }
                    },
                    _ = hb.tick() => {
                        yield Ok(Bytes::from_static(b": keep-alive\n\n"));
                    }
                }
            }
        };
        return Ok(sse_response(stream));
    }

    let msg_id = ids::new_message_id();
    let message_start = json!({
        "type": "message_start",
        "message": {
            "id": msg_id,
            "type": "message",
            "role": "assistant",
            "content": [],
            "model": model,
            "stop_reason": null,
            "stop_sequence": null,
            "usage": { "input_tokens": prompt_tokens, "output_tokens": 1 },
        }
    })
    .to_string();
    let block_start = json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": { "type": "text", "text": "" },
    })
    .to_string();
    let first_delta = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": { "type": "text_delta", "text": first },
    })
    .to_string();
    let stream = async_stream::stream! {
        let mut acc_text = first;
        yield Ok::<Bytes, Infallible>(named_sse_frame("message_start", &message_start));
        yield Ok(named_sse_frame("content_block_start", &block_start));
        yield Ok(named_sse_frame("content_block_delta", &first_delta));
        let mut hb = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(15),
            Duration::from_secs(15),
        );
        loop {
            tokio::select! {
                item = out_rx.recv() => match item {
                    Some(Ok(piece)) => {
                        acc_text.push_str(&piece);
                        let frame = json!({
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": { "type": "text_delta", "text": piece },
                        }).to_string();
                        yield Ok(named_sse_frame("content_block_delta", &frame));
                    }
                    Some(Err(e)) => {
                        let err_body = anthropic_error_body(e.status, &e.message);
                        yield Ok(named_sse_frame("error", &err_body));
                        break;
                    }
                    None => {
                        let out_tokens = estimate_tokens(&acc_text).max(1);
                        yield Ok(named_sse_frame("content_block_stop", r#"{"type":"content_block_stop","index":0}"#));
                        let msg_delta = json!({
                            "type": "message_delta",
                            "delta": { "stop_reason": "end_turn", "stop_sequence": null },
                            "usage": { "output_tokens": out_tokens },
                        }).to_string();
                        yield Ok(named_sse_frame("message_delta", &msg_delta));
                        yield Ok(named_sse_frame("message_stop", r#"{"type":"message_stop"}"#));
                        break;
                    }
                },
                _ = hb.tick() => {
                    yield Ok(named_sse_frame("ping", r#"{"type":"ping"}"#));
                }
            }
        }
    };
    Ok(sse_response(stream))
}
