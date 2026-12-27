//! tac•tus native display UI: draws the board's touchscreen UI straight to the
//! screen with Slint (Linux framebuffer, software renderer, libinput touch) and
//! talks to tactusd over the same loopback WebSocket and `/api/system` endpoints
//! the web `/display` page uses. tactusd itself is unchanged.
//!
//! Usage: `tactus-display [HOST:PORT]` (default `127.0.0.1:80`).

mod flow;
mod net;
mod phase;
mod ports;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
use tactus_protocol::{AppState, Direction, EngineCommand, LockState};

use net::{HttpJob, WsEvent};
use phase::PhaseClock;

slint::include_modules!();

/// Phase bar frame interval on the Play tab (~25 fps), as on the web display page.
const PHASE_FRAME: Duration = Duration::from_millis(40);
/// Width of the phase bar in pixels (see `ui/main.slint`).
const PHASE_BAR_PX: f64 = 504.0;
const STATS_PERIOD: Duration = Duration::from_secs(2);
const RESYNC_CONFIRM: Duration = Duration::from_millis(650);
const OFFSET_THROTTLE: Duration = Duration::from_millis(50);
const OFFSET_SETTLE: Duration = Duration::from_millis(250);
const BRIGHTNESS_THROTTLE: Duration = Duration::from_millis(60);
const POWER_CONFIRM: Duration = Duration::from_secs(4);
/// After waking, keep swallowing touches briefly so the waking tap presses nothing.
const WAKE_SWALLOW: Duration = Duration::from_millis(400);
const TEMP_WARN_C: f64 = 70.0;
const TEMP_HOT_C: f64 = 80.0;
const CPU_WARN_PCT: f64 = 90.0;

const KIND_NEUTRAL: i32 = 0;
const KIND_LIVE: i32 = 1;
const KIND_WARN: i32 = 2;
const KIND_BAD: i32 = 3;
const KIND_TEAL: i32 = 4;

/// One Pro DJ Link device as the CDJ list shows it.
#[derive(Debug, Clone, PartialEq)]
struct CdjRow {
    number: String,
    bpm: String,
    info: String,
    master: bool,
    playing: bool,
    followed: bool,
}

/// One "Output Device" button on the CV tab.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CvCard {
    label: String,
    value: String,
    active: bool,
}

/// At most this many buttons fit the CV tab's Output Device row ("Auto" included).
const MAX_CV_CARDS: usize = 5;

/// "Auto", then each playback card present, then the configured card when it is
/// unplugged (so the choice stays visible while the warning says it is missing).
fn cv_card_choices(cv: &tactus_protocol::AudioSyncStatus) -> Vec<CvCard> {
    let wanted = cv.card_match.trim();
    let auto = wanted.eq_ignore_ascii_case(tactus_protocol::AUDIO_CARD_AUTO);
    let mut out = vec![CvCard {
        label: "Auto".into(),
        value: tactus_protocol::AUDIO_CARD_AUTO.into(),
        active: auto,
    }];
    for card in &cv.cards {
        out.push(CvCard {
            label: short_label(&card.id),
            value: card.id.clone(),
            active: !auto && card.id.eq_ignore_ascii_case(wanted),
        });
    }
    if !auto && !out.iter().any(|c| c.active) {
        out.push(CvCard {
            label: short_label(wanted),
            value: wanted.to_string(),
            active: true,
        });
    }
    if out.len() > MAX_CV_CARDS {
        // Keep the active choice on screen.
        let active = out.iter().position(|c| c.active).unwrap_or(0);
        if active >= MAX_CV_CARDS {
            out.swap(active, MAX_CV_CARDS - 1);
        }
        out.truncate(MAX_CV_CARDS);
    }
    out
}

fn short_label(id: &str) -> String {
    if id.chars().count() > 10 {
        format!("{}…", id.chars().take(9).collect::<String>())
    } else {
        id.to_string()
    }
}

/// UI-thread state.
#[derive(Default)]
struct App {
    ctx: Option<Ctx>,
    latest: Option<AppState>,
    clock: PhaseClock,
    input_actions: Vec<ports::Action>,
    output_actions: Vec<ports::Action>,
    input_rows: Vec<ports::Row>,
    output_rows: Vec<ports::Row>,
    cdj_rows: Vec<CdjRow>,
    cv_cards: Vec<CvCard>,
    chips: Vec<flow::Chip>,
    /// Set from the first wake touch until the wake layer goes away.
    waking: bool,
    tap: flow::TapTempo,
    offset_drag: Option<Instant>,
    cv_offset_drag: Option<Instant>,
    last_offset_send: Option<Instant>,
    last_cv_offset_send: Option<Instant>,
    has_backlight: bool,
    dimmed: bool,
    dim_after_s: u32,
    brightness_pending: Option<u32>,
    brightness_dragging: bool,
    armed: Option<&'static str>,
}

#[derive(Default)]
struct Timers {
    idle: Timer,
    resync: Timer,
    brightness: Timer,
    power: Timer,
    wake: Timer,
}

thread_local! {
    static APP: RefCell<App> = RefCell::new(App::default());
    static TIMERS: Timers = Timers::default();
}

/// Handles the event handlers need: the window, the command queue and the HTTP queue.
#[derive(Clone)]
struct Ctx {
    ui: Weak<MainWindow>,
    cmd: Sender<String>,
    http: Sender<HttpJob>,
}

