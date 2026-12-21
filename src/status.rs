//! One-shot combined status for desktop indicators (`tokplan --status`).
//!
//! Fetches Claude, Codex and Antigravity usage in parallel, runs the pace math, keeps a
//! rolling history for burn-rate and the sparkline, and returns everything as
//! one small, stable JSON document. A front end (the GNOME top-bar extension)
//! only has to run the command on a timer and draw what it gets.
//!
//! Failures are soft: each provider falls back to its last good reading,
//! flagged `stale` with the error attached.

use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Local, Utc};
use serde::{Deserialize, Serialize};

use crate::codex::{CodexClient, CodexQuotaWindow, CodexRateLimit, CodexRateLimitsResult};
use crate::{
    compute_pace, config_dir, fetch_usage, read_access_token, session_window, weekly_window,
    PaceStatus, Usage,
};

/// How long to wait for `codex app-server` before giving up on this poll.
const CODEX_TIMEOUT_SECS: u64 = 20;
/// History is kept for one weekly window.
const HISTORY_SECS: i64 = 7 * 86_400;
const HISTORY_MAX: usize = 4000;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BucketStatus {
    /// `weekly`, `five_hour`, `opus`, `sonnet`, `scoped`, or `model` (Antigravity).
    /// The first bucket of a provider is its headline number.
    pub key: String,
    pub label: String,
    /// 0-100 percent of the limit used.
    pub util: f64,
    /// Paced buckets: `hot` | `on` | `cool` (over / on / under the steady pace).
    /// Unpaced buckets: `on` | `warn` | `hot` by how much is used.
    pub status: String,
    /// Whether `delta`, `ideal` and `projected` are meaningful.
    #[serde(default)]
    pub paced: bool,
    /// Percentage points above (+) or below (-) the steady pace.
    pub delta: f64,
    /// Where a perfectly steady spender would be right now.
    pub ideal: f64,
    /// Linear projection of utilization at reset (may exceed 100).
    pub projected: f64,
    pub resets_in: String,
    /// Local time, e.g. `Sat 26 Dec 03:00`.
    pub resets_at: String,
    pub resets_epoch: Option<i64>,
    /// Local time utilization is forecast to hit 100%, if before the reset.
    pub exhaustion: Option<String>,
}

/// Weekly budget burned (percentage points) over recent windows.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Burn {
    pub m15: Option<f64>,
    pub m30: Option<f64>,
    pub m60: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProviderStatus {
    /// False when this tracker was switched off for the run (not fetched).
    #[serde(default)]
    pub enabled: bool,
    pub ok: bool,
    /// True when this is the last good reading rather than a fresh one.
    pub stale: bool,
    pub error: Option<String>,
    /// Epoch seconds of the reading being shown.
    pub fetched: i64,
    pub plan: Option<String>,
    pub buckets: Vec<BucketStatus>,
    pub burn: Burn,
    /// Headline utilization samples `(epoch_secs, percent)` for the last 24h.
    pub series: Vec<(i64, f64)>,
    /// Free-form extra facts, already formatted for display.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Status {
    pub now: i64,
    pub claude: ProviderStatus,
    pub codex: ProviderStatus,
    #[serde(default)]
    pub antigravity: ProviderStatus,
}

fn status_str(s: PaceStatus) -> &'static str {
    match s {
        PaceStatus::Hot => "hot",
        PaceStatus::OnPace => "on",
        PaceStatus::Cool => "cool",
    }
}

