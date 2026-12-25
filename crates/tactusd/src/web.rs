//! Embedded mobile Web UI HTTP & WebSocket server (`axum` on `tokio`).
//!
//! Standalone iOS Home Screen PWAs keep an isolated WebKit cache and remain suspended across
//! `tactusd` upgrades, so HTML/CSS/JS/manifest responses enforce `Cache-Control: no-store` and
//! embed a `?v=<ui_hash>` FNV-1a digest over *all* assets (including icons) alongside `/healthz`
//! hash-mismatch auto-reload in `app.js`. WebSocket sockets enable `TCP_NODELAY` so beat-crossing
//! telemetry pushes reach clients without Nagle delay.
//!
//! `/display` (landscape touchscreen UI) and `/api/system*` (backlight brightness and
//! shutdown/reboot) are for the board's own local display only: handlers require a loopback
//! peer address (`ConnectInfo`), and mutating endpoints require a JSON body (so cross-site form
//! posts cannot trigger them).

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::ListenerExt;
use axum::{Json, Router};
use tactus_protocol::EngineCommand;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::control::ControlHandle;
use crate::log::{log_error, log_info, log_warn};
use crate::system::{self, PowerAction};

const MAX_WS_CLIENTS: usize = 16;
const MAX_WS_MSG_BYTES: usize = 4096;
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const WS_CMD_TIMEOUT: Duration = Duration::from_secs(1);
const WS_PING_INTERVAL: Duration = Duration::from_secs(15);
// Let the `202 Accepted` response reach the local display before logind tears everything down.
const POWER_ACTION_DELAY: Duration = Duration::from_millis(400);

const INDEX_HTML: &str = include_str!("../web/index.html");
const DISPLAY_HTML: &str = include_str!("../web/display.html");
const DISPLAY_CSS: &str = include_str!("../web/display.css");
const DISPLAY_JS: &str = include_str!("../web/display.js");
const STYLE_CSS: &str = include_str!("../web/style.css");
const APP_JS: &str = include_str!("../web/app.js");
const MANIFEST_JSON: &str = include_str!("../web/manifest.webmanifest");
const ICON_SVG: &str = include_str!("../web/icon.svg");
const APPLE_TOUCH_ICON_PNG: &[u8] = include_bytes!("../web/apple-touch-icon.png");

type PowerExecutor = Arc<dyn Fn(PowerAction) -> std::io::Result<()> + Send + Sync>;

/// Host integration for local-display system controls (overridable in tests).
#[derive(Clone)]
pub struct SystemControls {
    backlight_class_dir: PathBuf,
    power_enabled: bool,
    power_exec: PowerExecutor,
    /// Brightness to restore while the display is auto-dimmed (`None` = not dimmed).
    dim_saved: Arc<std::sync::Mutex<Option<u32>>>,
    /// Host health sources for `/api/system/stats`.
    proc_stat: PathBuf,
    thermal_temp: PathBuf,
    hwmon_class_dir: PathBuf,
    /// Previous CPU sample; load is reported over the interval between stats requests.
    cpu_prev: Arc<std::sync::Mutex<Option<system::CpuTimes>>>,
    /// Access point reader (spawns `iw`; overridable in tests) and its last cached result.
    ap_reader: Arc<dyn Fn() -> Option<system::ApStatus> + Send + Sync>,
    ap_cache: Arc<std::sync::Mutex<Option<CachedAp>>>,
}

/// Last access point reading and when it was taken.
type CachedAp = (std::time::Instant, Option<system::ApStatus>);

/// Re-query the access point at most this often (each query spawns `iw` twice).
const AP_STATUS_TTL: Duration = Duration::from_secs(5);

impl Default for SystemControls {
    fn default() -> Self {
        Self {
            backlight_class_dir: PathBuf::from(system::BACKLIGHT_CLASS_DIR),
            power_enabled: system::power_supported(),
            power_exec: Arc::new(system::run_power_action),
            dim_saved: Arc::default(),
            proc_stat: PathBuf::from(system::PROC_STAT),
            thermal_temp: PathBuf::from(system::THERMAL_TEMP),
            hwmon_class_dir: PathBuf::from(system::HWMON_CLASS_DIR),
            cpu_prev: Arc::default(),
            ap_reader: Arc::new(|| system::read_ap_status(system::AP_INTERFACE)),
            ap_cache: Arc::default(),
        }
    }
}

#[derive(Clone)]
struct WebAppState {
    control: ControlHandle,
    shutdown_rx: watch::Receiver<bool>,
    active_ws_clients: Arc<AtomicUsize>,
    system: SystemControls,
}

struct WsClientGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for WsClientGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_ws_slot(counter: &Arc<AtomicUsize>) -> Option<WsClientGuard> {
    let mut curr = counter.load(Ordering::Acquire);
    while curr < MAX_WS_CLIENTS {
        match counter.compare_exchange_weak(curr, curr + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                return Some(WsClientGuard {
                    counter: Arc::clone(counter),
                });
            }
            Err(actual) => curr = actual,
        }
    }
    None
}

// INVARIANT: Hash *every* embedded Web UI asset (including SVG/PNG icons) so any UI or icon
// update changes `ui_asset_hash()` for `?v=<hash>` URLs and `/healthz` auto-reload on iOS PWAs.
fn ui_asset_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
        const FNV_PRIME: u64 = 0x0100_0000_01b3;
        let mut h = FNV_OFFSET_BASIS;
        for chunk in [
            INDEX_HTML.as_bytes(),
            DISPLAY_HTML.as_bytes(),
            DISPLAY_CSS.as_bytes(),
            DISPLAY_JS.as_bytes(),
            STYLE_CSS.as_bytes(),
            APP_JS.as_bytes(),
            MANIFEST_JSON.as_bytes(),
            ICON_SVG.as_bytes(),
            APPLE_TOUCH_ICON_PNG,
        ] {
            for &b in chunk {
                h ^= u64::from(b);
                h = h.wrapping_mul(FNV_PRIME);
            }
            h ^= 0xff;
            h = h.wrapping_mul(FNV_PRIME);
        }
        format!("{h:016x}")
    })
}