impl Ctx {
    fn send(&self, cmd: &EngineCommand) {
        net::send(&self.cmd, cmd);
    }

    /// Run an HTTP request on the worker thread; `done` runs on the UI thread.
    fn http(
        &self,
        method: &'static str,
        path: &'static str,
        body: Option<serde_json::Value>,
        done: impl FnOnce(&MainWindow, Option<serde_json::Value>) + Send + 'static,
    ) {
        let ui = self.ui.clone();
        let _ = self.http.send(HttpJob {
            method,
            path,
            body,
            done: Box::new(move |result| {
                let _ = ui.upgrade_in_event_loop(move |ui| done(&ui, result));
            }),
        });
    }
}

/// `TACTUS_DISPLAY_DEBUG=1`: log touches and tab changes with the time since boot.
fn debug(what: &str) {
    thread_local! {
        static ON: bool = std::env::var_os("TACTUS_DISPLAY_DEBUG").is_some();
    }
    if ON.with(|on| *on) {
        let up = std::fs::read_to_string("/proc/uptime").unwrap_or_default();
        eprintln!(
            "debug: {what} at {} s since boot",
            up.split_whitespace().next().unwrap_or("?")
        );
    }
}

/// Load all code and libraries into RAM now and keep them there. Otherwise the
/// first use of each screen reads pages from the SD card, and right after boot,
/// with the card busy, a touch could wait seconds (or tens of seconds) for them.
fn lock_memory() {
    // SAFETY: mlockall only changes how the kernel pages this process's memory.
    let rc = unsafe { libc::mlockall(libc::MCL_CURRENT) };
    if rc != 0 {
        eprintln!(
            "tactus-display: mlockall failed ({}); screens may be slow to open right after boot",
            std::io::Error::last_os_error()
        );
    }
}

fn main() -> Result<(), slint::PlatformError> {
    lock_memory();
    let host = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:80".to_string());
    let ui = MainWindow::new()?;
    // Start on another tab (0 play … 4 system), e.g. for screenshots.
    if let Some(tab) = std::env::var("TACTUS_DISPLAY_TAB")
        .ok()
        .and_then(|t| t.parse().ok())
    {
        ui.set_tab(tab);
    }
    let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
    let (http_tx, http_rx) = mpsc::channel::<HttpJob>();
    let ctx = Ctx {
        ui: ui.as_weak(),
        cmd: cmd_tx,
        http: http_tx,
    };
    APP.with_borrow_mut(|app| app.ctx = Some(ctx.clone()));

    let weak = ui.as_weak();
    net::spawn_ws(host.clone(), cmd_rx, move |event| {
        let _ = weak.upgrade_in_event_loop(move |ui| on_ws_event(&ui, event));
    });
    net::spawn_http(host, http_rx);

    wire_play(&ui, &ctx);
    wire_sync(&ui, &ctx);
    wire_midi(&ui, &ctx);
    wire_cv(&ui, &ctx);
    wire_system(&ui, &ctx);

    let phase_timer = Rc::new(Timer::default());
    start_phase_loop(&ui.as_weak(), &phase_timer);

    let stats_timer = Timer::default();
    let stats_ctx = ctx.clone();
    refresh_stats(&stats_ctx);
    stats_timer.start(TimerMode::Repeated, STATS_PERIOD, move || {
        refresh_stats(&stats_ctx);
    });

    refresh_system(&ctx);
    ui.run()
}

// ------------------------------------------------------------------ state

fn on_ws_event(ui: &MainWindow, event: WsEvent) {
    match event {
        WsEvent::Connected => debug("connected"),
        WsEvent::State(state, received) => apply_state(ui, *state, received),
        WsEvent::Disconnected => {
            ui.set_conn_state(0);
            APP.with_borrow_mut(|app| {
                app.latest = None;
                app.clock.valid = false;
            });
        }
    }
}

fn signed_ms(v: f32) -> String {
    format!("{}{:.1} ms", if v > 0.0 { "+" } else { "" }, v)
}

fn snap_half(v: f32) -> f32 {
    ((v * 2.0).round() / 2.0).clamp(-50.0, 50.0)
}

