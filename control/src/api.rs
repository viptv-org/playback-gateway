//! Generic API v1. Control credentials never authorize media, and media URLs
//! never authorize control operations. No request-path/body logging is installed.
use crate::{
    credentials::{Principal, Scope},
    key_api::{self, ApiError},
    protocol::{CreateSession, API_VERSION, RENEW_AFTER_SECONDS, VIEWER_LEASE_SECONDS},
    sessions::{Status, Viewer},
    workers::Workers,
};
use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit, Path, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Clone)]
pub struct Api {
    pub workers: Arc<Workers>,
    pub ready: Arc<AtomicBool>,
    pub media_healthy: bool,
    pub media_origins: Arc<[String]>,
}
#[derive(Serialize)]
struct SessionResponse {
    #[serde(flatten)]
    viewer: Viewer,
    renew_after_seconds: u64,
    external_captions: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    playback: Option<playback_engine::PlaybackResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_file: Option<playback_engine::TorrentFile>,
}

pub fn router(state: Api) -> Router {
    let control = Router::new()
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/sessions", post(create))
        .route("/v2/torrent-sessions", post(create_v2))
        .route(
            "/v2/torrent-runtime-protocol",
            get(torrent_runtime_protocol),
        )
        .route("/v2/torrent-sessions/:id/first-frame", post(first_frame))
        .route(
            "/v1/preparations/:id",
            get(preparation_stage).delete(cancel_preparation),
        )
        .route("/v1/sessions/:id", get(session).delete(release))
        .route("/v1/sessions/:id/renew", post(renew))
        .route("/v1/sessions/:id/subtitle-sync", get(subtitle_sync).post(start_subtitle_sync).put(subtitle_sync_policy).delete(stop_subtitle_sync).layer(DefaultBodyLimit::max(4 * 1024 * 1024)))
        .route("/v1/sessions/:id/activate", post(activate))
        .route(
            "/v1/sessions/:id/captions",
            post(caption).layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), authenticate));
    let keys = key_api::router(key_api::KeyApi {
        credentials: state.workers.credentials.clone(),
        sessions: state.workers.sessions.clone(),
    });
    Router::new()
        .merge(control)
        .route(
            "/media/:viewer/:token/:file",
            get(media).options(media_options),
        )
        .route("/health", get(health))
        .route("/ready", get(ready))
        .fallback(|| async { ApiError("not_found") })
        .method_not_allowed_fallback(|| async { ApiError("method_not_allowed") })
        .with_state(state)
        .merge(keys)
        .layer(middleware::map_response(key_api::private_response))
        .layer(middleware::from_fn(crate::diagnostics::observe))
}
fn now() -> Result<u64, ApiError> {
    Ok(key_api::now()? as u64)
}