// Rewrite asset references in an HTML page with `?v=<ui_hash>` and inject `<meta name="tactus-ui-hash">`.
fn render_html(source: &str) -> Vec<u8> {
    let hash = ui_asset_hash();
    let meta = format!("  <meta name=\"tactus-ui-hash\" content=\"{hash}\">\n</head>");
    let mut html = source.to_string();
    for (attr, path) in [
        ("href", "/style.css"),
        ("src", "/app.js"),
        ("href", "/display.css"),
        ("src", "/display.js"),
        ("href", "/manifest.webmanifest"),
        ("href", "/icon.svg"),
        ("href", "/apple-touch-icon.png"),
    ] {
        html = html.replace(
            &format!("{attr}=\"{path}\""),
            &format!("{attr}=\"{path}?v={hash}\""),
        );
    }
    html.replacen("</head>", &meta, 1).into_bytes()
}

fn rendered_index_html() -> &'static [u8] {
    static RENDERED: OnceLock<Vec<u8>> = OnceLock::new();
    RENDERED.get_or_init(|| render_html(INDEX_HTML))
}

fn rendered_display_html() -> &'static [u8] {
    static RENDERED: OnceLock<Vec<u8>> = OnceLock::new();
    RENDERED.get_or_init(|| render_html(DISPLAY_HTML))
}

// Version icon paths inside `/manifest.webmanifest` with `?v=<ui_hash>` for Home Screen launches.
fn rendered_manifest_json() -> &'static [u8] {
    static RENDERED: OnceLock<Vec<u8>> = OnceLock::new();
    RENDERED.get_or_init(|| {
        let hash = ui_asset_hash();
        MANIFEST_JSON
            .replace(
                "\"/apple-touch-icon.png\"",
                &format!("\"/apple-touch-icon.png?v={hash}\""),
            )
            .replace("\"/icon.svg\"", &format!("\"/icon.svg?v={hash}\""))
            .into_bytes()
    })
}

// Serve core Web UI shell assets with `no-store` so iOS standalone WebKit never serves stale code.
fn no_store_asset(content_type: &'static str, body: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
            (header::PRAGMA, "no-cache"),
            (header::EXPIRES, "0"),
        ],
        body,
    )
        .into_response()
}

fn static_asset(
    content_type: &'static str,
    cache_control: &'static str,
    body: &'static [u8],
) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, cache_control),
        ],
        body,
    )
        .into_response()
}

/// Construct the `axum` router serving the embedded mobile UI, REST state, and `/ws`.
pub fn build_router(control: ControlHandle, shutdown_rx: watch::Receiver<bool>) -> Router {
    build_router_with_system(control, shutdown_rx, SystemControls::default())
}

fn build_router_with_system(
    control: ControlHandle,
    shutdown_rx: watch::Receiver<bool>,
    system: SystemControls,
) -> Router {
    let state = WebAppState {
        control,
        shutdown_rx,
        active_ws_clients: Arc::new(AtomicUsize::new(0)),
        system,
    };

    Router::new()
        .route(
            "/",
            get(|| async { no_store_asset("text/html; charset=utf-8", rendered_index_html()) }),
        )
        .route(
            "/style.css",
            get(|| async { no_store_asset("text/css; charset=utf-8", STYLE_CSS.as_bytes()) }),
        )
        .route(
            "/app.js",
            get(|| async {
                no_store_asset("application/javascript; charset=utf-8", APP_JS.as_bytes())
            }),
        )
        .route(
            "/manifest.webmanifest",
            get(|| async {
                no_store_asset(
                    "application/manifest+json; charset=utf-8",
                    rendered_manifest_json(),
                )
            }),
        )
        .route(
            "/icon.svg",
            get(|| async {
                static_asset(
                    "image/svg+xml",
                    "public, max-age=86400",
                    ICON_SVG.as_bytes(),
                )
            }),
        )
        .route(
            "/apple-touch-icon.png",
            get(|| async {
                static_asset("image/png", "public, max-age=86400", APPLE_TOUCH_ICON_PNG)
            }),
        )
        .route("/display", get(display_page))
        .route(
            "/display.css",
            get(|| async { no_store_asset("text/css; charset=utf-8", DISPLAY_CSS.as_bytes()) }),
        )
        .route(
            "/display.js",
            get(|| async {
                no_store_asset(
                    "application/javascript; charset=utf-8",
                    DISPLAY_JS.as_bytes(),
                )
            }),
        )
        .route("/api/state", get(api_state))
        .route("/healthz", get(healthz))
        .route("/ws", get(ws_upgrade))
        .route("/api/system", get(api_system))
        .route("/api/system/brightness", post(api_system_brightness))
        .route("/api/system/power", post(api_system_power))
        .route("/api/system/dim", post(api_system_dim))
        .route("/api/system/stats", get(api_system_stats))
        .with_state(state)
}

/// Bind and spawn the embedded Web UI HTTP/WebSocket server on the `tokio` runtime.
///
/// Binding failure is logged and returns `None` so headless RT sync continues unaffected.
pub async fn spawn_web_server(
    listen_addr: &str,
    control: ControlHandle,
    shutdown_rx: watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    let listener = match TcpListener::bind(listen_addr).await {
        Ok(l) => l,
        Err(err) => {
            log_error!("failed to bind web UI on {listen_addr}: {err}; continuing headless");
            return None;
        }
    };

    let bound_addr = listener
        .local_addr()
        .map_or_else(|_| listen_addr.to_string(), |a| a.to_string());
    log_info!("web UI listening on http://{bound_addr}");

    // Keep `TCP_NODELAY` enabled so small WebSocket beat-crossing frames flush immediately.
    let listener = listener.tap_io(|tcp_stream| {
        if let Err(err) = tcp_stream.set_nodelay(true) {
            log_warn!("failed to set TCP_NODELAY on web client socket: {err}");
        }
    });

    let router = build_router(control, shutdown_rx.clone());
    let mut graceful_rx = shutdown_rx;
    let handle = tokio::spawn(async move {
        let service = router.into_make_service_with_connect_info::<SocketAddr>();
        let server = axum::serve(listener, service).with_graceful_shutdown(async move {
            wait_shutdown(&mut graceful_rx).await;
        });
        if let Err(err) = server.await {
            log_error!("web UI server stopped with error: {err}");
        }
    });

    Some(handle)
}

async fn api_state(State(state): State<WebAppState>) -> Response {
    let snapshot = state.control.state_rx.borrow().clone();
    ([(header::CACHE_CONTROL, "no-store")], Json(snapshot)).into_response()
}

async fn healthz() -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "status": "ok",
            "version": env!("CARGO_PKG_VERSION"),
            "ui_hash": ui_asset_hash(),
        })),
    )
        .into_response()
}

// Only the board's own display (loopback peer) may use system controls; unknown peers are remote.
fn is_local_peer(parts: &Parts) -> bool {
    parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(addr)| is_loopback(addr.ip()))
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

