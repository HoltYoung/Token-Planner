//! Token Planner overlay — a transparent, always-on-top, click-through usage
//! watch-face. The heavy lifting (auth, fetch, pace math) lives in the shared
//! `token_planner` engine crate; this binary just polls it on a thread, emits
//! snapshots to the webview, and manages overlay behavior (hover-aware
//! ghosting, expand/collapse, a global toggle hotkey).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Local, Utc};
use serde::Serialize;
use tauri::{Emitter, LogicalSize, Manager, PhysicalPosition, State, WebviewWindow};
use token_planner::{
    compute_pace, fetch_usage, read_access_token, session_window, weekly_window, Bucket,
    FetchError, PaceStatus, Usage,
};

/// Polling cadence (seconds). 60s gives ~per-minute chart ticks; the engine
/// backs off hard on 429.
const POLL_SECS: u64 = 60;
/// Collapsed / expanded logical window sizes.
const COLLAPSED: (f64, f64) = (236.0, 104.0);
const EXPANDED: (f64, f64) = (382.0, 476.0);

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

#[tauri::command]
fn set_expanded(state: State<AppState>, window: WebviewWindow, expanded: bool) {
    state.expanded.store(expanded, Ordering::Relaxed);
    let (w, h) = if expanded { EXPANDED } else { COLLAPSED };
    // Resize while keeping the top-right corner pinned (grow left + down).
    let cur_pos = window.outer_position().ok();
    let cur_size = window.outer_size().ok();
    let scale = window.scale_factor().unwrap_or(1.0);
    let _ = window.set_size(LogicalSize::new(w, h));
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

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let expanded = Arc::new(AtomicBool::new(false));

    tauri::Builder::default()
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

            // Global hotkey: Ctrl+Alt+U toggles overlay visibility.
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
                                if let Some(w) = app.get_webview_window("main") {
                                    match w.is_visible() {
                                        Ok(true) => {
                                            let _ = w.hide();
                                        }
                                        _ => {
                                            if !is_on_screen(&w) {
                                                place_top_right(&w);
                                            }
                                            let _ = w.show();
                                            let _ = w.set_focus();
                                        }
                                    }
                                }
                            }
                        })
                        .build(),
                )?;
                app.global_shortcut().register(toggle)?;
            }

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