fn apply_state(ui: &MainWindow, state: AppState, received: Instant) {
    let t = state.telemetry;
    let link_to_midi = t.direction == Direction::LinkToMidi;
    let is_cdj = t.direction == Direction::CdjToLink;
    ui.set_conn_state(1);
    ui.set_link_to_midi(link_to_midi);
    ui.set_direction(match t.direction {
        Direction::LinkToMidi => 0,
        Direction::MidiToLink => 1,
        Direction::CdjToLink => 2,
    });
    ui.set_playing(t.is_playing);
    ui.set_peers(i32::try_from(t.link_peers).unwrap_or(i32::MAX));
    let (lock, kind) = match (link_to_midi, t.lock_state) {
        (true, _) => ("LINK CLOCK", KIND_TEAL),
        (false, LockState::Locked) if is_cdj => ("CDJ LOCKED", KIND_LIVE),
        (false, _) if is_cdj => ("NO BEATS", KIND_NEUTRAL),
        (false, LockState::Locked) => ("LOCKED", KIND_LIVE),
        (false, LockState::Acquiring) => ("ACQUIRING", KIND_WARN),
        (false, LockState::Unlocked) => ("UNLOCKED", KIND_NEUTRAL),
    };
    ui.set_lock_text(lock.into());
    ui.set_lock_kind(kind);

    // Home.
    let f = flow::flow(&state);
    ui.set_flow_sentence(f.sentence.into());
    ui.set_tempo_sub(f.tempo_sub.into());
    ui.set_transport_why(f.transport_why.into());
    let chips: Vec<OutChip> = f
        .chips
        .iter()
        .map(|c| OutChip {
            name: c.name.as_str().into(),
            detail: c.detail.as_str().into(),
            kind: c.kind as i32,
        })
        .collect();
    let chips_changed = APP.with_borrow(|app| app.chips != f.chips);
    if chips_changed {
        ui.set_out_chips(ModelRc::new(VecModel::from(chips)));
        APP.with_borrow_mut(|app| app.chips = f.chips);
    }
    ui.set_bpm_text(format!("{:.1}", t.bpm_link).into());
    let opt = |v: Option<f64>| v.map_or_else(|| "--.--".to_string(), |v| format!("{v:.2}"));
    if is_cdj {
        let followed = state
            .cdj
            .players
            .iter()
            .find(|p| Some(p.number) == state.cdj.followed);
        ui.set_diag_label_1("DECK".into());
        ui.set_diag_label_2("PITCH".into());
        ui.set_diag_long(
            followed
                .map_or_else(
                    || "--".to_string(),
                    |p| format!("{}{}", p.number, if p.master { " · M" } else { "" }),
                )
                .into(),
        );
        ui.set_diag_fast(
            followed
                .and_then(|p| p.pitch_pct)
                .map_or_else(
                    || "--".to_string(),
                    |v| format!("{}{v:.2}%", if v > 0.0 { "+" } else { "" }),
                )
                .into(),
        );
    } else {
        ui.set_diag_label_1("MIDI 10S".into());
        ui.set_diag_label_2("FAST 1.5S".into());
        ui.set_diag_long(opt(t.bpm_midi_long).into());
        ui.set_diag_fast(opt(t.bpm_midi_fast).into());
    }
    ui.set_diag_phase(signed_ms(t.phase_error_ms).into());

    // Sync.
    ui.set_quantum(t.quantum.round() as i32);
    ui.set_start_stop_sync(t.start_stop_sync);
    ui.set_clock_thru(t.clock_thru);
    ui.set_round_bpm(t.round_bpm);

    // CV.
    let cv = &state.audio_sync;
    ui.set_cv_enabled(cv.enabled);
    let cv_status = if !cv.enabled {
        "Disabled".to_string()
    } else if cv.active {
        format!(
            "Active · {}",
            cv.attached_card.as_deref().unwrap_or(&cv.card_match)
        )
    } else {
        "Not running".to_string()
    };
    ui.set_cv_status(cv_status.into());
    // Only warn once the worker reports why it is not streaming (no flash at startup).
    let problem = cv.enabled && !cv.active && cv.error.is_some();
    ui.set_cv_warning(problem);
    if let Some(err) = cv.error.as_deref().filter(|_| problem) {
        let looked = err
            .strip_prefix("Sound card not found (looked for ")
            .and_then(|r| r.strip_suffix(')'));
        if let Some(looked) = looked {
            ui.set_cv_warning_title("No sound card found".into());
            ui.set_cv_warning_detail(
                format!("Looked for {looked}. Plug it in, or pick another Output Device.").into(),
            );
        } else {
            ui.set_cv_warning_title("CV output stopped".into());
            ui.set_cv_warning_detail(err.into());
        }
    }
    ui.set_cv_ppqn(i32::from(cv.ppqn));
    ui.set_cv_bipolar(cv.bipolar);
    ui.set_cv_reset_on_stop(cv.reset_on_stop);
    ui.set_cv_level_db(i32::from(cv.level_db));
    let cv_cards = cv_card_choices(cv);

    // MIDI.
    let (text, kind) = ports::input_status(&state);
    ui.set_in_status(text.into());
    ui.set_in_status_kind(kind);
    let (text, kind) = ports::output_status(&state);
    ui.set_out_status(text.into());
    ui.set_out_status_kind(kind);
    ui.set_no_ports(state.available_midi_ports.is_empty());
    let (in_rows, in_actions): (Vec<_>, Vec<_>) = ports::input_rows(&state).into_iter().unzip();
    let (out_rows, out_actions): (Vec<_>, Vec<_>) = ports::output_rows(&state).into_iter().unzip();

    // CDJ.
    let cdj = &state.cdj;
    ui.set_cdj_follow(i32::from(cdj.follow_player));
    let players: Vec<_> = cdj
        .players
        .iter()
        .filter(|p| p.number != cdj.device_number || p.ip.is_none())
        .collect();
    let (cdj_text, cdj_kind) = if let Some(err) = &cdj.error {
        (err.clone(), 2)
    } else if !cdj.enabled {
        ("Disabled in config".to_string(), 0)
    } else if !cdj.listening {
        ("Not listening".to_string(), 0)
    } else {
        let place = cdj.interface_ip.as_ref().map_or_else(
            || cdj.interface.clone(),
            |ip| format!("{} {ip}", cdj.interface),
        );
        let vcdj = if cdj.virtual_cdj_active {
            format!(" · as #{}", cdj.device_number)
        } else {
            String::new()
        };
        let n = players.len();
        (
            format!(
                "{n} device{} · {place}{vcdj}",
                if n == 1 { "" } else { "s" }
            ),
            if n > 0 { 1 } else { 2 },
        )
    };
    ui.set_cdj_status(cdj_text.into());
    ui.set_cdj_status_kind(cdj_kind);
    let cdj_rows: Vec<CdjRow> = players
        .iter()
        .map(|p| CdjRow {
            number: if p.number == 33 {
                "MX".into()
            } else {
                p.number.to_string()
            },
            bpm: p
                .bpm
                .map_or_else(|| "-- BPM".to_string(), |b| format!("{b:.2} BPM")),
            info: format!(
                "{}{}",
                if p.name.is_empty() { "Device" } else { &p.name },
                p.pitch_pct.map_or_else(String::new, |v| format!(
                    " · {}{v:.2}%",
                    if v > 0.0 { "+" } else { "" }
                ))
            ),
            master: p.master,
            playing: p.playing,
            followed: Some(p.number) == cdj.followed,
        })
        .collect();

    let dim_after = state.display_dim_after_s;
    ui.set_dim_after(i32::try_from(dim_after).unwrap_or(i32::MAX));

    let cv_offset = cv.offset_ms;
    APP.with_borrow_mut(|app| {
        app.clock.sync(&t, received);
        // While a slider is being dragged, keep its value; tactusd catches up.
        let now = Instant::now();
        let settled =
            |drag: Option<Instant>| drag.is_none_or(|d| now.duration_since(d) > OFFSET_SETTLE);
        if settled(app.offset_drag) {
            app.offset_drag = None;
            let v = snap_half(t.midi_offset_ms);
            ui.set_offset_ms(v);
            ui.set_offset_text(signed_ms(v).into());
        }
        if settled(app.cv_offset_drag) {
            app.cv_offset_drag = None;
            let v = snap_half(cv_offset);
            ui.set_cv_offset_ms(v);
            ui.set_cv_offset_text(signed_ms(v).into());
        }
        // Rebuild the port lists only when they change, so scrolling is kept.
        if in_rows != app.input_rows {
            ui.set_inputs(model(&in_rows));
            app.input_rows = in_rows;
        }
        app.input_actions = in_actions;
        if out_rows != app.output_rows {
            ui.set_outputs(model(&out_rows));
            app.output_rows = out_rows;
        }
        app.output_actions = out_actions;
        if cdj_rows != app.cdj_rows {
            let items: Vec<CdjItem> = cdj_rows
                .iter()
                .map(|r| CdjItem {
                    number: r.number.as_str().into(),
                    bpm: r.bpm.as_str().into(),
                    info: r.info.as_str().into(),
                    master: r.master,
                    playing: r.playing,
                    followed: r.followed,
                })
                .collect();
            ui.set_cdj_players(ModelRc::new(VecModel::from(items)));
            app.cdj_rows = cdj_rows;
        }
        if cv_cards != app.cv_cards {
            let items: Vec<CvCardItem> = cv_cards
                .iter()
                .map(|c| CvCardItem {
                    label: c.label.as_str().into(),
                    value: c.value.as_str().into(),
                    active: c.active,
                })
                .collect();
            ui.set_cv_cards(ModelRc::new(VecModel::from(items)));
            app.cv_cards = cv_cards;
        }
        if dim_after != app.dim_after_s {
            app.dim_after_s = dim_after;
            restart_idle_timer(app);
        }
        app.latest = Some(state);
    });
}

