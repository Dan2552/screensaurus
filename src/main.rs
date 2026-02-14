use std::{
    fs,
    io::ErrorKind,
    net::SocketAddr,
    path::PathBuf,
    ptr,
    sync::{Arc, OnceLock, RwLock},
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow};
use axum::{
    Json, Router,
    body::Body,
    extract::{
        Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, patch, post},
};
use bytes::Bytes;
use enigo::{Enigo, Key, KeyboardControllable, MouseButton, MouseControllable};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use libloading::Library;
use screenshots::Screen;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tracing::{error, info, warn};

const INDEX_HTML: &str = include_str!("web/index.html");
const FRAME_STORE_FILE: &str = "frames.json";
const SCK_LIBRARY_SOURCE: &str = "native/sck_capture.swift";
const SCK_LIBRARY_BINARY: &str = "target/libsck_capture.dylib";
const DEFAULT_JPEG_QUALITY: u8 = 62;
const MIN_JPEG_QUALITY: u8 = 20;
const MAX_JPEG_QUALITY: u8 = 90;
const DEFAULT_STREAM_SCALE: f32 = 1.0;
const MIN_STREAM_SCALE: f32 = 0.25;
const MAX_STREAM_SCALE: f32 = 1.0;
const MAX_STREAM_LONG_EDGE: u32 = 900;
const DEFAULT_STREAM_FPS: u8 = 24;
const MIN_STREAM_FPS: u8 = 8;
const MAX_STREAM_FPS: u8 = 45;

#[derive(Clone)]
struct AppState {
    frames: Arc<RwLock<Vec<PhoneFrame>>>,
    screens: Arc<RwLock<Vec<Screen>>>,
}

struct SckCaptureSession {
    api: SckApi,
    session_id: i64,
}

#[derive(Clone, Copy)]
struct SckApi {
    start_session: SckStartSessionFn,
    next_frame: SckNextFrameFn,
    stop_session: SckStopSessionFn,
    free_frame: SckFreeFrameFn,
}