fn fmt_dur(d: Duration) -> String {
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

fn bucket(
    key: &str,
    label: &str,
    util: f64,
    resets_at: Option<&str>,
    window: Duration,
    now: DateTime<Utc>,
) -> BucketStatus {
    match compute_pace(util, resets_at.unwrap_or(""), window, now) {
        Some(p) => BucketStatus {
            key: key.into(),
            label: label.into(),
            util,
            status: status_str(p.status).into(),
            paced: true,
            delta: p.delta,
            ideal: p.ideal_pct,
            projected: p.projected_end_pct,
            resets_in: fmt_dur(p.time_to_reset),
            resets_at: p
                .resets_at
                .with_timezone(&Local)
                .format("%a %d %b %H:%M")
                .to_string(),
            resets_epoch: Some(p.resets_at.timestamp()),
            exhaustion: p
                .exhaustion
                .filter(|e| *e < p.resets_at)
                .map(|e| e.with_timezone(&Local).format("%a %H:%M").to_string()),
        },
        // No reset time (an unused window): show the number without pacing.
        None => BucketStatus {
            key: key.into(),
            label: label.into(),
            util,
            status: "on".into(),
            resets_in: "—".into(),
            resets_at: "—".into(),
            ..Default::default()
        },
    }
}

// --- Persistence (shared with the overlay's history files) ------------------

fn data_dir() -> PathBuf {
    std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(config_dir)
        .join("TokenPlanner")
}

fn load_json<T: for<'de> Deserialize<'de>>(file: &str) -> Option<T> {
    let s = std::fs::read_to_string(data_dir().join(file)).ok()?;
    serde_json::from_str(&s).ok()
}

fn save_json<T: Serialize>(file: &str, value: &T) {
    let dir = data_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(s) = serde_json::to_string(value) {
        // Write-then-rename so a reader never sees a half-written file.
        let tmp = dir.join(format!("{file}.tmp"));
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(tmp, dir.join(file));
        }
    }
}

/// Append the headline reading to `file`, then fill in burn-rate and the series.
fn record_history(file: &str, p: &mut ProviderStatus, now: i64) {
    let Some(weekly) = p.buckets.first().map(|b| b.util) else {
        return;
    };
    let mut h: Vec<(i64, f64)> = load_json(file).unwrap_or_default();
    h.push((now, weekly));
    h.retain(|(t, _)| *t >= now - HISTORY_SECS);
    if h.len() > HISTORY_MAX {
        let drop = h.len() - HISTORY_MAX;
        h.drain(0..drop);
    }
    save_json(file, &h);

    let burned = |window: i64| {
        h.iter()
            .rev()
            .find(|(t, _)| *t <= now - window)
            .map(|(_, u)| (weekly - u).max(0.0))
    };
    p.burn = Burn {
        m15: burned(900),
        m30: burned(1800),
        m60: burned(3600),
    };

    // Last 24h, thinned to at most one point every 5 minutes.
    let mut last = 0i64;
    p.series = h
        .iter()
        .filter(|(t, _)| *t >= now - 86_400)
        .filter(|(t, _)| {
            let keep = *t - last >= 300 || *t == now;
            if keep {
                last = *t;
            }
            keep
        })
        .copied()
        .collect();
}

/// A fresh reading is cached; a failed one is replaced by the cached reading.
fn settle(cache_file: &str, fresh: Result<ProviderStatus, String>, now: i64) -> ProviderStatus {
    match fresh {
        Ok(mut p) => {
            p.enabled = true;
            save_json(cache_file, &p);
            p
        }
        Err(e) => match load_json::<ProviderStatus>(cache_file) {
            Some(mut last) => {
                last.enabled = true;
                last.stale = true;
                last.error = Some(e);
                last
            }
            None => ProviderStatus {
                enabled: true,
                stale: true,
                error: Some(e),
                fetched: now,
                ..Default::default()
            },
        },
    }
}

// --- Claude ------------------------------------------------------------------

/// Model-scoped weekly caps from the newer `limits` array, e.g. `("Opus", 12.0, reset)`.
fn scoped_limits(u: &Usage) -> Vec<(String, f64, Option<String>)> {
    let Some(limits) = u.other.get("limits").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    limits
        .iter()
        .filter(|l| l.get("kind").and_then(|k| k.as_str()) == Some("weekly_scoped"))
        .filter_map(|l| {
            let name = l
                .pointer("/scope/model/display_name")
                .and_then(|n| n.as_str())?;
            let pct = l
                .get("percent_precise")
                .and_then(|p| p.as_f64())
                .or_else(|| l.get("percent").and_then(|p| p.as_f64()))?;
            let reset = l
                .get("resets_at")
                .and_then(|r| r.as_str())
                .map(str::to_string);
            Some((name.to_string(), pct, reset))
        })
        .collect()
}