async fn authenticate(State(state): State<Api>, mut request: Request, next: Next) -> Response {
    let token = match key_api::bearer(request.headers()) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    let timestamp = match key_api::now() {
        Ok(timestamp) => timestamp,
        Err(error) => return error.into_response(),
    };
    let credentials = state.workers.credentials.clone();
    let result = tokio::task::spawn_blocking(move || credentials.authenticate(&token, timestamp))
        .await
        .map_err(|_| ApiError("credential_store_unavailable"))
        .and_then(|result| result.map_err(ApiError));
    match result {
        Ok(principal) => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(error) => error.into_response(),
    }
}
fn payload<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    body.map(|Json(value)| value).map_err(|error| {
        ApiError(if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            "request_too_large"
        } else {
            "invalid_request"
        })
    })
}
fn reply(
    state: &Api,
    principal: &Principal,
    viewer: Viewer,
    timestamp: u64,
) -> Result<SessionResponse, ApiError> {
    tracing::info!(session_tag = %crate::diagnostics::tag(&viewer.id), job_tag = %crate::diagnostics::tag(&viewer.job_id), status = ?viewer.status, expires_at = viewer.expires_at, now = timestamp, error_code = viewer.error_code.as_deref().unwrap_or("none"), "Viewer lease state");
    let playback = state
        .workers
        .delivery(principal, &viewer, timestamp)
        .map_err(ApiError)?;
    Ok(SessionResponse {
        input_file: state.workers.input_file(&viewer),
        viewer,
        renew_after_seconds: RENEW_AFTER_SECONDS,
        external_captions: vec!["srt"],
        playback,
    })
}
async fn create(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Result<Json<CreateSession>, JsonRejection>,
) -> Result<Response, ApiError> {
    create_session(state, principal, headers, body, false).await
}
async fn create_v2(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Result<Json<CreateSession>, JsonRejection>,
) -> Result<Response, ApiError> {
    create_session(state, principal, headers, body, true).await
}
async fn first_frame(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    if !payload(body)?
        .as_object()
        .is_some_and(|object| object.is_empty())
    {
        return Err(ApiError("invalid_request"));
    }
    state
        .workers
        .first_frame(&principal, &id, now()?)
        .await
        .map_err(ApiError)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn torrent_runtime_protocol(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !principal.key.spec.scopes.contains(&Scope::Capabilities) {
        return Err(ApiError("forbidden"));
    }
    Ok(Json(
        serde_json::json!({"version":2,"first_frame_ack":state.workers.torrent_enabled()}),
    ))
}
async fn create_session(
    state: Api,
    principal: Principal,
    headers: HeaderMap,
    body: Result<Json<CreateSession>, JsonRejection>,
    client_frame_ack: bool,
) -> Result<Response, ApiError> {
    if !state.ready.load(Ordering::Acquire)
        || !state.media_healthy
        || !state.workers.media_storage_available()
    {
        return Err(ApiError("not_ready"));
    }
    let mut request = payload(body)?;
    request.client_frame_ack = client_frame_ack;
    if headers.get_all("idempotency-key").iter().count() != 1 {
        return Err(ApiError("invalid_idempotency_key"));
    }
    let idempotency = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .ok_or(ApiError("invalid_idempotency_key"))?;
    let viewer = if request.deferred {
        state
            .workers
            .create_prepared(&principal, &request, idempotency, now()?)
            .await
            .map_err(ApiError)?
    } else {
        state
            .workers
            .create(&principal, &request, idempotency, now()?)
            .await
            .map_err(ApiError)?
    };
    let status = if viewer.status == Status::Starting {
        StatusCode::ACCEPTED
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(reply(&state, &principal, viewer, now()?)?)).into_response())
}
async fn session(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Json<SessionResponse>, ApiError> {
    let timestamp = now()?;
    let viewer = state
        .workers
        .sessions
        .lock()
        .map_err(|_| ApiError("session_store_unavailable"))?
        .get(&principal, &id, timestamp)
        .map_err(ApiError)?;
    Ok(Json(reply(&state, &principal, viewer, timestamp)?))
}
async fn renew(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Json<SessionResponse>, ApiError> {
    let timestamp = now()?;
    let viewer = state
        .workers
        .sessions
        .lock()
        .map_err(|_| ApiError("session_store_unavailable"))?
        .renew(&principal, &id, timestamp)
        .map_err(ApiError)?;
    Ok(Json(reply(&state, &principal, viewer, timestamp)?))
}
async fn activate(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let timestamp = now()?;
    let viewer = state
        .workers
        .activate(&principal, &id, timestamp)
        .await
        .map_err(ApiError)?;
    let status = if viewer.status == Status::Starting {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(reply(&state, &principal, viewer, now()?)?)).into_response())
}
async fn release(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state
        .workers
        .sessions
        .lock()
        .map_err(|_| ApiError("session_store_unavailable"))?
        .release(&principal, &id, now()?)
        .map_err(ApiError)?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelPreparation {
    namespace: String,
}
async fn cancel_preparation(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Option<Json<CancelPreparation>>,
) -> Result<StatusCode, ApiError> {
    state
        .workers
        .cancel_preparation_in_namespace(
            &principal,
            &id,
            body.as_ref().map(|Json(value)| value.namespace.as_str()),
        )
        .map_err(ApiError)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn preparation_stage(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let stage = state
        .workers
        .preparation_stage(&principal, &id)
        .await
        .map_err(ApiError)?;
    Ok(Json(serde_json::json!({"stage":stage})))
}
async fn capabilities(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !principal.key.spec.scopes.contains(&Scope::Capabilities) {
        return Err(ApiError("forbidden"));
    }
    let available = state
        .workers
        .available(&principal, now()?)
        .map_err(ApiError)?;
    Ok(Json(
        serde_json::json!({"version":API_VERSION, "ready":state.ready.load(Ordering::Acquire) && state.media_healthy && state.workers.media_storage_available(), "protocols":["hls","progressive","native_mp4"],"external_captions":["srt"], "required_audio_index":true, "stereo_aac":true, "demuxed_receiver_audio":true, "receiver_hls_ts":true, "subtitle_mode":true, "prepared_viewer":true, "torrent":state.workers.torrent_enabled(), "viewer_lease_seconds":VIEWER_LEASE_SECONDS, "renew_after_seconds":RENEW_AFTER_SECONDS, "namespaces":principal.key.spec.namespaces, "scopes":principal.key.spec.scopes,"limits":principal.key.spec.quotas,"available":available}),
    ))
}
async fn caption(
    State(state): State<Api>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Result<Json<crate::captions::Upload>, JsonRejection>,
) -> Result<Json<crate::captions::Delivery>, ApiError> {
    state
        .workers
        .attach_caption(&principal, &id, payload(body)?, now()?)
        .await
        .map(Json)
        .map_err(ApiError)
}
async fn health(State(state): State<Api>) -> Response {
    if state.media_healthy {
        Json(serde_json::json!({"status":"ok"})).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"status":"unhealthy"})),
        )
            .into_response()
    }
}
async fn ready(State(state): State<Api>) -> Response {
    if state.ready.load(Ordering::Acquire)
        && state.media_healthy
        && state.workers.media_storage_available()
    {
        Json(serde_json::json!({"status":"ready"})).into_response()
    } else {
        ApiError("not_ready").into_response()
    }
}
pub fn media_origins(value: &str) -> Option<Vec<String>> {
    value
        .split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(|origin| {
            if origin == "null" {
                return Some(origin.to_owned());
            }
            let url = url::Url::parse(origin).ok()?;
            let serialized = url.origin().ascii_serialization();
            (matches!(url.scheme(), "http" | "https") && serialized == origin)
                .then(|| origin.to_owned())
        })
        .collect()
}
fn media_cors(origins: &[String], request: &HeaderMap, mut response: Response) -> Response {
    let headers = response.headers_mut();
    if origins.is_empty() {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".parse().unwrap());
    } else {
        headers.insert(header::VARY, "Origin".parse().unwrap());
        match request.get(header::ORIGIN).filter(|origin| {
            origins
                .iter()
                .any(|allowed| allowed.as_bytes() == origin.as_bytes())
        }) {
            Some(origin) => {
                headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
            }
            None => return response,
        }
    }
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        "Content-Length,Content-Range,Accept-Ranges"
            .parse()
            .unwrap(),
    );
    response
}
async fn media(
    State(state): State<Api>,
    Path((viewer, token, file)): Path<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let origins = state.media_origins.clone();
    let request = headers.clone();
    let response = match now() {
        Ok(timestamp) => match state
            .workers
            .media(&viewer, &token, &file, timestamp, method, headers)
            .await
        {
            Ok(response) => response,
            Err(code) => ApiError(code).into_response(),
        },
        Err(error) => error.into_response(),
    };
    media_cors(&origins, &request, response)
}
async fn media_options(State(state): State<Api>, headers: HeaderMap) -> Response {
    let mut response = media_cors(
        &state.media_origins,
        &headers,
        StatusCode::NO_CONTENT.into_response(),
    );
    if response
        .headers()
        .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    {
        let headers = response.headers_mut();
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            "GET, HEAD, OPTIONS".parse().unwrap(),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Range,If-Range,X-Viptv-Subtitle-Position".parse().unwrap(),
        );
        headers.insert(header::ACCESS_CONTROL_MAX_AGE, "600".parse().unwrap());
    }
    response
}

