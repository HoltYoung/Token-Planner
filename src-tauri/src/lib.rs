//! Token Planner overlay — a transparent, always-on-top, click-through usage
//! watch-face. The heavy lifting (auth, fetch, pace math) lives in the shared
//! `token_planner` engine crate; this binary just polls it on a thread, emits
//! snapshots to the webview, and manages overlay behavior (hover-aware
//! ghosting, expand/collapse, a global toggle hotkey).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Local, Utc};
use serde::Serialize;
use tauri::{AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, State, WebviewWindow};
use token_planner::codex::{
    CodexClient, CodexCredits, CodexQuotaWindow, CodexRateLimit, CodexRateLimitsResult,
};
use token_planner::{
    compute_pace, fetch_usage, read_access_token, session_window, weekly_window, Bucket,
    FetchError, PaceStatus, Usage,
};

/// Polling cadence (seconds). 60s gives ~per-minute chart ticks; the engine
/// backs off hard on 429.
const POLL_SECS: u64 = 60;
/// Collapsed / expanded logical window sizes.
/// Linux system fonts run wider than Segoe UI / SF, so the collapsed face gets
/// a little more room there to keep its sub-lines from being cut off.
#[cfg(not(target_os = "linux"))]
const COLLAPSED: (f64, f64) = (252.0, 158.0);
#[cfg(target_os = "linux")]
const COLLAPSED: (f64, f64) = (280.0, 158.0);
const EXPANDED: (f64, f64) = (404.0, 642.0);

struct AppState {
    expanded: Arc<AtomicBool>,
}

// --- Snapshot sent to the webview -------------------------------------------

#[derive(Serialize, Clone)]
struct BucketView {
    key: String,
    label: String,
    util: f64,
    /// "hot" | "on" | "cool"
    status: String,
    delta: f64,
    ideal: f64,
    projected: f64,
    resets_in: String,
    resets_at: String,
    exhaustion: Option<String>,
}

/// Weekly budget burned (percentage points) over recent windows.
#[derive(Serialize, Clone, Default)]
struct Burn {
    m15: Option<f64>,
    m30: Option<f64>,
    m60: Option<f64>,
    span_secs: i64,
}

#[derive(Serialize, Clone, Default)]
struct Snapshot {
    ok: bool,
    error: Option<String>,
    stale: bool,
    fetched: String,
    weekly_pct: Option<f64>,
    weekly_status: Option<String>,
    five_pct: Option<f64>,
    buckets: Vec<BucketView>,
    burn: Burn,
    now: i64,
    weekly_reset: Option<i64>,
    weekly_window_start: Option<i64>,
    series: Vec<(i64, f64)>,
    series5: Vec<(i64, f64)>,
}

#[derive(Serialize, Clone, Default)]
struct CodexSnapshot {
    ok: bool,
    error: Option<String>,
    stale: bool,
    fetched: String,
    plan_type: Option<String>,
    weekly_pct: Option<f64>,
    weekly_status: Option<String>,
    five_pct: Option<f64>,
    buckets: Vec<BucketView>,
    burn: Burn,
    now: i64,
    weekly_reset: Option<i64>,
    weekly_window_start: Option<i64>,
    series: Vec<(i64, f64)>,
    series5: Vec<(i64, f64)>,
    credits: Option<CodexCredits>,
    reset_credits: Option<i64>,
    reached: Option<String>,
}

fn status_str(s: PaceStatus) -> String {
    match s {
        PaceStatus::Hot => "hot",
        PaceStatus::OnPace => "on",
        PaceStatus::Cool => "cool",
    }
    .to_string()
}