type SckStartSessionFn = unsafe extern "C" fn(
    display_index: i32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    out_width: i32,
    out_height: i32,
    fps: i32,
    quality: i32,
) -> i64;
type SckNextFrameFn = unsafe extern "C" fn(
    session_id: i64,
    timeout_ms: i32,
    out_ptr: *mut *mut u8,
    out_len: *mut i32,
) -> i32;
type SckStopSessionFn = unsafe extern "C" fn(session_id: i64) -> i32;
type SckFreeFrameFn = unsafe extern "C" fn(ptr: *mut u8, len: i32);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FrameMode {
    Full,
    KeyboardOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PhoneFrame {
    id: u64,
    name: String,
    screen: usize,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    mode: FrameMode,
    #[serde(default, skip_serializing)]
    cursor_x: f32,
    #[serde(default, skip_serializing)]
    cursor_y: f32,
}

impl PhoneFrame {
    fn capture_size(&self) -> (u32, u32) {
        let effective_height = match self.mode {
            FrameMode::Full => self.height,
            FrameMode::KeyboardOnly => ((self.height as f32) * 0.56).round() as u32,
        };

        (self.width.max(1), effective_height.max(1))
    }

    fn reset_cursor_to_center(&mut self) {
        let (max_x, max_y) = self.max_local_coords();
        self.cursor_x = max_x * 0.5;
        self.cursor_y = max_y * 0.5;
    }

    fn max_local_coords(&self) -> (f32, f32) {
        let (width, height) = self.capture_size();
        (
            (width.saturating_sub(1)) as f32,
            (height.saturating_sub(1)) as f32,
        )
    }

    fn normalized_to_local(&self, x: f32, y: f32) -> (f32, f32) {
        let nx = x.clamp(0.0, 1.0);
        let ny = y.clamp(0.0, 1.0);
        let (max_x, max_y) = self.max_local_coords();
        (nx * max_x, ny * max_y)
    }

    fn clamp_local(&self, x: f32, y: f32) -> (f32, f32) {
        let (max_x, max_y) = self.max_local_coords();
        (x.clamp(0.0, max_x), y.clamp(0.0, max_y))
    }

    fn screen_from_local(&self, x: f32, y: f32) -> (i32, i32) {
        (self.x + x.round() as i32, self.y + y.round() as i32)
    }
}

#[derive(Debug, Deserialize)]
struct CreateFrameRequest {
    name: Option<String>,
    screen: Option<usize>,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    mode: FrameMode,
}

#[derive(Debug, Deserialize)]
struct UpdateFrameRequest {
    x: Option<i32>,
    y: Option<i32>,
    width: Option<u32>,
    height: Option<u32>,
    dx: Option<i32>,
    dy: Option<i32>,
    scale: Option<f32>,
}

#[derive(Debug, Deserialize, Clone, Copy)]
struct FrameImageQuery {
    q: Option<u8>,
    #[serde(alias = "s")]
    scale: Option<f32>,
    fps: Option<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MouseButtonName {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum InputEvent {
    MouseMoveDelta {
        dx: f32,
        dy: f32,
    },
    MouseMove {
        x: f32,
        y: f32,
    },
    MouseDown {
        x: f32,
        y: f32,
        button: MouseButtonName,
    },
    MouseUp {
        x: f32,
        y: f32,
        button: MouseButtonName,
    },
    MouseClick {
        button: MouseButtonName,
    },
    Scroll {
        delta_x: i32,
        delta_y: i32,
    },
    Text {
        text: String,
    },
    KeyPress {
        key: String,
    },
}

#[derive(Debug, Serialize)]
struct ApiErrorBody {
    error: String,
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status;
        let payload = Json(ApiErrorBody {
            error: self.message.clone(),
        });
        (status, payload).into_response()
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "screensaurus=info".into()),
        )
        .init();

    let frames = load_or_init_frames()?;
    let state = AppState {
        frames: Arc::new(RwLock::new(frames)),
        screens: Arc::new(RwLock::new(Screen::all().unwrap_or_default())),
    };

    let app = Router::new()
        .route("/", get(index))
        .route("/api/frames", get(list_frames).post(create_frame))
        .route("/api/frames/{id}", patch(update_frame).delete(delete_frame))
        .route("/api/frame/{id}/stream.ws", get(frame_ws))
        .route("/api/frame/{id}/stream.mjpg", get(frame_mjpeg))
        .route("/api/frame/{id}/image.jpg", get(frame_jpeg))
        .route("/api/frame/{id}/input", post(frame_input))
        .with_state(state);

    let addr: SocketAddr = "0.0.0.0:7878".parse()?;
    let listener = TcpListener::bind(addr).await?;
    info!(
        "screensaurus listening on http://{}",
        listener.local_addr()?
    );
    info!("open that URL on your phone over the same network");

    axum::serve(listener, app).await?;
    Ok(())
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn list_frames(State(state): State<AppState>) -> Result<Json<Vec<PhoneFrame>>, ApiError> {
    let frames = state
        .frames
        .read()
        .map_err(|_| ApiError::internal("frame registry lock poisoned"))?
        .clone();

    Ok(Json(frames))
}

async fn create_frame(
    State(state): State<AppState>,
    Json(request): Json<CreateFrameRequest>,
) -> Result<(StatusCode, Json<PhoneFrame>), ApiError> {
    if request.width < 60 || request.height < 60 {
        return Err(ApiError::bad_request(
            "width and height must both be at least 60",
        ));
    }

    let (frame, snapshot) = {
        let mut frames = state
            .frames
            .write()
            .map_err(|_| ApiError::internal("frame registry lock poisoned"))?;

        let next_id = frames.iter().map(|item| item.id).max().unwrap_or(0) + 1;
        let requested_name = request.name.unwrap_or_else(|| format!("Phone {}", next_id));
        let final_name = if requested_name.trim().is_empty() {
            format!("Phone {}", next_id)
        } else {
            requested_name.trim().to_owned()
        };

        let mut frame = PhoneFrame {
            id: next_id,
            name: final_name,
            screen: request.screen.unwrap_or(0),
            x: request.x,
            y: request.y,
            width: request.width,
            height: request.height,
            mode: request.mode,
            cursor_x: 0.0,
            cursor_y: 0.0,
        };
        frame.reset_cursor_to_center();

        frames.push(frame.clone());
        (frame, frames.clone())
    };

    save_frames_to_disk(&snapshot)
        .map_err(|err| ApiError::internal(format!("unable to persist frames: {err}")))?;
    Ok((StatusCode::CREATED, Json(frame)))
}

async fn delete_frame(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<StatusCode, ApiError> {
    let snapshot = {
        let mut frames = state
            .frames
            .write()
            .map_err(|_| ApiError::internal("frame registry lock poisoned"))?;

        if frames.len() <= 1 {
            return Err(ApiError::bad_request(
                "at least one frame must remain available",
            ));
        }

        let original_len = frames.len();
        frames.retain(|frame| frame.id != id);

        if frames.len() == original_len {
            return Err(ApiError::not_found(format!("frame {id} was not found")));
        }

        frames.clone()
    };

    save_frames_to_disk(&snapshot)
        .map_err(|err| ApiError::internal(format!("unable to persist frames: {err}")))?;

    Ok(StatusCode::NO_CONTENT)
}

async fn update_frame(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Json(request): Json<UpdateFrameRequest>,
) -> Result<Json<PhoneFrame>, ApiError> {
    let (updated_frame, snapshot) = {
        let mut frames = state
            .frames
            .write()
            .map_err(|_| ApiError::internal("frame registry lock poisoned"))?;

        let frame = frames
            .iter_mut()
            .find(|frame| frame.id == id)
            .ok_or_else(|| ApiError::not_found(format!("frame {id} was not found")))?;

        let mut next_x = request.x.unwrap_or(frame.x);
        let mut next_y = request.y.unwrap_or(frame.y);
        let mut next_width = request.width.unwrap_or(frame.width);
        let mut next_height = request.height.unwrap_or(frame.height);

        if next_width < 60 || next_height < 60 {
            return Err(ApiError::bad_request(
                "width and height must both be at least 60",
            ));
        }

        if let Some(dx) = request.dx {
            next_x += dx;
        }
        if let Some(dy) = request.dy {
            next_y += dy;
        }

        if let Some(scale) = request.scale {
            if !scale.is_finite() || scale <= 0.0 {
                return Err(ApiError::bad_request(
                    "scale must be a finite value greater than 0",
                ));
            }

            let old_center_x = next_x as f32 + next_width as f32 * 0.5;
            let old_center_y = next_y as f32 + next_height as f32 * 0.5;

            next_width = (next_width as f32 * scale).round().clamp(60.0, 10_000.0) as u32;
            next_height = (next_height as f32 * scale).round().clamp(60.0, 10_000.0) as u32;

            next_x = (old_center_x - next_width as f32 * 0.5).round() as i32;
            next_y = (old_center_y - next_height as f32 * 0.5).round() as i32;
        }

        frame.x = next_x;
        frame.y = next_y;
        frame.width = next_width;
        frame.height = next_height;

        let (clamped_x, clamped_y) = frame.clamp_local(frame.cursor_x, frame.cursor_y);
        frame.cursor_x = clamped_x;
        frame.cursor_y = clamped_y;

        (frame.clone(), frames.clone())
    };

    save_frames_to_disk(&snapshot)
        .map_err(|err| ApiError::internal(format!("unable to persist frames: {err}")))?;

    Ok(Json(updated_frame))
}

async fn frame_jpeg(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Query(query): Query<FrameImageQuery>,
) -> Result<Response, ApiError> {
    let frame = get_frame(&state, id)?;
    let screen = resolve_screen(&state, frame.screen)
        .map_err(|err| ApiError::internal(format!("unable to resolve display: {err}")))?;
    let bytes = tokio::task::spawn_blocking(move || capture_frame_jpeg(&frame, screen, query))
        .await
        .map_err(|join_err| ApiError::internal(format!("capture task failed: {join_err}")))?
        .map_err(|err| ApiError::internal(format!("capture failed: {err}")))?;

    let mut response = Response::new(Body::from(bytes));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn frame_ws(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Query(query): Query<FrameImageQuery>,
) -> Result<Response, ApiError> {
    get_frame(&state, id)?;
    Ok(ws.on_upgrade(move |socket| frame_ws_session(socket, state, id, query)))
}

async fn frame_mjpeg(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Query(query): Query<FrameImageQuery>,
) -> Result<Response, ApiError> {
    get_frame(&state, id)?;

    let fps = query
        .fps
        .unwrap_or(DEFAULT_STREAM_FPS)
        .clamp(MIN_STREAM_FPS, MAX_STREAM_FPS);
    let frame_interval = Duration::from_millis((1000.0 / (fps as f32)).round() as u64);
    let stream_state = state.clone();

    let stream = async_stream::stream! {
        loop {
            let started = Instant::now();

        let frame = match get_frame(&stream_state, id) {
            Ok(frame) => frame,
            Err(_) => break,
        };
        let screen = match resolve_screen(&stream_state, frame.screen) {
            Ok(screen) => screen,
            Err(err) => {
                error!("stream display resolution error for frame {id}: {err}");
                tokio::time::sleep(Duration::from_millis(40)).await;
                continue;
            }
        };

        let query_copy = query;
        let jpeg = match tokio::task::spawn_blocking(move || capture_frame_jpeg(&frame, screen, query_copy)).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(err)) => {
                error!("stream capture error for frame {id}: {err}");
                tokio::time::sleep(Duration::from_millis(40)).await;
                    continue;
                }
                Err(join_err) => {
                    error!("stream capture task failed for frame {id}: {join_err}");
                    break;
                }
            };

            let mut chunk = Vec::with_capacity(jpeg.len() + 128);
            chunk.extend_from_slice(b"--frame\r\n");
            chunk.extend_from_slice(b"Content-Type: image/jpeg\r\n");
            chunk.extend_from_slice(b"Content-Length: ");
            chunk.extend_from_slice(jpeg.len().to_string().as_bytes());
            chunk.extend_from_slice(b"\r\n\r\n");
            chunk.extend_from_slice(&jpeg);
            chunk.extend_from_slice(b"\r\n");

            yield Ok::<Bytes, std::convert::Infallible>(Bytes::from(chunk));

            let elapsed = started.elapsed();
            if elapsed < frame_interval {
                tokio::time::sleep(frame_interval - elapsed).await;
            }
        }
    };

    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("multipart/x-mixed-replace; boundary=frame"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn frame_ws_session(mut socket: WebSocket, state: AppState, id: u64, query: FrameImageQuery) {
    let initial_frame = match get_frame(&state, id) {
        Ok(frame) => frame,
        Err(_) => return,
    };

    let sck_session = match SckCaptureSession::spawn(&initial_frame, query).await {
        Ok(session) => {
            info!("using ScreenCaptureKit FFI stream for frame {}", id);
            Some(session)
        }
        Err(err) => {
            warn!(
                "ScreenCaptureKit FFI unavailable for frame {} (falling back): {}",
                id, err
            );
            None
        }
    };
    let mut last_frame: Option<Vec<u8>> = None;

    loop {
        let next_request = match socket.recv().await {
            Some(Ok(message)) => message,
            Some(Err(ws_err)) => {
                error!("ws receive failed for frame {id}: {ws_err}");
                break;
            }
            None => break,
        };

        match next_request {
            Message::Text(text) if text.as_str() == "next" => {}
            Message::Binary(_) => continue,
            Message::Ping(payload) => {
                if socket.send(Message::Pong(payload)).await.is_err() {
                    break;
                }
                continue;
            }
            Message::Pong(_) => continue,
            Message::Close(_) => break,
            _ => continue,
        }

        let jpeg = if let Some(session) = &sck_session {
            if let Some(bytes) = session.next_frame().await {
                last_frame = Some(bytes.clone());
                bytes
            } else if let Some(bytes) = last_frame.clone() {
                bytes
            } else {
                match capture_frame_once_from_state(&state, id, query).await {
                    Ok(bytes) => {
                        last_frame = Some(bytes.clone());
                        bytes
                    }
                    Err(err) => {
                        error!("ws fallback capture error for frame {id}: {err}");
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    }
                }
            }
        } else {
            match capture_frame_once_from_state(&state, id, query).await {
                Ok(bytes) => {
                    last_frame = Some(bytes.clone());
                    bytes
                }
                Err(err) => {
                    if let Some(bytes) = last_frame.clone() {
                        bytes
                    } else {
                        error!("ws capture error for frame {id}: {err}");
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    }
                }
            }
        };

        if socket
            .send(Message::Binary(Bytes::from(jpeg)))
            .await
            .is_err()
        {
            break;
        }
    }

    if let Some(session) = sck_session {
        session.shutdown().await;
    }
}

async fn frame_input(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Json(event): Json<InputEvent>,
) -> Result<StatusCode, ApiError> {
    get_frame(&state, id)?;

    let input_state = state.clone();
    tokio::task::spawn_blocking(move || apply_input_to_state(&input_state, id, event))
        .await
        .map_err(|join_err| ApiError::internal(format!("input task failed: {join_err}")))?
        .map_err(|err| ApiError::bad_request(err.to_string()))?;

    Ok(StatusCode::NO_CONTENT)
}

async fn capture_frame_once_from_state(
    state: &AppState,
    id: u64,
    query: FrameImageQuery,
) -> anyhow::Result<Vec<u8>> {
    let frame = get_frame(state, id).map_err(|err| anyhow!(err.message))?;
    let screen = resolve_screen(state, frame.screen)?;

    tokio::task::spawn_blocking(move || capture_frame_jpeg(&frame, screen, query))
        .await
        .map_err(|join_err| anyhow!("capture task failed: {join_err}"))?
}

fn get_frame(state: &AppState, id: u64) -> Result<PhoneFrame, ApiError> {
    let frames = state
        .frames
        .read()
        .map_err(|_| ApiError::internal("frame registry lock poisoned"))?;

    frames
        .iter()
        .find(|frame| frame.id == id)
        .cloned()
        .ok_or_else(|| ApiError::not_found(format!("frame {id} was not found")))
}

fn capture_frame_jpeg(
    frame: &PhoneFrame,
    screen: Screen,
    query: FrameImageQuery,
) -> anyhow::Result<Vec<u8>> {
    let (requested_width, requested_height) = frame.capture_size();
    let shot = screen
        .capture_area(frame.x, frame.y, requested_width, requested_height)
        .with_context(|| {
            format!(
                "unable to capture screen area x={} y={} w={} h={}",
                frame.x, frame.y, requested_width, requested_height
            )
        })?;

    let capture_long_edge = shot.width().max(shot.height()).max(1);
    let edge_cap_scale = if capture_long_edge > MAX_STREAM_LONG_EDGE {
        MAX_STREAM_LONG_EDGE as f32 / capture_long_edge as f32
    } else {
        1.0
    };

    let user_scale = query
        .scale
        .unwrap_or(DEFAULT_STREAM_SCALE)
        .clamp(MIN_STREAM_SCALE, MAX_STREAM_SCALE);
    let final_scale = (edge_cap_scale * user_scale).clamp(MIN_STREAM_SCALE, MAX_STREAM_SCALE);

    let processed = if final_scale < 0.999 {
        let target_width = ((shot.width() as f32) * final_scale).round().max(1.0) as u32;
        let target_height = ((shot.height() as f32) * final_scale).round().max(1.0) as u32;
        image::imageops::resize(&shot, target_width, target_height, FilterType::Triangle)
    } else {
        shot
    };

    let width = processed.width();
    let height = processed.height();
    let rgba = processed.as_raw();
    let mut rgb = vec![0_u8; (width as usize) * (height as usize) * 3];

    for (source, target) in rgba.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
        target[0] = source[0];
        target[1] = source[1];
        target[2] = source[2];
    }

    let mut jpeg = Vec::with_capacity(rgb.len() / 2);
    let quality = query
        .q
        .unwrap_or(DEFAULT_JPEG_QUALITY)
        .clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY);
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, quality);
    encoder
        .encode(&rgb, width, height, image::ColorType::Rgb8.into())
        .context("unable to encode jpeg")?;

    Ok(jpeg)
}

fn apply_input_to_state(state: &AppState, id: u64, event: InputEvent) -> anyhow::Result<()> {
    let mut frames = state
        .frames
        .write()
        .map_err(|_| anyhow!("frame registry lock poisoned"))?;

    let frame = frames
        .iter_mut()
        .find(|frame| frame.id == id)
        .ok_or_else(|| anyhow!("frame {id} was not found"))?;

    apply_input(frame, &event)
}

fn apply_input(frame: &mut PhoneFrame, event: &InputEvent) -> anyhow::Result<()> {
    const TRACKPAD_SENSITIVITY: f32 = 1.4;
    let mut enigo = Enigo::new();

    match event {
        InputEvent::MouseMoveDelta { dx, dy } => {
            let (width, height) = frame.capture_size();
            let delta_x = dx.clamp(-1.0, 1.0) * (width as f32) * TRACKPAD_SENSITIVITY;
            let delta_y = dy.clamp(-1.0, 1.0) * (height as f32) * TRACKPAD_SENSITIVITY;
            let target_x = frame.cursor_x + delta_x;
            let target_y = frame.cursor_y + delta_y;
            move_cursor_within_frame(frame, target_x, target_y, &mut enigo);
        }
        InputEvent::MouseMove { x, y } => {
            let (local_x, local_y) = frame.normalized_to_local(*x, *y);
            move_cursor_within_frame(frame, local_x, local_y, &mut enigo);
        }
        InputEvent::MouseDown { x, y, button } => {
            let (local_x, local_y) = frame.normalized_to_local(*x, *y);
            move_cursor_within_frame(frame, local_x, local_y, &mut enigo);
            enigo.mouse_down(map_mouse_button(button));
        }
        InputEvent::MouseUp { x, y, button } => {
            let (local_x, local_y) = frame.normalized_to_local(*x, *y);
            move_cursor_within_frame(frame, local_x, local_y, &mut enigo);
            enigo.mouse_up(map_mouse_button(button));
        }
        InputEvent::MouseClick { button } => {
            let (mx, my) = frame.screen_from_local(frame.cursor_x, frame.cursor_y);
            enigo.mouse_move_to(mx, my);
            enigo.mouse_click(map_mouse_button(button));
        }
        InputEvent::Scroll { delta_x, delta_y } => {
            if *delta_x != 0 {
                enigo.mouse_scroll_x(*delta_x);
            }
            if *delta_y != 0 {
                enigo.mouse_scroll_y(*delta_y);
            }
        }
        InputEvent::Text { text } => {
            if !text.is_empty() {
                enigo.key_sequence(text);
            }
        }
        InputEvent::KeyPress { key } => {
            if let Some(mapped) = map_key(key) {
                enigo.key_click(mapped);
            } else if key.chars().count() == 1 {
                enigo.key_sequence(key);
            } else {
                error!("unsupported key press payload: {key}");
            }
        }
    }

    Ok(())
}

fn move_cursor_within_frame(frame: &mut PhoneFrame, local_x: f32, local_y: f32, enigo: &mut Enigo) {
    let (clamped_x, clamped_y) = frame.clamp_local(local_x, local_y);
    frame.cursor_x = clamped_x;
    frame.cursor_y = clamped_y;

    let (screen_x, screen_y) = frame.screen_from_local(clamped_x, clamped_y);
    enigo.mouse_move_to(screen_x, screen_y);
}

fn map_mouse_button(button: &MouseButtonName) -> MouseButton {
    match button {
        MouseButtonName::Left => MouseButton::Left,
        MouseButtonName::Right => MouseButton::Right,
        MouseButtonName::Middle => MouseButton::Middle,
    }
}

fn map_key(key: &str) -> Option<Key> {
    match key.to_ascii_lowercase().as_str() {
        "enter" => Some(Key::Return),
        "backspace" => Some(Key::Backspace),
        "tab" => Some(Key::Tab),
        "escape" | "esc" => Some(Key::Escape),
        "space" => Some(Key::Space),
        "arrowup" => Some(Key::UpArrow),
        "arrowdown" => Some(Key::DownArrow),
        "arrowleft" => Some(Key::LeftArrow),
        "arrowright" => Some(Key::RightArrow),
        "delete" => Some(Key::Delete),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" => Some(Key::PageUp),
        "pagedown" => Some(Key::PageDown),
        _ => None,
    }
}

fn resolve_screen(state: &AppState, preferred_index: usize) -> anyhow::Result<Screen> {
    if let Ok(cached) = state.screens.read() {
        if let Some(screen) = select_screen(&cached, preferred_index) {
            return Ok(screen);
        }
    }

    let refreshed = Screen::all().context("unable to list displays")?;
    let selected = select_screen(&refreshed, preferred_index)
        .ok_or_else(|| anyhow!("no display available"))?;

    if let Ok(mut cached) = state.screens.write() {
        *cached = refreshed;
    }

    Ok(selected)
}

fn select_screen(screens: &[Screen], preferred_index: usize) -> Option<Screen> {
    screens
        .get(preferred_index)
        .copied()
        .or_else(|| screens.first().copied())
}

impl SckCaptureSession {
    async fn spawn(frame: &PhoneFrame, query: FrameImageQuery) -> anyhow::Result<Self> {
        let api = sck_api().ok_or_else(|| anyhow!("ScreenCaptureKit dylib could not be loaded"))?;

        let quality = query
            .q
            .unwrap_or(DEFAULT_JPEG_QUALITY)
            .clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY);
        let fps = query
            .fps
            .unwrap_or(DEFAULT_STREAM_FPS)
            .clamp(MIN_STREAM_FPS, MAX_STREAM_FPS);

        let (capture_width, capture_height) = frame.capture_size();
        let requested_scale = query
            .scale
            .unwrap_or(DEFAULT_STREAM_SCALE)
            .clamp(MIN_STREAM_SCALE, MAX_STREAM_SCALE);
        let capture_long_edge = capture_width.max(capture_height).max(1);
        let edge_cap_scale = if capture_long_edge > MAX_STREAM_LONG_EDGE {
            MAX_STREAM_LONG_EDGE as f32 / capture_long_edge as f32
        } else {
            1.0
        };
        let final_scale =
            (requested_scale * edge_cap_scale).clamp(MIN_STREAM_SCALE, MAX_STREAM_SCALE);
        let output_width = ((capture_width as f32) * final_scale).round().max(1.0) as u32;
        let output_height = ((capture_height as f32) * final_scale).round().max(1.0) as u32;

        let display_index =
            i32::try_from(frame.screen).context("display index does not fit in i32")?;
        let capture_width =
            i32::try_from(capture_width).context("capture width does not fit in i32")?;
        let capture_height =
            i32::try_from(capture_height).context("capture height does not fit in i32")?;
        let output_width =
            i32::try_from(output_width).context("output width does not fit in i32")?;
        let output_height =
            i32::try_from(output_height).context("output height does not fit in i32")?;
        let frame_x = frame.x;
        let frame_y = frame.y;

        let session_id = tokio::task::spawn_blocking(move || unsafe {
            (api.start_session)(
                display_index,
                frame_x,
                frame_y,
                capture_width,
                capture_height,
                output_width,
                output_height,
                i32::from(fps),
                i32::from(quality),
            )
        })
        .await
        .map_err(|join_err| anyhow!("failed to start ScreenCaptureKit session: {join_err}"))?;

        if session_id <= 0 {
            return Err(anyhow!(
                "ScreenCaptureKit session startup failed (session id {})",
                session_id
            ));
        }

        let session = Self { api, session_id };

        let warmup_deadline = Instant::now() + Duration::from_secs(2);
        let mut ready = false;
        while Instant::now() < warmup_deadline {
            if session.next_frame().await.is_some() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        if !ready {
            session.shutdown().await;
            return Err(anyhow!(
                "timed out waiting for first ScreenCaptureKit frame"
            ));
        }

        Ok(session)
    }

    async fn next_frame(&self) -> Option<Vec<u8>> {
        let api = self.api;
        let session_id = self.session_id;
        tokio::task::spawn_blocking(move || {
            let mut frame_ptr: *mut u8 = ptr::null_mut();
            let mut frame_len: i32 = 0;
            let status =
                unsafe { (api.next_frame)(session_id, 120, &mut frame_ptr, &mut frame_len) };

            if status != 1 || frame_ptr.is_null() || frame_len <= 0 || frame_len > 15_000_000 {
                if !frame_ptr.is_null() {
                    unsafe { (api.free_frame)(frame_ptr, frame_len.max(0)) };
                }
                return None;
            }

            let frame = unsafe {
                std::slice::from_raw_parts(frame_ptr as *const u8, frame_len as usize).to_vec()
            };
            unsafe { (api.free_frame)(frame_ptr, frame_len) };
            Some(frame)
        })
        .await
        .ok()
        .flatten()
    }

    async fn shutdown(self) {
        let api = self.api;
        let session_id = self.session_id;
        let _ = tokio::task::spawn_blocking(move || unsafe {
            (api.stop_session)(session_id);
        })
        .await;
    }
}

fn sck_api() -> Option<SckApi> {
    static CACHED: OnceLock<Option<SckApi>> = OnceLock::new();
    CACHED
        .get_or_init(|| match load_sck_api() {
            Ok(api) => Some(api),
            Err(err) => {
                warn!("unable to prepare ScreenCaptureKit dylib: {}", err);
                None
            }
        })
        .clone()
}

fn load_sck_api() -> anyhow::Result<SckApi> {
    let library_path = ensure_sck_library_binary()?;
    let library = unsafe { Library::new(&library_path) }.with_context(|| {
        format!(
            "unable to load ScreenCaptureKit dylib {}",
            library_path.display()
        )
    })?;

    let start_session = unsafe {
        *library
            .get::<SckStartSessionFn>(b"sck_start_session\0")
            .context("missing symbol sck_start_session")?
    };
    let next_frame = unsafe {
        *library
            .get::<SckNextFrameFn>(b"sck_next_frame\0")
            .context("missing symbol sck_next_frame")?
    };
    let stop_session = unsafe {
        *library
            .get::<SckStopSessionFn>(b"sck_stop_session\0")
            .context("missing symbol sck_stop_session")?
    };
    let free_frame = unsafe {
        *library
            .get::<SckFreeFrameFn>(b"sck_free_frame\0")
            .context("missing symbol sck_free_frame")?
    };

    // Keep the dylib loaded for the life of the process.
    let _ = Box::leak(Box::new(library));

    Ok(SckApi {
        start_session,
        next_frame,
        stop_session,
        free_frame,
    })
}

fn ensure_sck_library_binary() -> anyhow::Result<PathBuf> {
    let source_path = PathBuf::from(SCK_LIBRARY_SOURCE);
    if !source_path.exists() {
        return Err(anyhow!(
            "ScreenCaptureKit source missing at {}",
            source_path.display()
        ));
    }

    let binary_path = PathBuf::from(SCK_LIBRARY_BINARY);
    if let Some(parent) = binary_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "unable to create library output directory {}",
                parent.display()
            )
        })?;
    }

    let needs_build = match fs::metadata(&binary_path) {
        Ok(bin_meta) => {
            let src_meta = fs::metadata(&source_path).with_context(|| {
                format!(
                    "unable to read ScreenCaptureKit source metadata {}",
                    source_path.display()
                )
            })?;
            let src_modified = src_meta.modified().ok();
            let bin_modified = bin_meta.modified().ok();
            match (src_modified, bin_modified) {
                (Some(src_time), Some(bin_time)) => src_time > bin_time,
                _ => true,
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => true,
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "unable to stat ScreenCaptureKit dylib {}",
                    binary_path.display()
                )
            });
        }
    };

    if needs_build {
        let status = std::process::Command::new("xcrun")
            .arg("swiftc")
            .arg("-O")
            .arg("-parse-as-library")
            .arg("-emit-library")
            .arg("-module-name")
            .arg("sck_capture")
            .arg(&source_path)
            .arg("-o")
            .arg(&binary_path)
            .status()
            .context("failed to run xcrun swiftc for ScreenCaptureKit dylib")?;

        if !status.success() {
            return Err(anyhow!(
                "swiftc failed while building ScreenCaptureKit dylib: {}",
                status
            ));
        }
    }

    Ok(binary_path)
}