fn claude_status(now: DateTime<Utc>) -> Result<ProviderStatus, String> {
    let token = read_access_token()?;
    let fr = fetch_usage(&token).map_err(|e| e.to_string())?;
    let u = &fr.usage;

    let mut buckets = Vec::new();
    if let Some(b) = &u.seven_day {
        buckets.push(bucket("weekly", "Weekly", b.utilization, b.resets_at.as_deref(), weekly_window(), now));
    }
    if let Some(b) = &u.five_hour {
        buckets.push(bucket("five_hour", "5-hour", b.utilization, b.resets_at.as_deref(), session_window(), now));
    }
    if let Some(b) = &u.seven_day_opus {
        buckets.push(bucket("opus", "Opus weekly", b.utilization, b.resets_at.as_deref(), weekly_window(), now));
    }
    if let Some(b) = &u.seven_day_sonnet {
        buckets.push(bucket("sonnet", "Sonnet weekly", b.utilization, b.resets_at.as_deref(), weekly_window(), now));
    }
    for (name, pct, reset) in scoped_limits(u) {
        let label = format!("{name} weekly");
        if !buckets.iter().any(|b| b.label == label) {
            buckets.push(bucket("scoped", &label, pct, reset.as_deref(), weekly_window(), now));
        }
    }

    let mut p = ProviderStatus {
        ok: true,
        fetched: now.timestamp(),
        buckets,
        ..Default::default()
    };
    record_history("history.json", &mut p, now.timestamp());
    Ok(p)
}

// --- Codex -------------------------------------------------------------------

fn codex_limit(r: &CodexRateLimitsResult) -> Option<&CodexRateLimit> {
    r.rate_limits_by_limit_id
        .get("codex")
        .or(r.rate_limits.as_ref())
        .or_else(|| r.rate_limits_by_limit_id.values().next())
}

fn codex_bucket(
    key: &str,
    label: &str,
    w: &CodexQuotaWindow,
    fallback: Duration,
    now: DateTime<Utc>,
) -> BucketStatus {
    let reset = w
        .resets_at
        .and_then(|t| DateTime::<Utc>::from_timestamp(t, 0))
        .map(|d| d.to_rfc3339());
    let window = w.window_duration_mins.map(Duration::minutes).unwrap_or(fallback);
    bucket(key, label, w.used_percent, reset.as_deref(), window, now)
}

fn codex_status(now: DateTime<Utc>) -> Result<ProviderStatus, String> {
    // `codex app-server` is a child process we talk to over pipes; a hung one
    // must not hang the indicator, so read it on a thread with a deadline.
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let r = CodexClient::connect()
            .and_then(|mut c| c.read_rate_limits())
            .map_err(|e| e.to_string());
        let _ = tx.send(r);
    });
    let r = rx
        .recv_timeout(StdDuration::from_secs(CODEX_TIMEOUT_SECS))
        .map_err(|_| "codex did not answer in time".to_string())??;

    let limit = codex_limit(&r).ok_or("no Codex rate-limit bucket returned")?;

    // Map by window length: >= 7 days is the weekly cap, the other the 5-hour one.
    let mut weekly = None;
    let mut five = None;
    for w in [limit.primary.as_ref(), limit.secondary.as_ref()].into_iter().flatten() {
        if w.window_duration_mins.unwrap_or_default() >= 7 * 24 * 60 {
            weekly = Some(w);
        } else if five.is_none() {
            five = Some(w);
        }
    }
    let weekly = weekly.or(limit.secondary.as_ref());
    let five = five.or(limit.primary.as_ref());

    let mut buckets = Vec::new();
    if let Some(w) = weekly {
        buckets.push(codex_bucket("weekly", "Weekly", w, weekly_window(), now));
    }
    if let Some(w) = five {
        if !weekly.is_some_and(|wk| std::ptr::eq(wk, w)) {
            buckets.push(codex_bucket("five_hour", "5-hour", w, session_window(), now));
        }
    }

    let mut notes = Vec::new();
    if let Some(c) = &limit.credits {
        if c.unlimited == Some(true) {
            notes.push("Credits: unlimited".to_string());
        } else if let Some(b) = c
            .balance
            .as_deref()
            .filter(|b| b.parse::<f64>().map(|n| n != 0.0).unwrap_or(!b.is_empty()))
        {
            notes.push(format!("Credits: {b}"));
        }
    }
    if let Some(n) = r
        .rate_limit_reset_credits
        .as_ref()
        .and_then(|c| c.available_count)
        .filter(|n| *n > 0)
    {
        notes.push(format!("Reset credits: {n}"));
    }
    if let Some(reached) = limit.rate_limit_reached_type.as_deref().filter(|s| !s.is_empty()) {
        notes.push(format!("Limit reached: {reached}"));
    }

    let mut p = ProviderStatus {
        ok: true,
        fetched: now.timestamp(),
        plan: limit.plan_type.clone(),
        buckets,
        notes,
        ..Default::default()
    };
    record_history("codex_history.json", &mut p, now.timestamp());
    Ok(p)
}