fn fmt_dur(d: ChronoDuration) -> String {
    let secs = d.num_seconds();
    if secs <= 0 {
        return "now".into();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

fn bucket_view(key: &str, label: &str, b: &Bucket, window: ChronoDuration) -> BucketView {
    let now = Utc::now();
    if let Some(p) = compute_pace(b.utilization, b.resets_at.as_deref().unwrap_or(""), window, now) {
        let exhaustion = p
            .exhaustion
            .filter(|e| *e < p.resets_at)
            .map(|e| e.with_timezone(&Local).format("%a %H:%M").to_string());
        BucketView {
            key: key.to_string(),
            label: label.to_string(),
            util: b.utilization,
            status: status_str(p.status),
            delta: p.delta,
            ideal: p.ideal_pct,
            projected: p.projected_end_pct,
            resets_in: fmt_dur(p.time_to_reset),
            resets_at: p
                .resets_at
                .with_timezone(&Local)
                .format("%a %d %b %H:%M")
                .to_string(),
            exhaustion,
        }
    } else {
        BucketView {
            key: key.to_string(),
            label: label.to_string(),
            util: b.utilization,
            status: "on".to_string(),
            delta: 0.0,
            ideal: 0.0,
            projected: 0.0,
            resets_in: "?".to_string(),
            resets_at: "?".to_string(),
            exhaustion: None,
        }
    }
}

fn build_snapshot(u: &Usage) -> Snapshot {
    let mut buckets = Vec::new();
    if let Some(b) = &u.seven_day {
        buckets.push(bucket_view("weekly", "Weekly", b, weekly_window()));
    }
    if let Some(b) = &u.five_hour {
        buckets.push(bucket_view("five_hour", "5-hour", b, session_window()));
    }
    if let Some(b) = &u.seven_day_opus {
        buckets.push(bucket_view("opus", "Opus wk", b, weekly_window()));
    }
    if let Some(b) = &u.seven_day_sonnet {
        buckets.push(bucket_view("sonnet", "Sonnet wk", b, weekly_window()));
    }
    let weekly = buckets.iter().find(|b| b.key == "weekly");
    Snapshot {
        ok: true,
        error: None,
        stale: false,
        fetched: Local::now().format("%H:%M:%S").to_string(),
        weekly_pct: weekly.map(|b| b.util),
        weekly_status: weekly.map(|b| b.status.clone()),
        five_pct: buckets
            .iter()
            .find(|b| b.key == "five_hour")
            .map(|b| b.util),
        buckets,
        burn: Burn::default(),
        now: 0,
        weekly_reset: None,
        weekly_window_start: None,
        series: Vec::new(),
        series5: Vec::new(),
    }
}

fn codex_limit(r: &CodexRateLimitsResult) -> Option<&CodexRateLimit> {
    r.rate_limits_by_limit_id
        .get("codex")
        .or(r.rate_limits.as_ref())
        .or_else(|| r.rate_limits_by_limit_id.values().next())
}

fn codex_reset_rfc3339(w: &CodexQuotaWindow) -> Option<String> {
    DateTime::<Utc>::from_timestamp(w.resets_at?, 0).map(|d| d.to_rfc3339())
}

fn codex_window_duration(w: &CodexQuotaWindow, fallback: ChronoDuration) -> ChronoDuration {
    w.window_duration_mins
        .map(ChronoDuration::minutes)
        .unwrap_or(fallback)
}

fn codex_bucket(key: &str, label: &str, w: &CodexQuotaWindow, fallback: ChronoDuration) -> BucketView {
    let b = Bucket {
        utilization: w.used_percent,
        resets_at: codex_reset_rfc3339(w),
    };
    bucket_view(key, label, &b, codex_window_duration(w, fallback))
}

fn codex_windows(limit: &CodexRateLimit) -> (Option<&CodexQuotaWindow>, Option<&CodexQuotaWindow>) {
    let windows = [limit.primary.as_ref(), limit.secondary.as_ref()];
    let mut weekly = None;
    let mut five_hour = None;
    for w in windows.into_iter().flatten() {
        let mins = w.window_duration_mins.unwrap_or_default();
        if mins >= 7 * 24 * 60 {
            weekly = Some(w);
        } else if five_hour.is_none() {
            five_hour = Some(w);
        }
    }
    if weekly.is_none() {
        weekly = limit.secondary.as_ref();
    }
    if five_hour.is_none() {
        five_hour = limit.primary.as_ref();
    }
    (weekly, five_hour)
}

fn build_codex_snapshot(r: &CodexRateLimitsResult) -> CodexSnapshot {
    let mut s = CodexSnapshot {
        ok: true,
        fetched: Local::now().format("%H:%M:%S").to_string(),
        reset_credits: r
            .rate_limit_reset_credits
            .as_ref()
            .and_then(|c| c.available_count),
        ..Default::default()
    };

    let Some(limit) = codex_limit(r) else {
        s.ok = false;
        s.error = Some("no Codex rate-limit bucket returned".to_string());
        return s;
    };

    s.plan_type = limit.plan_type.clone();
    s.credits = limit.credits.clone();
    s.reached = limit.rate_limit_reached_type.clone();

    let (weekly, five_hour) = codex_windows(limit);
    if let Some(w) = weekly {
        let view = codex_bucket("weekly", "Weekly", w, weekly_window());
        s.weekly_pct = Some(view.util);
        s.weekly_status = Some(view.status.clone());
        if let Some(reset) = w.resets_at {
            let duration = codex_window_duration(w, weekly_window());
            s.weekly_reset = Some(reset);
            s.weekly_window_start = Some(reset - duration.num_seconds());
        }
        s.buckets.push(view);
    }
    if let Some(w) = five_hour {
        let view = codex_bucket("five_hour", "5-hour", w, session_window());
        s.five_pct = Some(view.util);
        s.buckets.push(view);
    }

    s
}

fn stale_codex_snapshot(last: &Option<CodexSnapshot>, err: String) -> CodexSnapshot {
    match last {
        Some(s) => {
            let mut s = s.clone();
            s.stale = true;
            s.error = Some(err);
            s
        }
        None => CodexSnapshot {
            ok: false,
            error: Some(err),
            stale: true,
            fetched: Local::now().format("%H:%M:%S").to_string(),
            ..Default::default()
        },
    }
}

fn fetch_codex_rate_limits(
    client: &mut Option<CodexClient>,
) -> Result<CodexRateLimitsResult, String> {
    if client.is_none() {
        *client = Some(CodexClient::connect().map_err(|e| e.to_string())?);
    }

    let first = client
        .as_mut()
        .expect("client initialized above")
        .read_rate_limits();
    match first {
        Ok(r) => Ok(r),
        Err(e) => {
            *client = None;
            let mut fresh = CodexClient::connect()
                .map_err(|connect_err| format!("{e}; reconnect failed: {connect_err}"))?;
            let r = fresh.read_rate_limits().map_err(|read_err| read_err.to_string())?;
            *client = Some(fresh);
            Ok(r)
        }
    }
}

/// Build the chart series: full per-tick resolution for the last 6 hours (so the
/// stock-style zoomed views are crisp), and ~10-minute resolution for older data
/// (so the 1W view still has coverage without shipping thousands of points).
fn build_series(history: &[(i64, f64)], now: i64) -> Vec<(i64, f64)> {
    let recent_cutoff = now - 6 * 3600;
    let mut out = Vec::new();
    let mut last_old = 0i64;
    for &(t, u) in history {
        if t >= recent_cutoff {
            out.push((t, u));
        } else if t - last_old >= 600 {
            out.push((t, u));
            last_old = t;
        }
    }
    out
}

/// On any fetch error, re-show the last good snapshot flagged stale (or an empty
/// error snapshot if we never succeeded).
fn stale_snapshot(last: &Option<Snapshot>, err: String) -> Snapshot {
    match last {
        Some(s) => {
            let mut s = s.clone();
            s.stale = true;
            s.error = Some(err);
            s
        }
        None => Snapshot {
            ok: false,
            error: Some(err),
            stale: true,
            fetched: Local::now().format("%H:%M:%S").to_string(),
            ..Default::default()
        },
    }
}

// --- Weekly-utilization history (for burn rate) -----------------------------

fn data_dir() -> PathBuf {
    std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(token_planner::config_dir)
        .join("TokenPlanner")
}

/// Load persisted (epoch_secs, utilization) samples from `file`.
fn load_history(file: &str) -> Vec<(i64, f64)> {
    let p = data_dir().join(file);
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<(i64, f64)>>(&s).ok())
        .unwrap_or_default()
}

fn save_history(file: &str, h: &[(i64, f64)]) {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(s) = serde_json::to_string(h) {
        let _ = std::fs::write(dir.join(file), s);
    }
}

/// Percentage points burned over `window` seconds: current minus the most recent
/// sample at least `window` old. None until we have a sample that far back.
/// Clamped at 0 so a weekly reset within the window never shows negative.
fn burn_window(history: &[(i64, f64)], now: i64, current: f64, window: i64) -> Option<f64> {
    let target = now - window;
    history
        .iter()
        .rev()
        .find(|(t, _)| *t <= target)
        .map(|(_, u)| (current - u).max(0.0))
}

fn compute_burn(history: &[(i64, f64)], now: i64, current: f64) -> Burn {
    Burn {
        m15: burn_window(history, now, current, 900),
        m30: burn_window(history, now, current, 1800),
        m60: burn_window(history, now, current, 3600),
        span_secs: history.first().map(|(t, _)| now - t).unwrap_or(0),
    }
}

/// Resize the overlay to an exact logical size.
///
/// GTK sizes a *non-resizable* window from its content's own size request and
/// ignores the size we ask for (the collapsed face came out 200px tall instead
/// of 158px). So on Linux the window is technically resizable and is pinned to
/// the wanted size with matching min/max constraints instead.
fn apply_size(window: &WebviewWindow, (w, h): (f64, f64)) {
    #[cfg(target_os = "linux")]
    {
        let _ = window.set_min_size(None::<LogicalSize<f64>>);
        let _ = window.set_max_size(None::<LogicalSize<f64>>);
    }
    let _ = window.set_size(LogicalSize::new(w, h));
    #[cfg(target_os = "linux")]
    {
        let _ = window.set_min_size(Some(LogicalSize::new(w, h)));
        let _ = window.set_max_size(Some(LogicalSize::new(w, h)));
    }
}

#[tauri::command]
fn set_expanded(state: State<AppState>, window: WebviewWindow, expanded: bool) {
    state.expanded.store(expanded, Ordering::Relaxed);
    let (w, h) = if expanded { EXPANDED } else { COLLAPSED };
    // Resize while keeping the top-right corner pinned (grow left + down).
    let cur_pos = window.outer_position().ok();
    let cur_size = window.outer_size().ok();
    let scale = window.scale_factor().unwrap_or(1.0);
    apply_size(&window, (w, h));
    if let (Some(pos), Some(sz)) = (cur_pos, cur_size) {
        let new_w_phys = (w * scale).round() as i32;
        let right = pos.x + sz.width as i32;
        let _ = window.set_position(PhysicalPosition::new(right - new_w_phys, pos.y));
    }
    if expanded {
        let _ = window.set_ignore_cursor_events(false);
    }
}

/// Park the window at the top-right of the primary monitor.
fn place_top_right(win: &WebviewWindow) {
    if let Ok(Some(monitor)) = win.primary_monitor() {
        let msize = monitor.size();
        let mpos = monitor.position();
        if let Ok(wsize) = win.outer_size() {
            let margin = 16i32;
            let x = mpos.x + msize.width as i32 - wsize.width as i32 - margin;
            let y = mpos.y + margin;
            let _ = win.set_position(PhysicalPosition::new(x, y));
        }
    }
}

/// True if the window's center sits inside any currently-connected monitor.
fn is_on_screen(win: &WebviewWindow) -> bool {
    let (pos, size) = match (win.outer_position(), win.outer_size()) {
        (Ok(p), Ok(s)) => (p, s),
        _ => return true,
    };
    let cx = pos.x + size.width as i32 / 2;
    let cy = pos.y + size.height as i32 / 2;
    match win.available_monitors() {
        Ok(monitors) => monitors.iter().any(|m| {
            let mp = m.position();
            let ms = m.size();
            cx >= mp.x && cx < mp.x + ms.width as i32 && cy >= mp.y && cy < mp.y + ms.height as i32
        }),
        Err(_) => true,
    }
}

/// Show the overlay (re-parking it if it drifted off every screen).
fn show_overlay(w: &WebviewWindow) {
    if !is_on_screen(w) {
        place_top_right(w);
    }
    let _ = w.show();
    let _ = w.set_focus();
}

/// Flip overlay visibility. Debounced, because on Linux the same key press can
/// arrive twice: once from the in-app global shortcut and once from a desktop
/// shortcut that runs `app --toggle`.
fn toggle_overlay(app: &AppHandle) {
    static LAST_MS: AtomicI64 = AtomicI64::new(0);
    let now = Utc::now().timestamp_millis();
    if now - LAST_MS.swap(now, Ordering::Relaxed) < 400 {
        return;
    }
    if let Some(w) = app.get_webview_window("main") {
        match w.is_visible() {
            Ok(true) => {
                let _ = w.hide();
            }
            _ => show_overlay(&w),
        }
    }
}

/// Act on the command line of a second launch (`app --toggle|--show|--hide`),
/// forwarded to the already-running overlay by the single-instance plugin.
fn handle_cli(app: &AppHandle, args: &[String]) {
    let has = |flag: &str| args.iter().skip(1).any(|a| a == flag);
    if has("--toggle") {
        toggle_overlay(app);
    } else if has("--hide") {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.hide();
        }
    } else if let Some(w) = app.get_webview_window("main") {
        show_overlay(&w);
    }
}