#[cfg(all(test, unix))]
mod tests {
    mod captions {
        include!("caption_http_tests.rs");
    }
    mod caption_capacity {
        include!("caption_capacity_tests.rs");
    }
    use super::*;
    use crate::workers::tests::{fixture, request, BOOTSTRAP};
    use axum::{
        body::{to_bytes, Body},
        http::{HeaderValue, Request},
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        token: &str,
        idem: Option<&str>,
        body: String,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json");
        if let Some(idem) = idem {
            request = request.header("idempotency-key", idem);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (status, headers, bytes.to_vec())
    }

    #[test]
    fn media_cors_reflects_allowed_and_opt_in_null_origins_only() {
        let origins = vec!["https://viptv.example".to_owned()];
        let mut request = HeaderMap::new();
        request.insert(header::ORIGIN, HeaderValue::from_static("null"));
        let response = media_cors(&origins, &request, StatusCode::OK.into_response());
        assert!(!response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        assert_eq!(response.headers()[header::VARY], "Origin");

        request.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://viptv.example"),
        );
        let response = media_cors(&origins, &request, StatusCode::OK.into_response());
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://viptv.example"
        );

        request.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        let response = media_cors(&origins, &request, StatusCode::OK.into_response());
        assert!(!response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));

        let with_null = vec!["https://viptv.example".to_owned(), "null".to_owned()];
        request.insert(header::ORIGIN, HeaderValue::from_static("null"));
        let response = media_cors(&with_null, &request, StatusCode::OK.into_response());
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "null"
        );
    }

    #[test]
    fn media_origins_are_exact_web_origins() {
        assert_eq!(media_origins(""), Some(Vec::new()));
        assert_eq!(
            media_origins("https://viptv.example, http://127.0.0.1:41629, null"),
            Some(vec![
                "https://viptv.example".to_owned(),
                "http://127.0.0.1:41629".to_owned(),
                "null".to_owned()
            ])
        );
        for bad in [
            "*",
            "https://viptv.example/",
            "https://viptv.example/cast/receiver/",
            "chrome-extension://abc",
            "viptv.example",
        ] {
            assert_eq!(media_origins(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn media_answers_cors_only_for_configured_receiver_origins() {
        let (_root, workers, p) = fixture(false).await;
        let receiver = "https://viptv.example";
        let app = router(Api {
            media_origins: Arc::from([receiver.to_owned()]),
            workers: workers.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            media_healthy: true,
        });
        let (_, _, issued) = call(
            &app,
            "POST",
            "/v1/keys",
            BOOTSTRAP,
            None,
            serde_json::to_string(&p.key.spec).unwrap(),
        )
        .await;
        let issued: Value = serde_json::from_slice(&issued).unwrap();
        let key = issued["secret"].as_str().unwrap();
        let body = serde_json::to_string(&request(1920)).unwrap();
        let (status, _, created) = call(&app, "POST", "/v1/sessions", key, Some("cors"), body).await;
        assert_eq!(status, StatusCode::CREATED);
        let created: Value = serde_json::from_slice(&created).unwrap();
        let url = created["playback"]["url"].as_str().unwrap();
        let send = |method: &str, origin: &str| {
            let request = Request::builder()
                .method(method)
                .uri(url)
                .header(header::ORIGIN, origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "range")
                .body(Body::empty())
                .unwrap();
            app.clone().oneshot(request)
        };
        for method in ["GET", "HEAD", "OPTIONS"] {
            let allowed = send(method, receiver).await.unwrap();
            assert!(allowed.status().is_success(), "{method}");
            assert_eq!(allowed.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], receiver);
            assert_eq!(allowed.headers()[header::VARY], "Origin");
            let other = send(method, "https://elsewhere.example").await.unwrap();
            assert!(
                !other
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
                "{method}"
            );
            assert!(!other
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_METHODS));
            if method == "OPTIONS" {
                assert_eq!(allowed.status(), StatusCode::NO_CONTENT);
                assert_eq!(
                    allowed.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
                    "GET, HEAD, OPTIONS"
                );
                assert_eq!(
                    allowed.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
                    "Range,If-Range,X-Viptv-Subtitle-Position"
                );
            } else {
                assert_eq!(
                    allowed.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS],
                    "Content-Length,Content-Range,Accept-Ranges"
                );
            }
        }
    }

    #[tokio::test]
    async fn incompatible_audio_only_recovery_reports_unsupported_output_without_charging_quota() {
        let (root, workers, principal) = fixture(false).await;
        crate::scripts::install_script(
            &root.path().join("probe"),
            r#"#!/bin/sh
printf '%s' '{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","width":640,"height":360,"pix_fmt":"yuv420p10le","profile":"Main 10","level":90,"avg_frame_rate":"25/1","r_frame_rate":"25/1","field_order":"progressive","side_data_list":[{"side_data_type":"DOVI configuration record","dv_profile":5,"dv_bl_signal_compatibility_id":0}]},{"index":1,"codec_type":"audio","codec_name":"eac3","channels":6}],"format":{"format_name":"mp4","duration":"10"}}'
"#,
        );
        let mut spec = principal.key.spec.clone();
        spec.scopes.push(Scope::Capabilities);
        let key = workers.credentials.issue(BOOTSTRAP, spec, 0).unwrap();
        let app = router(Api {
            media_origins: Arc::from([]),
            workers: workers.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            media_healthy: true,
        });
        let capabilities = || async {
            let (status, _, body) = call(
                &app,
                "GET",
                "/v1/capabilities",
                &key.secret,
                None,
                String::new(),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            serde_json::from_slice::<Value>(&body).unwrap()["available"].clone()
        };
        let before = capabilities().await;
        let mut input = request(1920);
        input.input.live = false;
        input.output.audio_policy = Some(crate::protocol::AudioPolicy::StereoAac);
        input.output.conversion = crate::protocol::Conversion::Audio;
        for (idempotency, required_audio_index, hls_ts_only, expected) in [
            ("uncopyable-video", None, false, "unsupported_output"),
            ("unavailable-audio", Some(1), false, "source_preparation_failed"),
            ("ts-uncopyable-video", None, true, "unsupported_output"),
            ("ts-unavailable-audio", Some(1), true, "unsupported_output"),
        ] {
            input.output.required_audio_index = required_audio_index;
            input.output.receiver = hls_ts_only.then_some(crate::protocol::Receiver {
                hls_ts_only,
                ..crate::protocol::Receiver::default()
            });
            let (status, _, body) = call(
                &app,
                "POST",
                "/v1/sessions",
                &key.secret,
                Some(idempotency),
                serde_json::to_string(&input).unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
                expected,
            );
            assert_eq!(capabilities().await, before);
        }
        assert!(!root.path().join("encoder.count").exists());
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn http_session_lifecycle_keeps_media_credentials_scoped_and_stable() {
        let (root, workers, p) = fixture(false).await;
        let app = router(Api {
            media_origins: Arc::from([]),
            workers: workers.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            media_healthy: true,
        });
        let mut spec = p.key.spec.clone();
        spec.scopes.push(Scope::Capabilities);
        let (status, _, issued) = call(
            &app,
            "POST",
            "/v1/keys",
            BOOTSTRAP,
            None,
            serde_json::to_string(&spec).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let issued: Value = serde_json::from_slice(&issued).unwrap();
        let key = issued["secret"].as_str().unwrap();
        let (_, _, capabilities) =
            call(&app, "GET", "/v1/capabilities", key, None, String::new()).await;
        let capabilities: Value = serde_json::from_slice(&capabilities).unwrap();
        assert_eq!(capabilities["required_audio_index"], true);
        assert_eq!(capabilities["stereo_aac"], true);
        assert_eq!(capabilities["receiver_hls_ts"], true);
        assert_eq!(capabilities["subtitle_mode"], true);
        for scope in ["capabilities", "create", "read", "renew", "release"] {
            assert!(capabilities["scopes"]
                .as_array()
                .unwrap()
                .contains(&json!(scope)));
        }
        assert_eq!(
            call(&app, "GET", "/v1/capabilities", key, None, String::new())
                .await
                .0,
            StatusCode::OK
        );
        let body = serde_json::to_string(&request(1920)).unwrap();
        let (status, _, first) =
            call(&app, "POST", "/v1/sessions", key, Some("one"), body.clone()).await;
        assert_eq!(status, StatusCode::CREATED);
        let first: Value = serde_json::from_slice(&first).unwrap();
        let id = first["id"].as_str().unwrap();
        let url = first["playback"]["url"].as_str().unwrap();
        assert!(url.starts_with(&format!("/media/{id}/pgm_")));
        assert_eq!(first["playback"]["id"], id);
        let (_, _, replay) = call(&app, "POST", "/v1/sessions", key, Some("one"), body).await;
        let replay: Value = serde_json::from_slice(&replay).unwrap();
        assert_eq!(replay["id"], id);
        assert_eq!(replay["playback"]["url"], url);
        assert_eq!(
            std::fs::read_to_string(root.path().join("encoder.count")).unwrap(),
            "xx"
        );
        let (status, headers, playlist) = call(&app, "GET", url, "", None, String::new()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let playlist = String::from_utf8(playlist).unwrap();
        assert!(playlist.contains("segment-000000000.ts"));
        let segment = url.replace("index.m3u8", "segment-000000000.ts");
        assert_eq!(
            call(&app, "GET", &segment, "", None, String::new()).await.2,
            b"fixture"
        );
        assert!(call(&app, "HEAD", &segment, "", None, String::new())
            .await
            .2
            .is_empty());
        let media_token = url.split('/').nth(3).unwrap();
        assert_eq!(
            call(
                &app,
                "GET",
                "/v1/capabilities",
                media_token,
                None,
                String::new()
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
        let other = workers.credentials.issue(BOOTSTRAP, spec, 0).unwrap();
        assert_eq!(
            call(
                &app,
                "GET",
                &format!("/v1/sessions/{id}"),
                &other.secret,
                None,
                String::new()
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(
                &app,
                "POST",
                &format!("/v1/sessions/{id}/renew"),
                key,
                None,
                String::new()
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            call(
                &app,
                "DELETE",
                &format!("/v1/sessions/{id}"),
                key,
                None,
                String::new()
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            call(&app, "GET", url, "", None, String::new()).await.0,
            StatusCode::UNAUTHORIZED
        );
        workers.reap(now().unwrap() + 16).await.unwrap();
        workers.shutdown().await;
    }

    async fn open(app: &Router, uri: &str) -> Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn session_url(app: &Router, key: &str, idem: &str) -> String {
        let (status, _, body) = call(
            app,
            "POST",
            "/v1/sessions",
            key,
            Some(idem),
            serde_json::to_string(&request(1920)).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let session: Value = serde_json::from_slice(&body).unwrap();
        session["playback"]["url"].as_str().unwrap().to_owned()
    }

    const VIEWER_MEDIA_LIMIT: usize = 8;

    #[tokio::test]
    async fn unread_media_requests_beyond_the_viewer_limit_are_refused_for_that_viewer_only() {
        let (_root, workers, p) = fixture(false).await;
        let app = router(Api {
            media_origins: Arc::from([]),
            workers: workers.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            media_healthy: true,
        });
        let key = workers
            .credentials
            .issue(BOOTSTRAP, p.key.spec.clone(), 0)
            .unwrap()
            .secret;
        let first = session_url(&app, &key, "one").await;
        let second = session_url(&app, &key, "two").await;
        let first_segment = first.replace("index.m3u8", "segment-000000000.ts");
        let second_segment = second.replace("index.m3u8", "segment-000000000.ts");
        let mut held = Vec::new();
        for _ in 0..VIEWER_MEDIA_LIMIT {
            let response = open(&app, &first_segment).await;
            assert_eq!(response.status(), StatusCode::OK);
            held.push(response);
        }
        let refused = open(&app, &first_segment).await;
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = to_bytes(refused.into_body(), 16 * 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
            json!("media_capacity")
        );
        let other = open(&app, &second_segment).await;
        assert_eq!(other.status(), StatusCode::OK);
        held.push(other);
        drop(held);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn dropped_unread_media_responses_release_the_viewer_limit() {
        let (_root, workers, p) = fixture(false).await;
        let app = router(Api {
            media_origins: Arc::from([]),
            workers: workers.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            media_healthy: true,
        });
        let key = workers
            .credentials
            .issue(BOOTSTRAP, p.key.spec.clone(), 0)
            .unwrap()
            .secret;
        let url = session_url(&app, &key, "one").await;
        let segment = url.replace("index.m3u8", "segment-000000000.ts");
        let mut held = Vec::new();
        for _ in 0..VIEWER_MEDIA_LIMIT {
            let response = open(&app, &segment).await;
            assert_eq!(response.status(), StatusCode::OK);
            held.push(response);
        }
        assert_eq!(
            open(&app, &segment).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        drop(held);
        assert_eq!(open(&app, &segment).await.status(), StatusCode::OK);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn inconclusive_media_option_check_warns_and_keeps_health_green() {
        use std::time::Duration;
        let scripts = tempfile::tempdir().unwrap();
        let ffprobe = scripts.path().join("ffprobe");
        let ffmpeg = scripts.path().join("ffmpeg");
        crate::scripts::install_script(
            &ffprobe,
            "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then\n  echo 'ffprobe version 6.1.1-timeout-fixture'\n  exit 0\nfi\nsleep 30\nexit 0\n",
        );
        crate::scripts::install_script(&ffmpeg, "#!/bin/sh\nexit 0\n");
        let (healthy, logged) = crate::log_capture::with_logs(crate::startup::check_media_options(
            &ffmpeg,
            &ffprobe,
            Duration::from_secs(5),
        ))
        .await;
        let (_root, workers, _p) = fixture(false).await;
        let app = router(Api {
            media_origins: Arc::from([]),
            workers: workers.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            media_healthy: healthy,
        });
        let (status, _, body) = call(&app, "GET", "/health", "", None, String::new()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8(body)
            .unwrap()
            .contains(r#""status":"ok""#));
        assert!(logged.contains("WARN"), "{logged}");
        assert!(logged.contains(&ffprobe.display().to_string()), "{logged}");
        assert!(
            logged.contains("ffprobe version 6.1.1-timeout-fixture"),
            "{logged}"
        );
        assert!(logged.contains("timed out after 5000 ms"), "{logged}");
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn authentication_readiness_and_invalid_bodies_fail_without_secret_echo() {
        let (_root, workers, p) = fixture(false).await;
        let ready = Arc::new(AtomicBool::new(false));
        let app = router(Api {
            media_origins: Arc::from([]),
            workers: workers.clone(),
            ready: ready.clone(),
            media_healthy: true,
        });
        let key = workers.credentials.issue(BOOTSTRAP, p.key.spec, 0).unwrap();
        assert_eq!(
            call(&app, "GET", "/health", "", None, String::new())
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            call(&app, "GET", "/ready", "", None, String::new()).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let sensitive = "fixture-source-password-invalid-json";
        let (status, _, error) = call(
            &app,
            "POST",
            "/v1/sessions",
            BOOTSTRAP,
            Some("one"),
            sensitive.into(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(!String::from_utf8(error).unwrap().contains(sensitive));
        assert_eq!(
            call(
                &app,
                "POST",
                "/v1/sessions",
                &key.secret,
                Some("one"),
                json!({}).to_string()
            )
            .await
            .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        ready.store(true, Ordering::Release);
        let (status, _, error) = call(
            &app,
            "POST",
            "/v1/sessions",
            &key.secret,
            Some("one"),
            sensitive.into(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!String::from_utf8(error).unwrap().contains(sensitive));
        assert_eq!(
            call(
                &app,
                "POST",
                "/v1/sessions",
                &key.secret,
                Some("one"),
                "x".repeat(257 * 1024)
            )
            .await
            .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            call(
                &app,
                "PATCH",
                "/v1/sessions",
                &key.secret,
                None,
                String::new()
            )
            .await
            .0,
            StatusCode::METHOD_NOT_ALLOWED
        );
        workers.shutdown().await;
    }
    #[tokio::test]
    async fn v2_torrent_routes_preserve_v1_and_reject_unscoped_or_open_ack_bodies() {
        let (_root, workers, principal) = fixture(false).await;
        let mut spec = principal.key.spec.clone();
        spec.scopes.push(Scope::Capabilities);
        let issued = workers.credentials.issue(BOOTSTRAP, spec, 0).unwrap();
        let app = router(Api {
            media_origins: Arc::from([]),
            workers: workers.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            media_healthy: true,
        });
        let (status, _, protocol) = call(
            &app,
            "GET",
            "/v2/torrent-runtime-protocol",
            &issued.secret,
            None,
            String::new(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&protocol).unwrap(),
            serde_json::json!({"version":2,"first_frame_ack":false})
        );
        let body = serde_json::to_string(&crate::workers::tests::request(3840)).unwrap();
        let (status, _, _) = call(
            &app,
            "POST",
            "/v2/torrent-sessions",
            &issued.secret,
            Some("modern-http"),
            body.clone(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "v2 selects decoder acknowledgement and requires a torrent input"
        );
        let (status, _, _) = call(
            &app,
            "POST",
            "/v1/sessions",
            &issued.secret,
            Some("legacy-http"),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        for body in ["{\"source\":\"private\"}", "[]"] {
            let (status, _, _) = call(
                &app,
                "POST",
                "/v2/torrent-sessions/unknown/first-frame",
                &issued.secret,
                None,
                body.into(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let (status, _, _) = call(
            &app,
            "POST",
            "/v2/torrent-sessions/unknown/first-frame",
            &issued.secret,
            None,
            "{}".into(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn deferred_viewer_prepares_then_activates_without_occupying_input_until_handoff() {
        let (root, workers, p) = fixture(false).await;
        let app = router(Api {
            media_origins: Arc::from([]),
            workers: workers.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            media_healthy: true,
        });
        let mut spec = p.key.spec.clone();
        spec.scopes.push(Scope::Capabilities);
        let (status, _, issued) = call(
            &app,
            "POST",
            "/v1/keys",
            BOOTSTRAP,
            None,
            serde_json::to_string(&spec).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let issued: Value = serde_json::from_slice(&issued).unwrap();
        let key = issued["secret"].as_str().unwrap();
        let (_, _, capabilities) =
            call(&app, "GET", "/v1/capabilities", key, None, String::new()).await;
        let capabilities: Value = serde_json::from_slice(&capabilities).unwrap();
        assert_eq!(capabilities["prepared_viewer"], true);

        let mut body = serde_json::to_value(&request(1920)).unwrap();
        body["deferred"] = json!(true);
        let body = serde_json::to_string(&body).unwrap();
        let (status, _, first) =
            call(&app, "POST", "/v1/sessions", key, Some("one"), body).await;
        assert_eq!(status, StatusCode::CREATED);
        let first: Value = serde_json::from_slice(&first).unwrap();
        assert_eq!(first["status"], "prepared");
        assert!(first.get("playback").is_none());
        assert_eq!(first["job_id"], "");
        let id = first["id"].as_str().unwrap();

        let (_, _, available) =
            call(&app, "GET", "/v1/capabilities", key, None, String::new()).await;
        let available: Value = serde_json::from_slice(&available).unwrap();
        assert_eq!(available["available"]["inputs"], 1);
        assert_eq!(available["available"]["outputs"], 1);
        assert!(
            !root.path().join("encoder.count").exists(),
            "deferred create must not start an ingest or open the upstream source"
        );

        let (status, _, renewed) = call(
            &app,
            "POST",
            &format!("/v1/sessions/{id}/renew"),
            key,
            None,
            String::new(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let renewed: Value = serde_json::from_slice(&renewed).unwrap();
        assert_eq!(renewed["status"], "prepared");

        let (status, _, ready) = call(
            &app,
            "POST",
            &format!("/v1/sessions/{id}/activate"),
            key,
            None,
            String::new(),
        )
        .await;
        assert!(status == StatusCode::OK || status == StatusCode::ACCEPTED);
        let ready: Value = serde_json::from_slice(&ready).unwrap();
        assert!(matches!(ready["status"].as_str().unwrap(), "ready" | "starting"));
        assert_eq!(ready["playback"]["id"], id);
        assert!(
            root.path().join("encoder.count").exists(),
            "activation must start the ingest"
        );

        let (status, _, _) = call(
            &app,
            "POST",
            &format!("/v1/sessions/{id}/activate"),
            key,
            None,
            String::new(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        workers.reap(now().unwrap() + 16).await.unwrap();
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn native_mp4_ts_receiver_keeps_compatible_video_in_the_hls_fallback() {
        let (root, workers, principal) = fixture(false).await;
        crate::scripts::install_script(
            &root.path().join("encoder"),
            r#"#!/bin/sh
ext=ts
for last do
    if [ "$last" = fmp4 ]; then ext=m4s; fi
done
dir=${last%/*}
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n' > "$last.tmp"
if [ "$ext" = m4s ]; then
    printf 'fixture' > "$dir/init.mp4"
    printf '#EXT-X-MAP:URI="init.mp4"\n' >> "$last.tmp"
fi
for n in 000000000 000000001 000000002; do
    printf 'fixture' > "$dir/segment-$n.$ext"
    printf '#EXTINF:2,\nsegment-%s.%s\n' "$n" "$ext" >> "$last.tmp"
done
mv "$last.tmp" "$last"
exec sleep 30
"#,
        );
        let app = router(Api {
            media_origins: Arc::from([]),
            workers: workers.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            media_healthy: true,
        });
        let (status, _, issued) = call(
            &app,
            "POST",
            "/v1/keys",
            BOOTSTRAP,
            None,
            serde_json::to_string(&principal.key.spec).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let issued: Value = serde_json::from_slice(&issued).unwrap();
        let key = issued["secret"].as_str().unwrap();
        let mut body = serde_json::to_value(request(1920)).unwrap();
        body["input"]["live"] = json!(false);
        body["output"]["protocol"] = json!("native_mp4");
        body["output"]["receiver"] = json!({
            "video": [{"codec": "h264", "max_height": 1080, "max_level": 41}]
        });
        for (case, ts_only, extension) in [("fmp4-receiver", false, ".m4s"), ("ts-receiver", true, ".ts")] {
            if ts_only {
                body["output"]["receiver"]["hls_ts_only"] = json!(true);
            }
            let (status, _, created) = call(
                &app,
                "POST",
                "/v1/sessions",
                key,
                Some(case),
                body.to_string(),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{case}");
            let created: Value = serde_json::from_slice(&created).unwrap();
            let playback = &created["playback"];
            assert_eq!(playback["format"], "hls");
            assert_eq!(playback["video_mode"], "copy");
            let (status, _, playlist) = call(
                &app,
                "GET",
                playback["url"].as_str().unwrap(),
                key,
                None,
                String::new(),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let playlist = std::str::from_utf8(&playlist).unwrap();
            assert!(playlist.lines().any(|line| line.ends_with(extension)));
            assert_eq!(playlist.contains("#EXT-X-MAP:"), !ts_only);

            let id = created["id"].as_str().unwrap();
            let path = format!("/v1/sessions/{id}");
            assert_eq!(
                call(&app, "DELETE", &path, key, None, String::new()).await.0,
                StatusCode::NO_CONTENT,
            );
            workers.reap(now().unwrap() + 16).await.unwrap();
        }

        body["output"]["receiver"]["demuxed_audio"] = json!(true);
        let (status, _, _) = call(
            &app,
            "POST",
            "/v1/sessions",
            key,
            Some("contradictory-receiver"),
            body.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        workers.shutdown().await;
    }

    #[tokio::test]
    async fn cast_receiver_per_codec_limits_control_http_session_planning() {
        let (root, workers, p) = fixture(false).await;
        let encoder = root.path().join("encoder");
        crate::scripts::install_script(
            &encoder,
            r#"#!/bin/sh
printf '%s\n' "$@" > "$0.args"
for last do :; done
dir=${last%/*}
printf 'init' > "$dir/init.mp4"
printf '#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI="init.mp4"\n' > "$last.tmp"
for n in 000000000 000000001 000000002; do
    printf 'fixture' > "$dir/segment-$n.m4s"
    printf '#EXTINF:2,\nsegment-%s.m4s\n' "$n" >> "$last.tmp"
done
mv "$last.tmp" "$last"
exec sleep 30
"#,
        );

        let app = router(Api {
            media_origins: Arc::from([]),
            workers: workers.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            media_healthy: true,
        });
        let (status, _, issued) = call(
            &app,
            "POST",
            "/v1/keys",
            BOOTSTRAP,
            None,
            serde_json::to_string(&p.key.spec).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let key = serde_json::from_slice::<Value>(&issued).unwrap()["secret"]
            .as_str()
            .unwrap()
            .to_owned();

        let receiver = json!({
            "ten_bit": true,
            "hdr": true,
            "video": [
                {"codec": "h264", "max_width": 1920, "max_height": 1080, "ten_bit": false, "hdr": false, "max_level": 42},
                {"codec": "hevc", "max_width": 3840, "max_height": 2160, "ten_bit": true, "hdr": true, "hdr_formats": ["hdr10", "dolby_vision"], "max_level": 153}
            ]
        });

        for (case, url, probe_json, expected_video_mode, expected_scale, expected_hvc1) in [
            (
                "4k-h264-scales-to-1080p",
                "https://fixture.invalid/cast-4k-h264.mkv",
                r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":3840,"height":2160,"pix_fmt":"yuv420p","profile":"High","level":51,"avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"duration":"180","format_name":"matroska,webm"}}"#,
                "encode",
                true,
                false,
            ),
            (
                "1080p-h264-level-51-above-max-level-42-encodes",
                "https://fixture.invalid/cast-1080p-h264-l51.mkv",
                r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"pix_fmt":"yuv420p","profile":"High","level":51,"avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"duration":"180","format_name":"matroska,webm"}}"#,
                "encode",
                true,
                false,
            ),
            (
                "4k-hevc-hdr-copies",
                "https://fixture.invalid/cast-4k-hevc.mkv",
                r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,"pix_fmt":"yuv420p10le","profile":"Main 10","level":153,"color_transfer":"smpte2084","avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001","field_order":"progressive"},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"duration":"180","format_name":"matroska,webm"}}"#,
                "copy",
                false,
                true,
            ),
            (
                "4k-hevc-dv5-copies-without-hvc1",
                "https://fixture.invalid/cast-4k-dv5.mkv",
                r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,"pix_fmt":"yuv420p10le","profile":"Main 10","level":153,"avg_frame_rate":"24000/1001","r_frame_rate":"24000/1001","field_order":"progressive","side_data_list":[{"side_data_type":"DOVI configuration record","dv_profile":5,"dv_bl_signal_compatibility_id":0}]},{"index":1,"codec_type":"audio","codec_name":"aac","profile":"LC","channels":2}],"format":{"duration":"180","format_name":"matroska,webm"}}"#,
                "copy",
                false,
                false,
            ),
            (
                "sound-only-has-no-picture",
                "https://fixture.invalid/cast-sound.mp3",
                r#"{"streams":[{"index":0,"codec_type":"audio","codec_name":"mp3","channels":2},{"index":1,"codec_type":"video","codec_name":"mjpeg","width":600,"height":600,"disposition":{"attached_pic":1}}],"format":{"duration":"180","format_name":"mp3"}}"#,
                "none",
                false,
                false,
            ),
        ] {
            crate::scripts::install_script(
                &root.path().join("probe"),
                format!("#!/bin/sh\nprintf '%s' '{probe_json}'\n"),
            );
            let body = json!({
                "namespace": "fixture",
                "input": {"url": url, "live": false},
                "output": {
                    "protocol": "hls",
                    "video_codecs": ["h264", "hevc"],
                    "audio_codecs": ["aac"],
                    "max_width": 3840,
                    "max_height": 2160,
                    "audio_track": null,
                    "subtitle_track": null,
                    "receiver": receiver
                },
                "position_seconds": 0
            });
            let (status, _, created) = call(
                &app,
                "POST",
                "/v1/sessions",
                &key,
                Some(case),
                body.to_string(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::CREATED,
                "{case}: {}",
                String::from_utf8_lossy(&created)
            );
            let created: Value = serde_json::from_slice(&created).unwrap();
            assert_eq!(created["playback"]["video_mode"], expected_video_mode, "{case}");
            let args = std::fs::read_to_string(root.path().join("encoder.args")).unwrap();
            if expected_scale {
                assert!(args.contains("min(iw,1920)"), "{case}: {args}");
                assert!(args.contains("min(ih,1080)"), "{case}: {args}");
            } else {
                assert_eq!(args.contains("-tag:v\nhvc1\n"), expected_hvc1, "{case}: {args}");
            }
            let id = created["id"].as_str().unwrap();
            let (status, _, _) =
                call(&app, "DELETE", &format!("/v1/sessions/{id}"), &key, None, String::new()).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{case}");
            workers.reap(now().unwrap() + 16).await.unwrap();
        }

        for (case, bad_receiver) in [
            (
                "invalid-receiver-hdr-without-ten-bit",
                json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": false, "hdr": true}]}),
            ),
            (
                "invalid-receiver-hdr-formats-without-ten-bit",
                json!({"video": [{"codec": "hevc", "max_height": 2160, "ten_bit": false, "hdr_formats": ["hdr10"]}]}),
            ),
            (
                "invalid-receiver-max-level",
                json!({"video": [{"codec": "h264", "max_height": 1080, "max_level": 5}]}),
            ),
        ] {
            let invalid = json!({
                "namespace": "fixture",
                "input": {"url": "https://fixture.invalid/bad.mkv", "live": false},
                "output": {
                    "protocol": "hls",
                    "video_codecs": ["h264", "hevc"],
                    "audio_codecs": ["aac"],
                    "max_width": 3840,
                    "max_height": 2160,
                    "audio_track": null,
                    "subtitle_track": null,
                    "receiver": bad_receiver
                },
                "position_seconds": 0
            });
            let (status, _, _) = call(
                &app,
                "POST",
                "/v1/sessions",
                &key,
                Some(case),
                invalid.to_string(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{case}");
        }
        workers.shutdown().await;
    }
}

async fn start_subtitle_sync(State(state):State<Api>,Extension(principal):Extension<Principal>,Path(id):Path<String>,body:Result<Json<crate::subtitle_sync::Start>,JsonRejection>)->Result<Json<crate::subtitle_sync::Record>,ApiError>{
    state.workers.start_subtitle_sync(&principal,&id,payload(body)?,now()?).await.map(Json).map_err(ApiError)
}
async fn subtitle_sync(State(state):State<Api>,Extension(principal):Extension<Principal>,Path(id):Path<String>)->Result<Json<crate::subtitle_sync::Record>,ApiError>{
    state.workers.subtitle_sync(&principal,&id,now()?).await.map(Json).map_err(ApiError)
}
async fn subtitle_sync_policy(State(state):State<Api>,Extension(principal):Extension<Principal>,Path(id):Path<String>,body:Result<Json<crate::subtitle_sync::Policy>,JsonRejection>)->Result<Json<crate::subtitle_sync::Record>,ApiError>{
    state.workers.subtitle_sync_policy(&principal,&id,payload(body)?,now()?).await.map(Json).map_err(ApiError)
}

async fn stop_subtitle_sync(State(state):State<Api>,Extension(principal):Extension<Principal>,Path(id):Path<String>,body:Result<Json<crate::subtitle_sync::Stop>,JsonRejection>)->Result<Json<serde_json::Value>,ApiError>{
    state.workers.stop_subtitle_sync(&principal,&id,payload(body)?,now()?).await.map(|_|Json(serde_json::json!({"ok":true}))).map_err(ApiError)
}