// --- Antigravity -------------------------------------------------------------

/// Antigravity reports "fraction remaining" per model with no window length, so
/// there is no pace to compute; colour by how much is used instead.
fn level(used: f64) -> &'static str {
    if used >= 90.0 {
        "hot"
    } else if used >= 70.0 {
        "warn"
    } else {
        "on"
    }
}

fn antigravity_status(now: DateTime<Utc>) -> Result<ProviderStatus, String> {
    let st = crate::antigravity::read_status()?;
    if st.models.is_empty() {
        return Err("Antigravity returned no model quotas".to_string());
    }

    // One line per model family, at its most-used thinking level.
    let mut families: Vec<BucketStatus> = Vec::new();
    for m in &st.models {
        let name = crate::antigravity::family(&m.label);
        let used = (1.0 - m.remaining) * 100.0;
        let reset = m.resets_at.as_deref().and_then(crate::parse_reset);
        let b = BucketStatus {
            key: "model".into(),
            label: name.to_string(),
            util: used,
            status: level(used).into(),
            resets_in: reset.map(|r| fmt_dur(r - now)).unwrap_or_else(|| "—".into()),
            resets_at: reset
                .map(|r| r.with_timezone(&Local).format("%a %d %b %H:%M").to_string())
                .unwrap_or_else(|| "—".into()),
            resets_epoch: reset.map(|r| r.timestamp()),
            ..Default::default()
        };
        match families.iter_mut().find(|f| f.label == name) {
            Some(f) if used > f.util => *f = b,
            Some(_) => {}
            None => families.push(b),
        }
    }

    // Headline: the family closest to its limit.
    let mut top = families
        .iter()
        .fold(None::<&BucketStatus>, |best, f| match best {
            Some(b) if b.util >= f.util => Some(b),
            _ => Some(f),
        })
        .cloned()
        .unwrap_or_default();
    top.key = "top".into();

    let mut buckets = vec![top];
    buckets.extend(families);
    let mut p = ProviderStatus {
        ok: true,
        fetched: now.timestamp(),
        plan: st.plan,
        buckets,
        ..Default::default()
    };
    record_history("antigravity_history.json", &mut p, now.timestamp());
    p.burn = Burn::default(); // burn-rate is a weekly-budget notion; not shown here
    Ok(p)
}

/// The trackers `collect` knows about.
pub const PROVIDERS: [&str; 3] = ["claude", "codex", "antigravity"];

/// Fetch the wanted providers (in parallel) and return the combined status.
/// `only` limits the run to the named providers; empty means all of them.
pub fn collect(only: &[String]) -> Status {
    let now = Utc::now();
    let ts = now.timestamp();
    let want = |name: &str| only.is_empty() || only.iter().any(|o| o == name);

    let run = |name: &'static str,
               cache: &'static str,
               f: fn(DateTime<Utc>) -> Result<ProviderStatus, String>| {
        want(name).then(|| {
            thread::spawn(move || {
                let fresh = std::panic::catch_unwind(|| f(now))
                    .unwrap_or_else(|_| Err(format!("{name} reader crashed")));
                settle(cache, fresh, ts)
            })
        })
    };
    let claude = run("claude", "status_claude.json", claude_status);
    let codex = run("codex", "status_codex.json", codex_status);
    let antigravity = run("antigravity", "status_antigravity.json", antigravity_status);

    let done = |h: Option<thread::JoinHandle<ProviderStatus>>| {
        h.and_then(|h| h.join().ok()).unwrap_or_default()
    };
    Status {
        now: ts,
        claude: done(claude),
        codex: done(codex),
        antigravity: done(antigravity),
    }
}