/// Wayland gives ordinary windows no way to stay on top, choose their own
/// position, or grab a global hotkey — everything an overlay is made of. On a
/// Wayland session we therefore run through XWayland, where all three work.
/// Opt out with `TOKPLAN_NATIVE_WAYLAND=1` (or by setting `GDK_BACKEND`).
#[cfg(target_os = "linux")]
fn prefer_x11_on_wayland() {
    use std::env;
    let set = |k: &str| env::var_os(k).is_some_and(|v| !v.is_empty());
    let wayland = set("WAYLAND_DISPLAY")
        || env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland");
    if wayland && set("DISPLAY") && !set("GDK_BACKEND") && !set("TOKPLAN_NATIVE_WAYLAND") {
        env::set_var("GDK_BACKEND", "x11");
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Must happen before GTK initializes (i.e. before the Tauri builder runs).
    #[cfg(target_os = "linux")]
    prefer_x11_on_wayland();

    let expanded = Arc::new(AtomicBool::new(false));

    tauri::Builder::default()
        // Keep this first: a second launch hands its arguments to the running
        // overlay and exits, so `app --toggle` works as a hotkey command.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            handle_cli(app, &args);
        }))
        .manage(AppState {
            expanded: expanded.clone(),
        })
        .invoke_handler(tauri::generate_handler![set_expanded])
        .setup(move |app| {
            let win = app.get_webview_window("main").expect("main window");

            // Start ghosted (click-through) until the cursor reaches it. Windows
            // only — hover-ghosting is wired up there; other platforms stay
            // interactive so the overlay remains clickable/draggable.
            #[cfg(windows)]
            let _ = win.set_ignore_cursor_events(true);

            // Linux: see `apply_size` — re-apply the collapsed size the GTK way.
            #[cfg(target_os = "linux")]
            {
                let _ = win.set_resizable(true);
                apply_size(&win, COLLAPSED);
            }

            // Park it in the top-right corner of the primary monitor.
            place_top_right(&win);

            // Auto-recover: if the overlay ends up off every screen (e.g. the
            // monitor it was on was unplugged), snap it back to the primary one.
            {
                let win = win.clone();
                thread::spawn(move || loop {
                    thread::sleep(Duration::from_secs(3));
                    if !is_on_screen(&win) {
                        place_top_right(&win);
                    }
                });
            }

            // Poll thread: fetch -> snapshot -> emit.
            {
                let app = app.handle().clone();
                thread::spawn(move || {
                    let mut backoff: u64 = 0;
                    let mut last_good: Option<Snapshot> = None;
                    let mut history: Vec<(i64, f64)> = load_history("history.json");
                    let mut history5: Vec<(i64, f64)> = load_history("history5.json");
                    loop {
                        let mut quick = false;
                        let snap = match read_access_token() {
                            Err(e) => stale_snapshot(&last_good, format!("token: {e}")),
                            Ok(tok) => match fetch_usage(&tok) {
                                Ok(fr) => {
                                    backoff = 0;
                                    let mut s = build_snapshot(&fr.usage);
                                    let now = Utc::now().timestamp();
                                    s.now = now;
                                    if let Some(wk) = s.weekly_pct {
                                        history.push((now, wk));
                                        let cutoff = now - 7 * 86_400;
                                        history.retain(|(t, _)| *t >= cutoff);
                                        if history.len() > 4000 {
                                            let drop = history.len() - 4000;
                                            history.drain(0..drop);
                                        }
                                        save_history("history.json", &history);
                                        s.burn = compute_burn(&history, now, wk);
                                        s.series = build_series(&history, now);
                                    }
                                    if let Some(fv) = s.five_pct {
                                        history5.push((now, fv));
                                        let cutoff = now - 7 * 86_400;
                                        history5.retain(|(t, _)| *t >= cutoff);
                                        if history5.len() > 4000 {
                                            let drop = history5.len() - 4000;
                                            history5.drain(0..drop);
                                        }
                                        save_history("history5.json", &history5);
                                        s.series5 = build_series(&history5, now);
                                    }
                                    if let Some(b) = &fr.usage.seven_day {
                                        if let Some(r) = token_planner::parse_reset(
                                            b.resets_at.as_deref().unwrap_or(""),
                                        ) {
                                            let reset = r.timestamp();
                                            s.weekly_reset = Some(reset);
                                            s.weekly_window_start = Some(reset - 7 * 86_400);
                                        }
                                    }
                                    last_good = Some(s.clone());
                                    s
                                }
                                Err(FetchError::RateLimited) => {
                                    backoff = if backoff == 0 { 30 } else { (backoff * 2).min(600) };
                                    stale_snapshot(&last_good, "rate limited".into())
                                }
                                Err(FetchError::Overloaded) => {
                                    quick = true;
                                    stale_snapshot(&last_good, "Anthropic busy - retrying".into())
                                }
                                Err(e) => stale_snapshot(&last_good, format!("{e}")),
                            },
                        };
                        let _ = app.emit("usage", &snap);
                        let nap = if backoff > 0 { backoff } else if quick { 20 } else { POLL_SECS };
                        thread::sleep(Duration::from_secs(nap));
                    }
                });
            }

            // Codex poll thread: use the documented app-server account API.
            {
                let app = app.handle().clone();
                thread::spawn(move || {
                    let mut client: Option<CodexClient> = None;
                    let mut last_good: Option<CodexSnapshot> = None;
                    let mut history: Vec<(i64, f64)> = load_history("codex_history.json");
                    let mut history5: Vec<(i64, f64)> = load_history("codex_history5.json");
                    loop {
                        let snap = match fetch_codex_rate_limits(&mut client) {
                            Ok(rate_limits) => {
                                let mut s = build_codex_snapshot(&rate_limits);
                                let now = Utc::now().timestamp();
                                s.now = now;
                                if let Some(wk) = s.weekly_pct {
                                    history.push((now, wk));
                                    let cutoff = now - 7 * 86_400;
                                    history.retain(|(t, _)| *t >= cutoff);
                                    if history.len() > 4000 {
                                        let drop = history.len() - 4000;
                                        history.drain(0..drop);
                                    }
                                    save_history("codex_history.json", &history);
                                    s.burn = compute_burn(&history, now, wk);
                                    s.series = build_series(&history, now);
                                }
                                if let Some(fv) = s.five_pct {
                                    history5.push((now, fv));
                                    let cutoff = now - 7 * 86_400;
                                    history5.retain(|(t, _)| *t >= cutoff);
                                    if history5.len() > 4000 {
                                        let drop = history5.len() - 4000;
                                        history5.drain(0..drop);
                                    }
                                    save_history("codex_history5.json", &history5);
                                    s.series5 = build_series(&history5, now);
                                }
                                last_good = Some(s.clone());
                                s
                            }
                            Err(e) => stale_codex_snapshot(&last_good, e),
                        };
                        let _ = app.emit("codex_usage", &snap);
                        thread::sleep(Duration::from_secs(POLL_SECS));
                    }
                });
            }

            // Hover-aware ghosting (Windows): solid when the cursor is over the
            // widget (or it's expanded), click-through otherwise.
            #[cfg(windows)]
            {
                let win = win.clone();
                let expanded = expanded.clone();
                thread::spawn(move || {
                    use windows_sys::Win32::Foundation::POINT;
                    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
                    let mut last_ignore = true;
                    loop {
                        let mut p = POINT { x: 0, y: 0 };
                        let got = unsafe { GetCursorPos(&mut p) } != 0;
                        let inside = got
                            && match (win.outer_position(), win.outer_size()) {
                                (Ok(pos), Ok(sz)) => {
                                    p.x >= pos.x
                                        && p.x <= pos.x + sz.width as i32
                                        && p.y >= pos.y
                                        && p.y <= pos.y + sz.height as i32
                                }
                                _ => false,
                            };
                        let ignore = !(inside || expanded.load(Ordering::Relaxed));
                        if ignore != last_ignore {
                            let _ = win.set_ignore_cursor_events(ignore);
                            last_ignore = ignore;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                });
            }

            // Global hotkey: Ctrl+Alt+U toggles overlay visibility. Registration
            // can fail (key already taken, or no key grabbing on this session);
            // that must not stop the overlay — `app --toggle` still works.
            #[cfg(desktop)]
            {
                use tauri_plugin_global_shortcut::{
                    Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState,
                };
                let toggle = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyU);
                let toggle_h = toggle.clone();
                app.handle().plugin(
                    tauri_plugin_global_shortcut::Builder::new()
                        .with_handler(move |app, sc, event| {
                            if sc == &toggle_h && event.state() == ShortcutState::Pressed {
                                toggle_overlay(app);
                            }
                        })
                        .build(),
                )?;
                if let Err(e) = app.global_shortcut().register(toggle) {
                    eprintln!("token-planner: could not register Ctrl+Alt+U ({e}); use `--toggle` instead");
                }
            }

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