// The landscape display UI is only served to the board's own screen; other clients get the
// regular mobile Web UI.
async fn display_page(parts: Parts) -> Response {
    if !is_local_peer(&parts) {
        return (
            StatusCode::SEE_OTHER,
            [(header::LOCATION, "/"), (header::CACHE_CONTROL, "no-store")],
        )
            .into_response();
    }
    no_store_asset("text/html; charset=utf-8", rendered_display_html())
}

fn system_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "error": message })),
    )
        .into_response()
}

async fn read_backlight_info(class_dir: PathBuf) -> Option<system::Backlight> {
    tokio::task::spawn_blocking(move || {
        system::find_backlight(&class_dir).and_then(|dev| system::read_backlight(&dev).ok())
    })
    .await
    .ok()
    .flatten()
}

async fn api_system(State(state): State<WebAppState>, parts: Parts) -> Response {
    if !is_local_peer(&parts) {
        return (
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "local": false })),
        )
            .into_response();
    }
    let dim_saved = *lock_or_recover(&state.system.dim_saved);
    let backlight = read_backlight_info(state.system.backlight_class_dir.clone())
        .await
        .map(|b| {
            // While dimmed, report the brightness the next touch restores, not the dim level.
            let brightness = dim_saved.map_or(b.brightness, |saved| saved.clamp(b.min, b.max));
            serde_json::json!({ "brightness": brightness, "max": b.max, "min": b.min })
        });
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "local": true,
            "backlight": backlight,
            "power": state.system.power_enabled,
            "dimmed": dim_saved.is_some(),
        })),
    )
        .into_response()
}

async fn api_system_brightness(
    State(state): State<WebAppState>,
    parts: Parts,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !is_local_peer(&parts) {
        return system_error(StatusCode::FORBIDDEN, "local display only");
    }
    let Some(value) = body
        .get("value")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
    else {
        return system_error(StatusCode::BAD_REQUEST, "expected {\"value\": <integer>}");
    };
    let class_dir = state.system.backlight_class_dir.clone();
    let dim_saved = Arc::clone(&state.system.dim_saved);
    let result = tokio::task::spawn_blocking(move || {
        let dev = find_backlight_or_err(&class_dir)?;
        let applied = system::write_backlight(&dev, value)?;
        // An explicit brightness choice ends any auto-dim.
        *lock_or_recover(&dim_saved) = None;
        Ok(applied)
    })
    .await;
    backlight_response(
        result,
        |applied| serde_json::json!({ "brightness": applied }),
    )
}

fn find_backlight_or_err(class_dir: &std::path::Path) -> std::io::Result<PathBuf> {
    system::find_backlight(class_dir)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no backlight device"))
}

fn backlight_response<T>(
    result: Result<std::io::Result<T>, tokio::task::JoinError>,
    body: impl FnOnce(T) -> serde_json::Value,
) -> Response {
    match result {
        Ok(Ok(value)) => ([(header::CACHE_CONTROL, "no-store")], Json(body(value))).into_response(),
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            system_error(StatusCode::NOT_FOUND, "no backlight device")
        }
        Ok(Err(err)) => {
            log_warn!("failed to set backlight brightness: {err}");
            system_error(StatusCode::INTERNAL_SERVER_ERROR, "brightness write failed")
        }
        Err(_) => system_error(StatusCode::INTERNAL_SERVER_ERROR, "brightness task failed"),
    }
}

/// Host health for the local display's top bar: CPU busy percentage since the previous
/// request (`null` on the first one), SoC temperature in °C, and the live Raspberry Pi
/// under-voltage alarm. Each field is `null` when the host lacks the sensor.
async fn api_system_stats(State(state): State<WebAppState>, parts: Parts) -> Response {
    if !is_local_peer(&parts) {
        return system_error(StatusCode::FORBIDDEN, "local display only");
    }
    let sys = state.system.clone();
    let stats = tokio::task::spawn_blocking(move || {
        let cpu_pct = system::read_cpu_times(&sys.proc_stat).ok().and_then(|now| {
            let prev = lock_or_recover(&sys.cpu_prev).replace(now);
            prev.and_then(|prev| system::cpu_percent(prev, now))
        });
        let temp_c = system::read_temp_c(&sys.thermal_temp).ok();
        let undervoltage = system::read_undervoltage(&sys.hwmon_class_dir);
        let ap = {
            let mut cache = lock_or_recover(&sys.ap_cache);
            match &*cache {
                Some((at, ap)) if at.elapsed() < AP_STATUS_TTL => ap.clone(),
                _ => {
                    let ap = (sys.ap_reader)();
                    *cache = Some((std::time::Instant::now(), ap.clone()));
                    ap
                }
            }
        };
        let ap = ap.map(|ap| {
            serde_json::json!({
                "active": ap.active,
                "ssid": ap.ssid,
                "channel": ap.channel,
                "clients": ap.clients,
            })
        });
        serde_json::json!({
            "cpu_pct": cpu_pct.map(|v| (v * 10.0).round() / 10.0),
            "temp_c": temp_c.map(|v| (v * 10.0).round() / 10.0),
            "undervoltage": undervoltage,
            "ap": ap,
        })
    })
    .await;
    match stats {
        Ok(body) => ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response(),
        Err(_) => system_error(StatusCode::INTERNAL_SERVER_ERROR, "stats task failed"),
    }
}

fn lock_or_recover<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Auto-dim (`{"dimmed": true}`) or wake (`{"dimmed": false}`) the local display. Dimming
/// remembers the current brightness and drops to the minimum; waking restores it (or full
/// brightness if the remembered level was already the minimum, e.g. after a restart while dim).
async fn api_system_dim(
    State(state): State<WebAppState>,
    parts: Parts,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !is_local_peer(&parts) {
        return system_error(StatusCode::FORBIDDEN, "local display only");
    }
    let Some(dimmed) = body.get("dimmed").and_then(serde_json::Value::as_bool) else {
        return system_error(StatusCode::BAD_REQUEST, "expected {\"dimmed\": <bool>}");
    };
    let class_dir = state.system.backlight_class_dir.clone();
    let dim_saved = Arc::clone(&state.system.dim_saved);
    let result = tokio::task::spawn_blocking(move || {
        let dev = find_backlight_or_err(&class_dir)?;
        let mut saved = lock_or_recover(&dim_saved);
        let current = system::read_backlight(&dev)?;
        match (dimmed, *saved) {
            (true, None) => {
                *saved = Some(current.brightness);
                system::write_backlight(&dev, current.min)?;
            }
            (false, Some(level)) => {
                let target = if level <= current.min {
                    current.max
                } else {
                    level
                };
                system::write_backlight(&dev, target)?;
                *saved = None;
            }
            // Already in the requested state.
            _ => {}
        }
        let brightness = saved.unwrap_or(system::read_backlight(&dev)?.brightness);
        Ok((saved.is_some(), brightness))
    })
    .await;
    backlight_response(
        result,
        |(dimmed, brightness)| serde_json::json!({ "dimmed": dimmed, "brightness": brightness }),
    )
}