fn model(rows: &[ports::Row]) -> ModelRc<PortItem> {
    let items: Vec<PortItem> = rows
        .iter()
        .map(|r| PortItem {
            title: r.title.as_str().into(),
            sub: r.sub.as_str().into(),
            selected: r.selected,
            disabled: r.disabled,
            tag_kind: r.tag_kind,
            tag: r.tag.as_str().into(),
            unplugged: r.unplugged,
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

/// Runs `f` with the latest state, if connected.
fn with_state(f: impl FnOnce(&AppState)) {
    APP.with_borrow(|app| {
        if let Some(s) = app.latest.as_ref() {
            f(s);
        }
    });
}

// ------------------------------------------------------------------ phase

/// Redraw the beat cells and phase bar ~25 times a second on the Play tab, plus
/// exactly on each beat so the active cell switches on time. On other tabs only
/// the beats are drawn (the header dot). The fill width is whole pixels, so
/// frames where it does not move leave nothing for the renderer to draw.
fn start_phase_loop(weak: &Weak<MainWindow>, timer: &Rc<Timer>) {
    let weak = weak.clone();
    let this = Rc::downgrade(timer);
    timer.start(TimerMode::Repeated, PHASE_FRAME, move || {
        let delay = paint_phase(&weak);
        if let Some(timer) = this.upgrade() {
            if timer.interval() != delay {
                timer.set_interval(delay);
            }
        }
    });
}

fn paint_phase(weak: &Weak<MainWindow>) -> Duration {
    let Some(ui) = weak.upgrade() else {
        return PHASE_FRAME;
    };
    APP.with_borrow(|app| {
        let clock = &app.clock;
        if !clock.valid {
            ui.set_active_beat(-1);
            ui.set_fill_px(0);
            return PHASE_FRAME;
        }
        let phase = clock.predict(Instant::now());
        ui.set_beat_count(clock.beat_count);
        ui.set_active_beat((phase.floor() as i32).clamp(0, clock.beat_count - 1));
        let on_play = ui.get_tab() == 0;
        if on_play {
            let progress = (phase / clock.quantum).clamp(0.0, 1.0);
            ui.set_fill_px((progress * PHASE_BAR_PX).round() as i32);
        }
        let to_beat_ms = (phase.floor() + 1.0 - phase) * 60_000.0 / clock.bpm + 1.0;
        let delay_ms = if on_play {
            to_beat_ms.min(PHASE_FRAME.as_secs_f64() * 1000.0)
        } else {
            to_beat_ms
        };
        Duration::from_secs_f64(delay_ms.max(1.0) / 1000.0)
    })
}

// --------------------------------------------------------------- play tab

fn wire_play(ui: &MainWindow, ctx: &Ctx) {
    let c = ctx.clone();
    ui.on_nudge(move |delta| {
        with_state(|s| {
            if s.telemetry.direction == Direction::LinkToMidi {
                // Land on the 0.5 BPM grid, whatever tempo a Link peer set.
                let next = ((s.telemetry.bpm_link + f64::from(delta)) * 2.0).round() / 2.0;
                c.send(&EngineCommand::SetLinkTempoManual(next.clamp(20.0, 300.0)));
            }
        });
    });
    let c = ctx.clone();
    ui.on_tap(move || {
        let bpm = APP.with_borrow_mut(|app| app.tap.tap(Instant::now()));
        if let Some(bpm) = bpm {
            with_state(|s| {
                if s.telemetry.direction == Direction::LinkToMidi {
                    c.send(&EngineCommand::SetLinkTempoManual(bpm.clamp(20.0, 300.0)));
                }
            });
        }
    });
    let c = ctx.clone();
    ui.on_set_play(move |play| {
        with_state(|s| {
            // Play while playing (or Stop while stopped) does nothing.
            if s.telemetry.direction == Direction::LinkToMidi && s.telemetry.is_playing != play {
                c.send(&EngineCommand::SetLinkPlaying(play));
            }
        });
    });
    let c = ctx.clone();
    ui.on_resync(move || {
        c.send(&EngineCommand::ResyncDownbeat);
        if let Some(ui) = c.ui.upgrade() {
            ui.set_resync_confirmed(true);
        }
        let weak = c.ui.clone();
        TIMERS.with(|t| {
            t.resync
                .start(TimerMode::SingleShot, RESYNC_CONFIRM, move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_resync_confirmed(false);
                    }
                });
        });
    });
    let c = ctx.clone();
    ui.on_tab_shown(move |tab| {
        debug(&format!("tab {tab} shown"));
        if tab == 4 {
            refresh_system(&c);
        }
    });
}

// --------------------------------------------------------------- sync tab

fn show_offset(ui: &MainWindow, cv: bool, v: f32) {
    if cv {
        ui.set_cv_offset_ms(v);
        ui.set_cv_offset_text(signed_ms(v).into());
    } else {
        ui.set_offset_ms(v);
        ui.set_offset_text(signed_ms(v).into());
    }
}

/// Show a new offset value and send it, at most every `OFFSET_THROTTLE` unless `force`.
fn offset_changed(ctx: &Ctx, cv: bool, v: f32, force: bool) {
    let v = snap_half(v);
    if let Some(ui) = ctx.ui.upgrade() {
        show_offset(&ui, cv, v);
    }
    let due = APP.with_borrow_mut(|app| {
        let now = Instant::now();
        let (drag, last) = if cv {
            (&mut app.cv_offset_drag, &mut app.last_cv_offset_send)
        } else {
            (&mut app.offset_drag, &mut app.last_offset_send)
        };
        *drag = Some(now);
        let due = force || last.is_none_or(|l| now.duration_since(l) >= OFFSET_THROTTLE);
        if due {
            *last = Some(now);
        }
        due
    });
    if due {
        ctx.send(&if cv {
            EngineCommand::SetAudioSyncOffsetMs(v)
        } else {
            EngineCommand::SetOffsetMs(v)
        });
    }
}

fn current_offset(ctx: &Ctx, cv: bool) -> f32 {
    ctx.ui.upgrade().map_or(0.0, |ui| {
        if cv {
            ui.get_cv_offset_ms()
        } else {
            ui.get_offset_ms()
        }
    })
}

fn wire_sync(ui: &MainWindow, ctx: &Ctx) {
    let c = ctx.clone();
    ui.on_set_direction(move |d| {
        c.send(&EngineCommand::SetDirection(match d {
            1 => Direction::MidiToLink,
            2 => Direction::CdjToLink,
            _ => Direction::LinkToMidi,
        }));
    });
    let c = ctx.clone();
    ui.on_set_cdj_follow(move |n| {
        if let Ok(n) = u8::try_from(n) {
            c.send(&EngineCommand::SetCdjFollowPlayer(n));
        }
    });
    let c = ctx.clone();
    ui.on_set_quantum(move |q| c.send(&EngineCommand::SetQuantum(f64::from(q))));
    let c = ctx.clone();
    ui.on_toggle_start_stop(move || {
        with_state(|s| {
            c.send(&EngineCommand::SetStartStopSync(
                !s.telemetry.start_stop_sync,
            ))
        });
    });
    let c = ctx.clone();
    ui.on_toggle_clock_thru(move || {
        with_state(|s| c.send(&EngineCommand::SetClockThru(!s.telemetry.clock_thru)));
    });
    let c = ctx.clone();
    ui.on_toggle_round_bpm(move || {
        with_state(|s| c.send(&EngineCommand::SetRoundBpm(!s.telemetry.round_bpm)));
    });

    let c = ctx.clone();
    ui.on_offset_moved(move |v| offset_changed(&c, false, v, false));
    let c = ctx.clone();
    ui.on_offset_released(move |v| offset_changed(&c, false, v, true));
    let c = ctx.clone();
    ui.on_offset_step(move |d| offset_changed(&c, false, current_offset(&c, false) + d, true));
    let c = ctx.clone();
    ui.on_offset_reset(move || offset_changed(&c, false, 0.0, true));
}

// --------------------------------------------------------------- midi tab

fn output_clicked(ctx: &Ctx, i: i32) {
    let action = APP.with_borrow(|app| {
        usize::try_from(i)
            .ok()
            .and_then(|i| app.output_actions.get(i).cloned())
    });
    with_state(|s| {
        let next = match action {
            Some(ports::Action::ToggleOutput(id)) => ports::toggled_outputs(s, &id),
            Some(ports::Action::RemoveRule(rule)) => Some(
                s.midi_output_matches
                    .iter()
                    .filter(|r| **r != rule)
                    .cloned()
                    .collect(),
            ),
            _ => None,
        };
        if let Some(outputs) = next {
            ctx.send(&EngineCommand::SelectMidiPorts {
                input: s.midi_input_match.clone(),
                outputs,
            });
        }
    });
}

fn wire_midi(ui: &MainWindow, ctx: &Ctx) {
    let c = ctx.clone();
    ui.on_input_clicked(move |i| {
        let action = APP.with_borrow(|app| {
            usize::try_from(i)
                .ok()
                .and_then(|i| app.input_actions.get(i).cloned())
        });
        if let Some(ports::Action::SelectInput(input)) = action {
            with_state(|s| {
                c.send(&EngineCommand::SelectMidiPorts {
                    input,
                    outputs: s.midi_output_matches.clone(),
                });
            });
        }
    });
    let c = ctx.clone();
    ui.on_output_clicked(move |i| output_clicked(&c, i));
    let c = ctx.clone();
    ui.on_output_remove(move |i| output_clicked(&c, i));
}

// ----------------------------------------------------------------- cv tab

fn wire_cv(ui: &MainWindow, ctx: &Ctx) {
    let c = ctx.clone();
    ui.on_toggle_cv(move || {
        with_state(|s| c.send(&EngineCommand::SetAudioSyncEnabled(!s.audio_sync.enabled)));
    });
    let c = ctx.clone();
    ui.on_toggle_cv_reset(move || {
        with_state(|s| {
            c.send(&EngineCommand::SetAudioSyncResetOnStop(
                !s.audio_sync.reset_on_stop,
            ));
        });
    });
    let c = ctx.clone();
    ui.on_set_cv_ppqn(move |p| {
        if let Ok(p) = u8::try_from(p) {
            c.send(&EngineCommand::SetAudioSyncPpqn(p));
        }
    });
    let c = ctx.clone();
    ui.on_set_cv_bipolar(move |b| c.send(&EngineCommand::SetAudioSyncBipolar(b)));
    let c = ctx.clone();
    ui.on_set_cv_card(move |card| {
        c.send(&EngineCommand::SetAudioSyncCard(card.to_string()));
    });
    let c = ctx.clone();
    ui.on_set_cv_level(move |db| {
        if let Ok(db) = i8::try_from(db) {
            c.send(&EngineCommand::SetAudioSyncLevelDb(db));
        }
    });

    let c = ctx.clone();
    ui.on_cv_offset_moved(move |v| offset_changed(&c, true, v, false));
    let c = ctx.clone();
    ui.on_cv_offset_released(move |v| offset_changed(&c, true, v, true));
    let c = ctx.clone();
    ui.on_cv_offset_step(move |d| offset_changed(&c, true, current_offset(&c, true) + d, true));
    let c = ctx.clone();
    ui.on_cv_offset_reset(move || offset_changed(&c, true, 0.0, true));
}

// ------------------------------------------------------------- system tab

fn refresh_stats(ctx: &Ctx) {
    ctx.http("GET", "/api/system/stats", None, |ui, stats| {
        let Some(stats) = stats else {
            return;
        };
        let cpu = stats["cpu_pct"].as_f64();
        let temp = stats["temp_c"].as_f64();
        if cpu.is_some() || temp.is_some() {
            let cpu_text = cpu.map_or_else(|| "--".to_string(), |c| format!("{}", c.round()));
            let temp_text = temp.map_or_else(|| "--".to_string(), |t| format!("{}", t.round()));
            ui.set_health_text(format!("CPU {cpu_text}%  {temp_text}°C").into());
        } else {
            ui.set_health_text(SharedString::new());
        }
        let kind = if temp.is_some_and(|t| t >= TEMP_HOT_C) {
            KIND_BAD
        } else if temp.is_some_and(|t| t >= TEMP_WARN_C) || cpu.is_some_and(|c| c >= CPU_WARN_PCT) {
            KIND_WARN
        } else {
            KIND_NEUTRAL
        };
        ui.set_health_kind(kind);
        let low_power = stats["undervoltage"].as_bool();
        ui.set_low_power(low_power == Some(true));

        // System tab tiles.
        ui.set_sys_cpu(
            cpu.map_or_else(|| "--".to_string(), |c| format!("{}%", c.round()))
                .into(),
        );
        ui.set_sys_cpu_kind(if cpu.is_some_and(|c| c >= CPU_WARN_PCT) {
            KIND_WARN
        } else {
            KIND_NEUTRAL
        });
        ui.set_sys_temp(
            temp.map_or_else(|| "--".to_string(), |t| format!("{}°C", t.round()))
                .into(),
        );
        ui.set_sys_temp_kind(if temp.is_some_and(|t| t >= TEMP_HOT_C) {
            KIND_BAD
        } else if temp.is_some_and(|t| t >= TEMP_WARN_C) {
            KIND_WARN
        } else {
            KIND_NEUTRAL
        });
        let (power, power_kind) = match low_power {
            Some(true) => ("Low", KIND_BAD),
            Some(false) => ("OK", KIND_NEUTRAL),
            None => ("--", KIND_NEUTRAL),
        };
        ui.set_sys_power(power.into());
        ui.set_sys_power_kind(power_kind);

        let ap = &stats["ap"];
        if !ap.is_object() {
            ui.set_ap_text(SharedString::new());
            ui.set_ap_state(-1);
            ui.set_ap_detail("Not managed by tac•tus".into());
        } else if ap["active"].as_bool() == Some(true) {
            let clients = ap["clients"].as_u64().unwrap_or(0);
            ui.set_ap_text(format!("AP {clients}").into());
            ui.set_ap_kind(if clients > 0 { KIND_LIVE } else { KIND_NEUTRAL });
            ui.set_ap_state(1);
            let who = match clients {
                0 => "No phones yet".to_string(),
                1 => "1 phone".to_string(),
                n => format!("{n} phones"),
            };
            ui.set_ap_detail(format!("{who} · open tactus.local").into());
        } else {
            ui.set_ap_text("AP OFF".into());
            ui.set_ap_kind(KIND_BAD);
            ui.set_ap_state(0);
            ui.set_ap_detail("Access point is off".into());
        }
        if let Some(ssid) = ap["ssid"].as_str().filter(|s| !s.is_empty()) {
            ui.set_ap_ssid(ssid.into());
        }
    });
}

fn refresh_system(ctx: &Ctx) {
    ctx.http("GET", "/healthz", None, |ui, health| {
        if let Some(v) = health.as_ref().and_then(|h| h["version"].as_str()) {
            ui.set_version_text(format!("v{v}").into());
        }
    });
    ctx.http("GET", "/api/system", None, |ui, info| {
        let Some(info) = info else {
            return;
        };
        let local = info["local"].as_bool() == Some(true);
        let backlight = &info["backlight"];
        let has_backlight = local && backlight.is_object();
        ui.set_has_backlight(has_backlight);
        ui.set_has_power(local && info["power"].as_bool() == Some(true));
        let dimmed = has_backlight && info["dimmed"].as_bool() == Some(true);
        APP.with_borrow_mut(|app| {
            app.has_backlight = has_backlight;
            app.dimmed = dimmed;
            if has_backlight && !app.brightness_dragging && app.brightness_pending.is_none() {
                let num = |k: &str| backlight[k].as_f64().unwrap_or(0.0) as f32;
                ui.set_brightness_min(num("min"));
                ui.set_brightness_max(num("max").max(1.0));
                ui.set_brightness(num("brightness"));
                ui.set_brightness_text(brightness_text(num("brightness"), num("max")).into());
            }
            restart_idle_timer(app);
        });
        if dimmed {
            ui.set_wake_layer(true);
        }
    });
}

fn brightness_text(value: f32, max: f32) -> String {
    format!("{}%", (value / max.max(1.0) * 100.0).round())
}

fn flush_brightness(ctx: &Ctx) {
    let Some(value) = APP.with_borrow_mut(|app| app.brightness_pending.take()) else {
        return;
    };
    let c = ctx.clone();
    ctx.http(
        "POST",
        "/api/system/brightness",
        Some(serde_json::json!({ "value": value })),
        move |_, result| {
            if result.is_none() {
                refresh_system(&c);
            }
        },
    );
}

/// (Re)start the auto-dim countdown; called on every touch and setting change.
fn restart_idle_timer(app: &App) {
    TIMERS.with(|t| {
        t.idle.stop();
        if let Some(ctx) = app.ctx.clone() {
            if app.has_backlight && app.dim_after_s > 0 && !app.dimmed {
                t.idle.start(
                    TimerMode::SingleShot,
                    Duration::from_secs(u64::from(app.dim_after_s)),
                    move || dim(&ctx),
                );
            }
        }
    });
}

fn dim(ctx: &Ctx) {
    ctx.http(
        "POST",
        "/api/system/dim",
        Some(serde_json::json!({ "dimmed": true })),
        |ui, result| {
            let dimmed = result.is_some_and(|r| r["dimmed"].as_bool() == Some(true));
            APP.with_borrow_mut(|app| {
                app.dimmed = dimmed;
                if !dimmed {
                    restart_idle_timer(app);
                }
            });
            if dimmed {
                ui.set_wake_layer(true);
            }
        },
    );
}

fn wake(ctx: &Ctx) {
    // Only the first touch wakes. Later touches while the wake layer is still up
    // must not restart the timer, or tapping again and again keeps the screen
    // unresponsive for as long as the taps come faster than WAKE_SWALLOW.
    let first = APP.with_borrow_mut(|app| {
        app.dimmed = false;
        !std::mem::replace(&mut app.waking, true)
    });
    if !first {
        return;
    }
    let c = ctx.clone();
    ctx.http(
        "POST",
        "/api/system/dim",
        Some(serde_json::json!({ "dimmed": false })),
        move |_, _| refresh_system(&c),
    );
    let weak = ctx.ui.clone();
    TIMERS.with(|t| {
        t.wake.start(TimerMode::SingleShot, WAKE_SWALLOW, move || {
            APP.with_borrow_mut(|app| app.waking = false);
            if let Some(ui) = weak.upgrade() {
                ui.set_wake_layer(false);
            }
        });
    });
}

fn disarm(ui: &MainWindow) {
    APP.with_borrow_mut(|app| app.armed = None);
    ui.set_armed(SharedString::new());
    TIMERS.with(|t| t.power.stop());
}

fn power(ctx: &Ctx, action: &str) {
    let Some(ui) = ctx.ui.upgrade() else {
        return;
    };
    let action: &'static str = if action == "reboot" {
        "reboot"
    } else {
        "poweroff"
    };
    ui.set_power_status(SharedString::new());
    // Two-tap confirmation: the first tap arms the button for POWER_CONFIRM.
    if APP.with_borrow(|app| app.armed) != Some(action) {
        APP.with_borrow_mut(|app| app.armed = Some(action));
        ui.set_armed(action.into());
        let weak = ctx.ui.clone();
        TIMERS.with(|t| {
            t.power
                .start(TimerMode::SingleShot, POWER_CONFIRM, move || {
                    if let Some(ui) = weak.upgrade() {
                        disarm(&ui);
                    }
                });
        });
        return;
    }
    disarm(&ui);
    let reboot = action == "reboot";
    ctx.http(
        "POST",
        "/api/system/power",
        Some(serde_json::json!({ "action": action })),
        move |ui, result| {
            if result.is_some() {
                ui.set_power_overlay(
                    if reboot {
                        "Rebooting tac•tus…"
                    } else {
                        "Shutting down tac•tus…"
                    }
                    .into(),
                );
            } else {
                ui.set_power_status(
                    if reboot {
                        "Reboot failed. Check tactusd logs."
                    } else {
                        "Shut down failed. Check tactusd logs."
                    }
                    .into(),
                );
            }
        },
    );
}