fn frame_store_path() -> PathBuf {
    PathBuf::from(FRAME_STORE_FILE)
}

fn load_or_init_frames() -> anyhow::Result<Vec<PhoneFrame>> {
    let path = frame_store_path();

    let mut frames = match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Vec<PhoneFrame>>(&bytes) {
            Ok(loaded) => loaded,
            Err(parse_err) => {
                warn!(
                    "unable to parse {}, loading defaults instead: {}",
                    path.display(),
                    parse_err
                );
                default_frames()?
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => default_frames()?,
        Err(err) => {
            return Err(err)
                .with_context(|| format!("unable to read frame store {}", path.display()));
        }
    };

    if frames.is_empty() {
        warn!("{} had no frames, loading defaults", path.display());
        frames = default_frames()?;
    }

    normalize_frames_for_runtime(&mut frames);
    save_frames_to_disk(&frames)
        .with_context(|| format!("unable to initialize frame store {}", path.display()))?;
    Ok(frames)
}

fn normalize_frames_for_runtime(frames: &mut [PhoneFrame]) {
    for (index, frame) in frames.iter_mut().enumerate() {
        if frame.id == 0 {
            frame.id = (index as u64) + 1;
        }

        if frame.name.trim().is_empty() {
            frame.name = format!("Phone {}", frame.id);
        } else {
            frame.name = frame.name.trim().to_owned();
        }

        frame.width = frame.width.max(60);
        frame.height = frame.height.max(60);
        frame.reset_cursor_to_center();
    }
}

fn save_frames_to_disk(frames: &[PhoneFrame]) -> anyhow::Result<()> {
    let path = frame_store_path();
    let temp_path = path.with_extension("json.tmp");

    let json = serde_json::to_vec_pretty(frames)
        .with_context(|| format!("unable to serialize frames for {}", path.display()))?;

    fs::write(&temp_path, json).with_context(|| {
        format!(
            "unable to write temporary frame file {}",
            temp_path.display()
        )
    })?;
    fs::rename(&temp_path, &path).with_context(|| {
        format!(
            "unable to move temporary frame file {} to {}",
            temp_path.display(),
            path.display()
        )
    })?;

    Ok(())
}

fn default_frames() -> anyhow::Result<Vec<PhoneFrame>> {
    let screens = Screen::all().context("unable to list displays")?;
    let primary = screens
        .first()
        .ok_or_else(|| anyhow!("no display available"))?;
    let info = primary.display_info;

    let base_width = (info.width as u32 / 5).clamp(220, 430);
    let base_height = ((base_width as f32) * (19.5 / 9.0)).round() as u32;
    let left_x = info.x + 40;
    let top_y = info.y + 80;

    let mut primary_frame = PhoneFrame {
        id: 1,
        name: "Phone 1".to_owned(),
        screen: 0,
        x: left_x,
        y: top_y,
        width: base_width,
        height: base_height,
        mode: FrameMode::Full,
        cursor_x: 0.0,
        cursor_y: 0.0,
    };
    primary_frame.reset_cursor_to_center();

    let mut keyboard_frame = PhoneFrame {
        id: 2,
        name: "Keyboard".to_owned(),
        screen: 0,
        x: left_x + base_width as i32 + 24,
        y: top_y,
        width: base_width,
        height: base_height,
        mode: FrameMode::KeyboardOnly,
        cursor_x: 0.0,
        cursor_y: 0.0,
    };
    keyboard_frame.reset_cursor_to_center();

    Ok(vec![primary_frame, keyboard_frame])
}