async fn api_system_power(
    State(state): State<WebAppState>,
    parts: Parts,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !is_local_peer(&parts) {
        return system_error(StatusCode::FORBIDDEN, "local display only");
    }
    if !state.system.power_enabled {
        return system_error(StatusCode::NOT_IMPLEMENTED, "power control unavailable");
    }
    let Some(action) = body
        .get("action")
        .and_then(serde_json::Value::as_str)
        .and_then(PowerAction::parse)
    else {
        return system_error(
            StatusCode::BAD_REQUEST,
            "expected {\"action\": \"poweroff\" | \"reboot\"}",
        );
    };
    log_info!("local display requested system {}", action.as_str());
    let exec = Arc::clone(&state.system.power_exec);
    tokio::spawn(async move {
        tokio::time::sleep(POWER_ACTION_DELAY).await;
        match tokio::task::spawn_blocking(move || exec(action)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => log_error!("system {} failed: {err}", action.as_str()),
            Err(err) => log_error!("system {} task failed: {err}", action.as_str()),
        }
    });
    (
        StatusCode::ACCEPTED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "action": action.as_str() })),
    )
        .into_response()
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(state): State<WebAppState>) -> Response {
    let Some(guard) = try_acquire_ws_slot(&state.active_ws_clients) else {
        log_warn!("rejecting /ws upgrade: client limit ({MAX_WS_CLIENTS}) reached");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "too many WebSocket clients",
        )
            .into_response();
    };

    ws.max_message_size(MAX_WS_MSG_BYTES)
        .max_frame_size(MAX_WS_MSG_BYTES)
        .on_upgrade(move |socket| handle_ws_socket(socket, state, guard))
}