fn wire_system(ui: &MainWindow, ctx: &Ctx) {
    ui.global::<Activity>().on_touched(|| {
        debug("touch");
        APP.with_borrow(restart_idle_timer);
    });
    let c = ctx.clone();
    ui.on_wake(move || wake(&c));

    let c = ctx.clone();
    ui.on_brightness_moved(move |v| {
        if let Some(ui) = c.ui.upgrade() {
            ui.set_brightness_text(brightness_text(v, ui.get_brightness_max()).into());
        }
        APP.with_borrow_mut(|app| {
            app.brightness_dragging = true;
            app.brightness_pending = Some(v.round().max(0.0) as u32);
        });
        let c2 = c.clone();
        TIMERS.with(|t| {
            if !t.brightness.running() {
                t.brightness
                    .start(TimerMode::SingleShot, BRIGHTNESS_THROTTLE, move || {
                        flush_brightness(&c2);
                    });
            }
        });
    });
    let c = ctx.clone();
    ui.on_brightness_released(move |v| {
        if let Some(ui) = c.ui.upgrade() {
            ui.set_brightness(v);
        }
        APP.with_borrow_mut(|app| {
            app.brightness_dragging = false;
            app.brightness_pending = Some(v.round().max(0.0) as u32);
        });
        TIMERS.with(|t| t.brightness.stop());
        flush_brightness(&c);
    });

    let c = ctx.clone();
    ui.on_set_dim_after(move |s| {
        if let Ok(s) = u32::try_from(s) {
            c.send(&EngineCommand::SetDisplayDimAfter(s));
        }
    });
    let c = ctx.clone();
    ui.on_power(move |action| power(&c, action.as_str()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tactus_protocol::{AudioCardInfo, AudioSyncStatus};

    fn status(card_match: &str, ids: &[&str]) -> AudioSyncStatus {
        AudioSyncStatus {
            card_match: card_match.into(),
            cards: ids
                .iter()
                .map(|id| AudioCardInfo {
                    id: (*id).into(),
                    name: String::new(),
                })
                .collect(),
            ..AudioSyncStatus::default()
        }
    }

    #[test]
    fn cv_cards_mark_the_configured_choice() {
        let c = cv_card_choices(&status("auto", &["Headphones", "Device"]));
        assert_eq!(c.len(), 3);
        assert!(c[0].active && !c[1].active && !c[2].active);
        let c = cv_card_choices(&status("device", &["Headphones", "Device"]));
        assert!(!c[0].active && c[2].active);
        // An unplugged choice stays visible and selected.
        let c = cv_card_choices(&status("Device", &["Headphones"]));
        assert_eq!(c.len(), 3);
        assert!(c[2].active && c[2].value == "Device");
        // Too many cards: the active one is kept within the row.
        let c = cv_card_choices(&status("F", &["A", "B", "C", "D", "E", "F"]));
        assert_eq!(c.len(), MAX_CV_CARDS);
        assert!(c[MAX_CV_CARDS - 1].active);
    }
}