async fn handle_ws_socket(mut socket: WebSocket, mut state: WebAppState, _guard: WsClientGuard) {
    let mut state_rx = state.control.state_rx.clone();

    let initial_json = {
        let initial = state_rx.borrow_and_update().clone();
        match serde_json::to_string(&initial) {
            Ok(json) => json,
            Err(err) => {
                log_error!("failed to serialize initial WebSocket state: {err}");
                return;
            }
        }
    };
    if send_text_with_timeout(&mut socket, initial_json)
        .await
        .is_err()
    {
        return;
    }

    let mut ping_tick = tokio::time::interval(WS_PING_INTERVAL);
    ping_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ping_tick.tick().await;

    loop {
        tokio::select! {
            changed = state_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let json = {
                    let latest = state_rx.borrow_and_update().clone();
                    match serde_json::to_string(&latest) {
                        Ok(s) => s,
                        Err(err) => {
                            log_error!("failed to serialize WebSocket state update: {err}");
                            continue;
                        }
                    }
                };
                if send_text_with_timeout(&mut socket, json).await.is_err() {
                    break;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<EngineCommand>(text.as_str()) {
                            Ok(cmd) => {
                                match tokio::time::timeout(
                                    WS_CMD_TIMEOUT,
                                    state.control.cmd_tx.send(cmd),
                                ).await {
                                    Ok(Ok(())) => {}
                                    Ok(Err(_)) => break,
                                    Err(_) => {
                                        log_warn!("dropping WebSocket command: control channel saturated");
                                    }
                                }
                            }
                            Err(_) => {
                                if send_text_with_timeout(
                                    &mut socket,
                                    r#"{"error":"invalid command"}"#.to_string(),
                                ).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => {}
                }
            }
            _ = ping_tick.tick() => {
                if tokio::time::timeout(WS_SEND_TIMEOUT, socket.send(Message::Ping(Bytes::new())))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            _ = wait_shutdown(&mut state.shutdown_rx) => {
                let _ = tokio::time::timeout(
                    Duration::from_millis(250),
                    socket.send(Message::Close(None)),
                ).await;
                break;
            }
        }
    }
}

async fn send_text_with_timeout(socket: &mut WebSocket, json: String) -> Result<(), ()> {
    match tokio::time::timeout(WS_SEND_TIMEOUT, socket.send(Message::Text(json.into()))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow_and_update() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow_and_update() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use tactus_protocol::{AppState, Direction, LockState, TelemetrySnapshot};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;
    use tokio::sync::mpsc;

    use super::*;

    struct PairListener {
        rx: mpsc::UnboundedReceiver<UnixStream>,
    }

    impl axum::serve::Listener for PairListener {
        type Io = UnixStream;
        type Addr = ();

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            match self.rx.recv().await {
                Some(stream) => (stream, ()),
                None => std::future::pending().await,
            }
        }

        fn local_addr(&self) -> std::io::Result<Self::Addr> {
            Ok(())
        }
    }

    struct TestServer {
        conn_tx: mpsc::UnboundedSender<UnixStream>,
        state_tx: watch::Sender<AppState>,
        cmd_rx: mpsc::Receiver<EngineCommand>,
        shutdown_tx: watch::Sender<bool>,
        handle: JoinHandle<()>,
    }

    impl TestServer {
        fn connect(&self) -> UnixStream {
            let (client, server) = UnixStream::pair().expect("create unix stream pair");
            self.conn_tx.send(server).expect("send accepted stream");
            client
        }
    }

    async fn spawn_test_server() -> TestServer {
        let initial = AppState {
            telemetry: TelemetrySnapshot {
                direction: Direction::LinkToMidi,
                bpm_link: 124.0,
                quantum: 4.0,
                ..TelemetrySnapshot::default()
            },
            midi_input_match: "WIDI".to_string(),
            midi_output_matches: vec!["WIDI".to_string()],
            ..AppState::default()
        };
        let (state_tx, state_rx) = watch::channel(initial);
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (conn_tx, conn_rx) = mpsc::unbounded_channel();

        let control = ControlHandle { state_rx, cmd_tx };
        let listener = PairListener { rx: conn_rx };
        let router = build_router(control, shutdown_rx.clone());
        let mut graceful_rx = shutdown_rx;
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    wait_shutdown(&mut graceful_rx).await;
                })
                .await;
        });

        TestServer {
            conn_tx,
            state_tx,
            cmd_rx,
            shutdown_tx,
            handle,
        }
    }

    async fn http_get(srv: &TestServer, path: &str) -> (String, Vec<u8>) {
        let mut stream = srv.connect();
        let req = format!("GET {path} HTTP/1.1\r\nHost: tactus.local\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.expect("write req");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read resp");

        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let headers = String::from_utf8_lossy(&raw[..split]).to_string();
        let body = raw[split + 4..].to_vec();
        (headers, body)
    }

    async fn ws_connect(srv: &TestServer) -> (UnixStream, Vec<u8>) {
        let mut stream = srv.connect();
        let req = "GET /ws HTTP/1.1\r\n\
             Host: tactus.local\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n";
        stream
            .write_all(req.as_bytes())
            .await
            .expect("write ws req");

        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut tmp).await.expect("read ws handshake");
            assert!(n > 0, "unexpected EOF waiting for 101 handshake");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]);
        assert!(
            headers.starts_with("HTTP/1.1 101"),
            "expected 101 Switching Protocols, got: {headers}"
        );
        let leftover = buf[header_end + 4..].to_vec();
        (stream, leftover)
    }

    async fn ws_read_exact(stream: &mut UnixStream, pending: &mut Vec<u8>, len: usize) -> Vec<u8> {
        let mut tmp = [0u8; 1024];
        while pending.len() < len {
            let n = stream.read(&mut tmp).await.expect("read ws bytes");
            assert!(n > 0, "unexpected EOF on WebSocket stream");
            pending.extend_from_slice(&tmp[..n]);
        }
        pending.drain(..len).collect()
    }

    async fn ws_read_next_text(stream: &mut UnixStream, pending: &mut Vec<u8>) -> String {
        loop {
            let hdr = ws_read_exact(stream, pending, 2).await;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = (hdr[1] & 0x7F) as usize;
            if len == 126 {
                let ext = ws_read_exact(stream, pending, 2).await;
                len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
            } else if len == 127 {
                let ext = ws_read_exact(stream, pending, 8).await;
                len = u64::from_be_bytes(ext.try_into().expect("8-byte len")) as usize;
            }
            let mask_key = if masked {
                Some(ws_read_exact(stream, pending, 4).await)
            } else {
                None
            };
            let mut payload = ws_read_exact(stream, pending, len).await;
            if let Some(mask) = mask_key {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            if opcode == 0x1 {
                return String::from_utf8(payload).expect("utf8 text frame");
            }
        }
    }

    async fn ws_send_client_text(stream: &mut UnixStream, text: &str) {
        let bytes = text.as_bytes();
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = Vec::with_capacity(6 + bytes.len());
        frame.push(0x81);
        assert!(bytes.len() < 126);
        frame.push(0x80 | (bytes.len() as u8));
        frame.extend_from_slice(&mask);
        for (i, &b) in bytes.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        stream
            .write_all(&frame)
            .await
            .expect("write client ws frame");
    }

    #[tokio::test]
    async fn serves_embedded_mobile_assets_and_rest_endpoints() {
        let srv = spawn_test_server().await;

        let (hz_hdr, hz_body) = http_get(&srv, "/healthz").await;
        assert!(hz_hdr.starts_with("HTTP/1.1 200"));
        let hz_json: serde_json::Value =
            serde_json::from_slice(&hz_body).expect("utf8 healthz json");
        assert_eq!(hz_json["status"], "ok");
        let ui_hash = hz_json["ui_hash"]
            .as_str()
            .expect("ui_hash string in /healthz");
        assert_eq!(ui_hash.len(), 16);
        assert!(ui_hash.chars().all(|c| c.is_ascii_hexdigit()));

        let (hdr, body) = http_get(&srv, "/").await;
        assert!(hdr.starts_with("HTTP/1.1 200"));
        let hdr_lower = hdr.to_ascii_lowercase();
        assert!(hdr_lower.contains("no-store"));
        assert!(hdr_lower.contains("pragma: no-cache"));
        let html = String::from_utf8(body).expect("utf8 index");
        assert!(html.contains("apple-mobile-web-app-capable"));
        assert!(html.contains("clock-thru-toggle"));
        assert!(html.contains("play-stop-btn"));
        assert!(html.contains("round-bpm-toggle"));
        assert!(html.contains("midi-out-list"));
        assert!(html.contains(&format!(
            r#"<meta name="tactus-ui-hash" content="{ui_hash}">"#
        )));
        assert!(html.contains(&format!("/style.css?v={ui_hash}")));
        assert!(html.contains(&format!("/app.js?v={ui_hash}")));
        assert!(html.contains(&format!("/manifest.webmanifest?v={ui_hash}")));
        assert!(html.contains(&format!("/icon.svg?v={ui_hash}")));
        assert!(html.contains(&format!("/apple-touch-icon.png?v={ui_hash}")));

        let css_versioned = format!("/style.css?v={ui_hash}");
        let js_versioned = format!("/app.js?v={ui_hash}");
        let manifest_versioned = format!("/manifest.webmanifest?v={ui_hash}");
        let icon_versioned = format!("/icon.svg?v={ui_hash}");
        for (path, ctype_sub, expect_no_store) in [
            (css_versioned.as_str(), "text/css", true),
            (js_versioned.as_str(), "application/javascript", true),
            (
                manifest_versioned.as_str(),
                "application/manifest+json",
                true,
            ),
            (icon_versioned.as_str(), "image/svg+xml", false),
        ] {
            let (h, b) = http_get(&srv, path).await;
            assert!(h.starts_with("HTTP/1.1 200"), "{path} status: {h}");
            let h_lower = h.to_ascii_lowercase();
            assert!(h_lower.contains(ctype_sub), "{path} type: {h}");
            if expect_no_store {
                assert!(h_lower.contains("no-store"), "{path} cache: {h}");
                assert!(h_lower.contains("pragma: no-cache"), "{path} pragma: {h}");
                assert!(h_lower.contains("expires: 0"), "{path} expires: {h}");
            }
            assert!(!b.is_empty(), "{path} empty");
            if path == manifest_versioned {
                let manifest: serde_json::Value =
                    serde_json::from_slice(&b).expect("manifest json");
                let icons = manifest["icons"].as_array().expect("manifest icons");
                assert_eq!(
                    icons[0]["src"].as_str(),
                    Some(format!("/apple-touch-icon.png?v={ui_hash}").as_str())
                );
                assert_eq!(
                    icons[1]["src"].as_str(),
                    Some(format!("/icon.svg?v={ui_hash}").as_str())
                );
            }
        }

        let png_versioned = format!("/apple-touch-icon.png?v={ui_hash}");
        let (png_hdr, png_body) = http_get(&srv, &png_versioned).await;
        assert!(png_hdr.starts_with("HTTP/1.1 200"));
        assert!(png_body.starts_with(b"\x89PNG\r\n\x1a\n"));

        let (state_hdr, state_body) = http_get(&srv, "/api/state").await;
        assert!(state_hdr.starts_with("HTTP/1.1 200"));
        let parsed_state: AppState = serde_json::from_slice(&state_body).expect("api state json");
        assert_eq!(parsed_state.telemetry.bpm_link, 124.0);
        assert_eq!(parsed_state.midi_input_match, "WIDI");

        let _ = srv.shutdown_tx.send(true);
        srv.handle.await.expect("server shutdown join");
    }

    #[tokio::test]
    async fn websocket_hydrates_pushes_updates_and_forwards_commands() {
        let mut srv = spawn_test_server().await;
        let (mut ws, mut pending) = ws_connect(&srv).await;

        let first = ws_read_next_text(&mut ws, &mut pending).await;
        let hydrated: AppState = serde_json::from_str(&first).expect("initial state json");
        assert_eq!(hydrated.telemetry.bpm_link, 124.0);
        assert_eq!(hydrated.telemetry.lock_state, LockState::Unlocked);

        srv.state_tx.send_modify(|s| {
            s.telemetry.bpm_link = 132.5;
            s.telemetry.lock_state = LockState::Locked;
        });
        let updated_raw = ws_read_next_text(&mut ws, &mut pending).await;
        let updated: AppState = serde_json::from_str(&updated_raw).expect("updated state json");
        assert_eq!(updated.telemetry.bpm_link, 132.5);
        assert_eq!(updated.telemetry.lock_state, LockState::Locked);

        ws_send_client_text(&mut ws, r#"{"set_direction":"midi_to_link"}"#).await;
        ws_send_client_text(&mut ws, r#""resync_downbeat""#).await;
        ws_send_client_text(&mut ws, r#"{"set_offset_ms":-4.5}"#).await;

        assert_eq!(
            srv.cmd_rx.recv().await,
            Some(EngineCommand::SetDirection(Direction::MidiToLink))
        );
        assert_eq!(srv.cmd_rx.recv().await, Some(EngineCommand::ResyncDownbeat));
        assert_eq!(
            srv.cmd_rx.recv().await,
            Some(EngineCommand::SetOffsetMs(-4.5))
        );

        // Malformed command returns structured error without disconnecting.
        ws_send_client_text(&mut ws, r#"{"bogus":123}"#).await;
        let err_frame = ws_read_next_text(&mut ws, &mut pending).await;
        assert!(err_frame.contains(r#""error""#));

        ws_send_client_text(&mut ws, r#"{"set_quantum":3.0}"#).await;
        assert_eq!(
            srv.cmd_rx.recv().await,
            Some(EngineCommand::SetQuantum(3.0))
        );

        ws_send_client_text(&mut ws, r#"{"set_clock_thru":false}"#).await;
        assert_eq!(
            srv.cmd_rx.recv().await,
            Some(EngineCommand::SetClockThru(false))
        );

        ws_send_client_text(&mut ws, r#"{"set_link_playing":true}"#).await;
        assert_eq!(
            srv.cmd_rx.recv().await,
            Some(EngineCommand::SetLinkPlaying(true))
        );

        ws_send_client_text(&mut ws, r#"{"set_round_bpm":true}"#).await;
        assert_eq!(
            srv.cmd_rx.recv().await,
            Some(EngineCommand::SetRoundBpm(true))
        );

        ws_send_client_text(
            &mut ws,
            r#"{"select_midi_ports":{"input":"OP-XY MIDI 1","outputs":["WIDI Uhost MIDI 1","OP-XY MIDI 1"]}}"#,
        )
        .await;
        assert_eq!(
            srv.cmd_rx.recv().await,
            Some(EngineCommand::SelectMidiPorts {
                input: "OP-XY MIDI 1".to_string(),
                outputs: vec!["WIDI Uhost MIDI 1".to_string(), "OP-XY MIDI 1".to_string()],
            })
        );

        drop(ws);
        let _ = srv.shutdown_tx.send(true);
        srv.handle.await.expect("server shutdown join");
    }

    #[test]
    fn ui_asset_hash_covers_every_file_in_web_dir() {
        let web_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web");
        let mut on_disk: Vec<String> = std::fs::read_dir(&web_dir)
            .expect("read crates/tactusd/web")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        on_disk.sort();

        // Every file in `crates/tactusd/web/` MUST be embedded and hashed in `ui_asset_hash()`.
        let mut expected = vec![
            "app.js".to_string(),
            "apple-touch-icon.png".to_string(),
            "display.css".to_string(),
            "display.html".to_string(),
            "display.js".to_string(),
            "icon.svg".to_string(),
            "index.html".to_string(),
            "manifest.webmanifest".to_string(),
            "style.css".to_string(),
        ];
        expected.sort();
        assert_eq!(
            on_disk, expected,
            "new asset added to crates/tactusd/web/ must be embedded and hashed in ui_asset_hash()"
        );
    }

    struct RouterServer {
        conn_tx: mpsc::UnboundedSender<UnixStream>,
        _handle: JoinHandle<()>,
    }

    impl RouterServer {
        fn spawn(router: Router) -> Self {
            let (conn_tx, conn_rx) = mpsc::unbounded_channel();
            let handle = tokio::spawn(async move {
                let _ = axum::serve(PairListener { rx: conn_rx }, router).await;
            });
            Self {
                conn_tx,
                _handle: handle,
            }
        }

        async fn request(
            &self,
            method: &str,
            path: &str,
            content_type: &str,
            body: &str,
        ) -> (String, String) {
            let (mut client, server) = UnixStream::pair().expect("create unix stream pair");
            self.conn_tx.send(server).expect("send accepted stream");
            let req = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Content-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            client.write_all(req.as_bytes()).await.expect("write req");
            let mut raw = Vec::new();
            client.read_to_end(&mut raw).await.expect("read resp");
            let text = String::from_utf8_lossy(&raw).to_string();
            let (head, body) = text.split_once("\r\n\r\n").expect("HTTP header separator");
            (
                head.lines().next().unwrap_or_default().to_string(),
                body.to_string(),
            )
        }
    }

    fn system_test_router(
        peer: Option<SocketAddr>,
        backlight_class_dir: PathBuf,
    ) -> (Router, std::sync::mpsc::Receiver<PowerAction>) {
        let (state_tx, state_rx) = watch::channel(AppState::default());
        std::mem::forget(state_tx);
        let (cmd_tx, cmd_rx) = mpsc::channel(4);
        std::mem::forget(cmd_rx);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let (power_tx, power_rx) = std::sync::mpsc::channel();
        let power_tx = std::sync::Mutex::new(power_tx);
        // Fake sensors live next to the fake backlight devices.
        let backlight_class_dir_for_stats = backlight_class_dir.clone();
        let system = SystemControls {
            backlight_class_dir,
            power_enabled: true,
            power_exec: Arc::new(move |action| {
                power_tx
                    .lock()
                    .expect("power tx")
                    .send(action)
                    .expect("record power action");
                Ok(())
            }),
            dim_saved: Arc::default(),
            proc_stat: backlight_class_dir_for_stats.join("stat"),
            thermal_temp: backlight_class_dir_for_stats.join("temp"),
            hwmon_class_dir: backlight_class_dir_for_stats.join("hwmon"),
            cpu_prev: Arc::default(),
            ap_reader: Arc::new(|| {
                Some(system::ApStatus {
                    active: true,
                    ssid: Some("Tactus".to_string()),
                    channel: Some(36),
                    clients: 2,
                })
            }),
            ap_cache: Arc::default(),
        };
        let mut router =
            build_router_with_system(ControlHandle { state_rx, cmd_tx }, shutdown_rx, system);
        if let Some(addr) = peer {
            router = router.layer(axum::Extension(ConnectInfo(addr)));
        }
        (router, power_rx)
    }

    #[tokio::test]
    async fn local_display_auto_dims_and_restores_brightness() {
        let class_dir = fake_backlight_dir("dim");
        let bl = class_dir.join("10-0045/brightness");
        let read_bl = || {
            std::fs::read_to_string(&bl)
                .expect("read")
                .trim()
                .to_string()
        };
        let (router, _) = system_test_router(
            Some(SocketAddr::from(([127, 0, 0, 1], 40010))),
            class_dir.clone(),
        );
        let srv = RouterServer::spawn(router);
        let dim = |on: bool| {
            let body = format!(r#"{{"dimmed":{on}}}"#);
            let srv = &srv;
            async move {
                srv.request("POST", "/api/system/dim", "application/json", &body)
                    .await
            }
        };

        let (status, body) = dim(true).await;
        assert!(status.contains("200"), "{status}");
        assert_eq!(body, r#"{"brightness":200,"dimmed":true}"#);
        assert_eq!(read_bl(), "26");
        // Dimming twice keeps the original level, and GET reports it, not the dim level.
        dim(true).await;
        let (_, body) = srv.request("GET", "/api/system", "text/plain", "").await;
        let json: serde_json::Value = serde_json::from_str(&body).expect("system json");
        assert_eq!(json["dimmed"], true);
        assert_eq!(json["backlight"]["brightness"], 200);

        let (_, body) = dim(false).await;
        assert_eq!(body, r#"{"brightness":200,"dimmed":false}"#);
        assert_eq!(read_bl(), "200");

        // Remembered level at the minimum (e.g. tactusd restarted while dim): wake to full.
        std::fs::write(&bl, "26\n").expect("set dim");
        dim(true).await;
        dim(false).await;
        assert_eq!(read_bl(), "255");

        // Moving the slider while dimmed cancels the dim; a later wake changes nothing.
        dim(true).await;
        srv.request(
            "POST",
            "/api/system/brightness",
            "application/json",
            r#"{"value":100}"#,
        )
        .await;
        let (_, body) = dim(false).await;
        assert_eq!(body, r#"{"brightness":100,"dimmed":false}"#);
        assert_eq!(read_bl(), "100");

        let (status, _) = srv
            .request("POST", "/api/system/dim", "application/json", r#"{"on":1}"#)
            .await;
        assert!(status.contains("400"), "{status}");
        let _ = std::fs::remove_dir_all(&class_dir);
    }

    #[tokio::test]
    async fn local_display_reads_host_stats() {
        let dir = fake_backlight_dir("stats");
        std::fs::write(dir.join("stat"), "cpu  100 0 100 800 0 0 0 0 0 0\n").expect("stat");
        std::fs::write(dir.join("temp"), "61234\n").expect("temp");
        let (router, _) =
            system_test_router(Some(SocketAddr::from(([127, 0, 0, 1], 40020))), dir.clone());
        let srv = RouterServer::spawn(router);

        let (status, body) = srv
            .request("GET", "/api/system/stats", "text/plain", "")
            .await;
        assert!(status.contains("200"), "{status}");
        assert_eq!(
            body,
            r#"{"ap":{"active":true,"channel":36,"clients":2,"ssid":"Tactus"},"cpu_pct":null,"temp_c":61.2,"undervoltage":null}"#,
            "first sample has no interval yet; no rpi_volt sensor"
        );
        std::fs::write(dir.join("stat"), "cpu  175 0 100 825 0 0 0 0 0 0\n").expect("stat");
        let (_, body) = srv
            .request("GET", "/api/system/stats", "text/plain", "")
            .await;
        let json: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(json["cpu_pct"], 75.0);

        let (router, _) = system_test_router(
            Some(SocketAddr::from(([10, 42, 0, 23], 50125))),
            dir.clone(),
        );
        let srv = RouterServer::spawn(router);
        let (status, _) = srv
            .request("GET", "/api/system/stats", "text/plain", "")
            .await;
        assert!(status.contains("403"), "{status}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fake_backlight_dir(name: &str) -> PathBuf {
        let class_dir =
            std::env::temp_dir().join(format!("tactus-web-bl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&class_dir);
        let dev = class_dir.join("10-0045");
        std::fs::create_dir_all(&dev).expect("create fake backlight");
        std::fs::write(dev.join("brightness"), "200\n").expect("write brightness");
        std::fs::write(dev.join("max_brightness"), "255\n").expect("write max");
        class_dir
    }

    #[tokio::test]
    async fn system_controls_are_hidden_and_refused_for_remote_clients() {
        let class_dir = fake_backlight_dir("remote");
        for peer in [None, Some(SocketAddr::from(([10, 42, 0, 23], 50123)))] {
            let (router, power_rx) = system_test_router(peer, class_dir.clone());
            let srv = RouterServer::spawn(router);

            let (status, body) = srv.request("GET", "/api/system", "text/plain", "").await;
            assert!(status.contains("200"), "{status}");
            assert_eq!(body, r#"{"local":false}"#);

            let (status, _) = srv
                .request(
                    "POST",
                    "/api/system/brightness",
                    "application/json",
                    r#"{"value":30}"#,
                )
                .await;
            assert!(status.contains("403"), "{status}");
            let (status, _) = srv
                .request(
                    "POST",
                    "/api/system/power",
                    "application/json",
                    r#"{"action":"poweroff"}"#,
                )
                .await;
            assert!(status.contains("403"), "{status}");

            tokio::time::sleep(POWER_ACTION_DELAY * 2).await;
            assert!(
                power_rx.try_recv().is_err(),
                "remote client must never trigger power actions"
            );
        }
        let (router, _) = system_test_router(
            Some(SocketAddr::from(([10, 42, 0, 23], 50124))),
            class_dir.clone(),
        );
        let srv = RouterServer::spawn(router);
        let (status, _) = srv
            .request(
                "POST",
                "/api/system/dim",
                "application/json",
                r#"{"dimmed":true}"#,
            )
            .await;
        assert!(status.contains("403"), "{status}");
        let brightness =
            std::fs::read_to_string(class_dir.join("10-0045/brightness")).expect("read");
        assert_eq!(
            brightness.trim(),
            "200",
            "remote client must never change brightness"
        );
        let _ = std::fs::remove_dir_all(&class_dir);
    }

    #[tokio::test]
    async fn system_controls_work_for_the_local_display() {
        let class_dir = fake_backlight_dir("local");
        for loopback in [
            SocketAddr::from(([127, 0, 0, 1], 40000)),
            "[::ffff:127.0.0.1]:40001"
                .parse()
                .expect("v4-mapped loopback"),
        ] {
            std::fs::write(class_dir.join("10-0045/brightness"), "200\n")
                .expect("reset brightness");
            let (router, power_rx) = system_test_router(Some(loopback), class_dir.clone());
            let srv = RouterServer::spawn(router);

            let (status, body) = srv.request("GET", "/api/system", "text/plain", "").await;
            assert!(status.contains("200"), "{status}");
            let json: serde_json::Value = serde_json::from_str(&body).expect("system json");
            assert_eq!(json["local"], true);
            assert_eq!(json["power"], true);
            assert_eq!(json["backlight"]["brightness"], 200);
            assert_eq!(json["backlight"]["max"], 255);
            assert_eq!(json["backlight"]["min"], 26);

            // Below-minimum requests clamp so the panel never goes fully dark.
            let (status, body) = srv
                .request(
                    "POST",
                    "/api/system/brightness",
                    "application/json",
                    r#"{"value":0}"#,
                )
                .await;
            assert!(status.contains("200"), "{status}");
            assert_eq!(body, r#"{"brightness":26}"#);

            // Form posts (cross-site CSRF shape) and malformed bodies are rejected.
            let (status, _) = srv
                .request(
                    "POST",
                    "/api/system/power",
                    "application/x-www-form-urlencoded",
                    "action=reboot",
                )
                .await;
            assert!(status.contains("415"), "{status}");
            let (status, _) = srv
                .request(
                    "POST",
                    "/api/system/power",
                    "application/json",
                    r#"{"action":"halt"}"#,
                )
                .await;
            assert!(status.contains("400"), "{status}");

            let (status, body) = srv
                .request(
                    "POST",
                    "/api/system/power",
                    "application/json",
                    r#"{"action":"reboot"}"#,
                )
                .await;
            assert!(status.contains("202"), "{status}");
            assert_eq!(body, r#"{"action":"reboot"}"#);
            let action = tokio::task::spawn_blocking(move || {
                power_rx
                    .recv_timeout(Duration::from_secs(3))
                    .expect("power action executed")
            })
            .await
            .expect("join");
            assert_eq!(action, PowerAction::Reboot);
        }
        let brightness =
            std::fs::read_to_string(class_dir.join("10-0045/brightness")).expect("read");
        assert_eq!(brightness.trim(), "26");
        let _ = std::fs::remove_dir_all(&class_dir);
    }

    #[tokio::test]
    async fn display_ui_is_served_to_the_local_display_only() {
        let class_dir = fake_backlight_dir("display");
        let hash = ui_asset_hash();

        let (router, _rx) = system_test_router(
            Some(SocketAddr::from(([127, 0, 0, 1], 40010))),
            class_dir.clone(),
        );
        let srv = RouterServer::spawn(router);
        let (status, body) = srv.request("GET", "/display", "text/plain", "").await;
        assert!(status.contains("200"), "{status}");
        assert!(body.contains(&format!("src=\"/display.js?v={hash}\"")));
        assert!(body.contains(&format!("href=\"/display.css?v={hash}\"")));
        assert!(body.contains(&format!("href=\"/style.css?v={hash}\"")));
        assert!(body.contains(&format!(
            "<meta name=\"tactus-ui-hash\" content=\"{hash}\">"
        )));
        assert!(body.contains("not affiliated with Ableton AG"));
        let (status, body) = srv.request("GET", "/display.js", "text/plain", "").await;
        assert!(status.contains("200"), "{status}");
        assert!(body.contains("/api/system/power"));
        let (status, _) = srv.request("GET", "/display.css", "text/plain", "").await;
        assert!(status.contains("200"), "{status}");

        for peer in [None, Some(SocketAddr::from(([192, 168, 2, 1], 50200)))] {
            let (router, _rx) = system_test_router(peer, class_dir.clone());
            let srv = RouterServer::spawn(router);
            let (status, _) = srv.request("GET", "/display", "text/plain", "").await;
            assert!(
                status.contains("303"),
                "remote /display must redirect: {status}"
            );
        }
        let _ = std::fs::remove_dir_all(&class_dir);
    }

    #[tokio::test]
    async fn local_display_without_backlight_reports_none() {
        let empty = std::env::temp_dir().join(format!("tactus-web-bl-none-{}", std::process::id()));
        let (router, _power_rx) =
            system_test_router(Some(SocketAddr::from(([127, 0, 0, 1], 40002))), empty);
        let srv = RouterServer::spawn(router);
        let (_, body) = srv.request("GET", "/api/system", "text/plain", "").await;
        let json: serde_json::Value = serde_json::from_str(&body).expect("system json");
        assert_eq!(json["local"], true);
        assert!(json["backlight"].is_null());
        let (status, _) = srv
            .request(
                "POST",
                "/api/system/brightness",
                "application/json",
                r#"{"value":100}"#,
            )
            .await;
        assert!(status.contains("404"), "{status}");
    }
}
