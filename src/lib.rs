//! `token_planner` — the engine behind Token Planner.
//!
//! It reads the local Claude Code OAuth token, calls Anthropic's account usage
//! endpoint (the same server-side aggregate shown on claude.ai/settings/usage
//! and by Claude Code's `/usage`), parses the bucketed utilization response, and
//! computes burn-rate / "on schedule vs off schedule" pacing.
//!
//! This crate is intentionally UI-free so it can back both the `tokplan` CLI and
//! the later Tauri overlay without rework.
//!
//! ## Source of truth
//! The endpoint returns a pre-weighted `utilization` percentage (0-100) per
//! bucket. Anthropic has already done all model/cache weighting server-side, so
//! the displayed number is authoritative — we never re-derive it from local logs.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

pub mod antigravity;
pub mod codex;
pub mod status;

/// Default API host. Overridable via `ANTHROPIC_BASE_URL` for testing/self-host.
pub const DEFAULT_BASE: &str = "https://api.anthropic.com";
/// User-Agent we present. Kept as the Claude Code UA on purpose (courtesy + avoids
/// a stricter rate-limit bucket). Overridable via `TOKPLAN_USER_AGENT`.
pub const USER_AGENT: &str = "claude-code/2.1.156";
/// OAuth beta header value the endpoint expects.
pub const OAUTH_BETA: &str = "oauth-2025-04-20";

// ---------------------------------------------------------------------------
// Response model
// ---------------------------------------------------------------------------

/// A single usage bucket: a percentage and when it resets.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Bucket {
    /// 0-100 percentage of this limit consumed.
    #[serde(default)]
    pub utilization: f64,
    /// ISO-8601 (microseconds + explicit UTC offset), e.g. `2026-06-06T08:00:00.0+00:00`.
    /// Nullable: a freshly-reset or unused window (e.g. Sonnet at 0%) reports `null`.
    #[serde(default)]
    pub resets_at: Option<String>,
}

/// Pay-as-you-go overage block. The only place the endpoint exposes raw
/// used/limit numbers rather than a bare percentage.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExtraUsage {
    #[serde(default)]
    pub is_enabled: bool,
    pub monthly_limit: Option<f64>,
    pub used_credits: Option<f64>,
    pub utilization: Option<f64>,
    pub currency: Option<String>,
    pub disabled_reason: Option<String>,
}

/// The full usage payload. Unknown/experimental buckets (the endpoint already
/// ships several null ones like `tangelo`, `iguana_necktie`, ...) are captured in
/// `other` so a future bucket never crashes the parser.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Usage {
    pub five_hour: Option<Bucket>,
    pub seven_day: Option<Bucket>,
    pub seven_day_opus: Option<Bucket>,
    pub seven_day_sonnet: Option<Bucket>,
    pub extra_usage: Option<ExtraUsage>,
    /// Any other top-level keys (forward-compatibility).
    #[serde(flatten)]
    pub other: BTreeMap<String, serde_json::Value>,
}

// ---------------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------------

/// `~/.claude` (or `$CLAUDE_CONFIG_DIR` if set).
pub fn config_dir() -> PathBuf {
    if let Ok(d) = env::var("CLAUDE_CONFIG_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    let home = env::var("USERPROFILE")
        .or_else(|_| env::var("HOME"))
        .unwrap_or_default();
    PathBuf::from(home).join(".claude")
}

/// Path to the Claude Code credentials file.
pub fn credentials_path() -> PathBuf {
    config_dir().join(".credentials.json")
}

fn parse_token(s: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(s.trim()).ok()?;
    v.get("claudeAiOauth")
        .and_then(|o| o.get("accessToken"))
        .and_then(|t| t.as_str())
        .map(|t| t.to_string())
}

/// On macOS, Claude Code stores the credential in the login Keychain rather than
/// a file. Read it through the `security` CLI.
#[cfg(target_os = "macos")]
fn read_token_macos_keychain() -> Option<String> {
    let out = std::process::Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            "Claude Code-credentials",
            "-w",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_token(&String::from_utf8_lossy(&out.stdout))
}

/// Read the current OAuth access token. Tries `~/.claude/.credentials.json` first
/// (Windows/Linux and some macOS setups), then the macOS Keychain. The token
/// rotates (~every 8h), so call this fresh on every poll rather than caching it.
pub fn read_access_token() -> Result<String, String> {
    let path = credentials_path();
    if let Ok(s) = fs::read_to_string(&path) {
        if let Some(tok) = parse_token(&s) {
            return Ok(tok);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(tok) = read_token_macos_keychain() {
            return Ok(tok);
        }
        return Err(format!(
            "no Claude credential found ({} missing and Keychain 'Claude Code-credentials' empty) — is Claude Code logged in?",
            path.display()
        ));
    }
    #[cfg(not(target_os = "macos"))]
    Err(format!(
        "cannot read {} — is Claude Code logged in on this machine?",
        path.display()
    ))
}

// ---------------------------------------------------------------------------
// Fetch
// ---------------------------------------------------------------------------

/// What can go wrong fetching usage.
#[derive(Debug)]
pub enum FetchError {
    /// 429 — back off and keep showing the last cached value.
    RateLimited,
    /// 5xx (e.g. 529 Overloaded) — transient; retry soon, keep the last value.
    Overloaded,
    /// 401 — token expired/invalid; opening Claude Code refreshes it.
    Unauthorized(String),
    Http(u16, String),
    Transport(String),
    Parse(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::RateLimited => write!(f, "rate limited (429)"),
            FetchError::Overloaded => write!(f, "service overloaded - retrying"),
            FetchError::Unauthorized(_) => write!(
                f,
                "unauthorized (401) — token may be expired; open Claude Code to refresh it"
            ),
            FetchError::Http(c, b) => write!(f, "http {c}: {b}"),
            FetchError::Transport(e) => write!(f, "network error: {e}"),
            FetchError::Parse(e) => write!(f, "parse error: {e}"),
        }
    }
}

impl std::error::Error for FetchError {}

/// Parsed usage plus the raw JSON body (the raw body powers `--json` and the
/// on-disk cache, so we never lose fields the typed model doesn't know about).
pub struct FetchResult {
    pub usage: Usage,
    pub raw: String,
}

/// The usage endpoint URL (honors `ANTHROPIC_BASE_URL`).
pub fn endpoint() -> String {
    let base = env::var("ANTHROPIC_BASE_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE.to_string());
    format!("{}/api/oauth/usage", base.trim_end_matches('/'))
}

/// Fetch current account usage with the given OAuth token.
pub fn fetch_usage(token: &str) -> Result<FetchResult, FetchError> {
    let url = endpoint();
    let ua = env::var("TOKPLAN_USER_AGENT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| USER_AGENT.to_string());

    let resp = ureq::get(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", OAUTH_BETA)
        .set("User-Agent", &ua)
        .timeout(std::time::Duration::from_secs(15))
        .call();

    let body = match resp {
        Ok(r) => r
            .into_string()
            .map_err(|e| FetchError::Transport(e.to_string()))?,
        Err(ureq::Error::Status(429, _)) => return Err(FetchError::RateLimited),
        Err(ureq::Error::Status(401, r)) => {
            return Err(FetchError::Unauthorized(
                r.into_string().unwrap_or_default(),
            ))
        }
        Err(ureq::Error::Status(s, _)) if s >= 500 => return Err(FetchError::Overloaded),
        Err(ureq::Error::Status(c, r)) => {
            return Err(FetchError::Http(c, r.into_string().unwrap_or_default()))
        }
        Err(e) => return Err(FetchError::Transport(e.to_string())),
    };

    let usage: Usage = serde_json::from_str(&body).map_err(|e| FetchError::Parse(e.to_string()))?;
    Ok(FetchResult { usage, raw: body })
}

// ---------------------------------------------------------------------------
// Pace math
// ---------------------------------------------------------------------------

/// Whether you're spending faster than, slower than, or on the steady pace that
/// would exactly use the limit by reset time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaceStatus {
    /// Burning faster than steady — on track to run out early.
    Hot,
    /// Within the on-pace band.
    OnPace,
    /// Burning slower than steady — headroom going unused.
    Cool,
}

/// Computed pacing/projection for one bucket.
#[derive(Debug, Clone)]
pub struct Pace {
    pub util: f64,
    /// Fraction of the window elapsed, 0..1.
    pub elapsed_frac: f64,
    /// The utilization a perfectly steady spender would be at right now.
    pub ideal_pct: f64,
    /// `util - ideal_pct`. Positive = ahead/hot, negative = headroom.
    pub delta: f64,
    pub status: PaceStatus,
    /// Linear projection of utilization at reset time (may exceed 100).
    pub projected_end_pct: f64,
    /// If projected to exceed 100%, when utilization is forecast to hit 100%.
    pub exhaustion: Option<DateTime<Utc>>,
    pub resets_at: DateTime<Utc>,
    pub time_to_reset: Duration,
}

/// Parse the endpoint's ISO-8601 (microseconds + offset) reset timestamp.
pub fn parse_reset(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Band (in percentage points) within which we call it "on pace".
pub const PACE_BAND: f64 = 5.0;

/// Compute pacing for a bucket given its utilization, reset timestamp, the
/// window length (7d weekly / 5h session), and "now".
pub fn compute_pace(
    util: f64,
    resets_at_str: &str,
    window: Duration,
    now: DateTime<Utc>,
) -> Option<Pace> {
    let resets_at = parse_reset(resets_at_str)?;
    let window_start = resets_at - window;
    let total = (resets_at - window_start).num_seconds() as f64;
    if total <= 0.0 {
        return None;
    }
    let elapsed = (now - window_start).num_seconds() as f64;
    let frac = (elapsed / total).clamp(0.0, 1.0);
    let ideal = frac * 100.0;
    let delta = util - ideal;
    let status = if delta > PACE_BAND {
        PaceStatus::Hot
    } else if delta < -PACE_BAND {
        PaceStatus::Cool
    } else {
        PaceStatus::OnPace
    };
    let projected = if frac > 0.001 { util / frac } else { 0.0 };
    let exhaustion = if util > 0.0 && projected > 100.0 && elapsed > 0.0 {
        // Constant burn rate r = util/elapsed; time from window_start to 100% = 100/r.
        let secs_to_100 = 100.0 * elapsed / util;
        Some(window_start + Duration::seconds(secs_to_100 as i64))
    } else {
        None
    };
    Some(Pace {
        util,
        elapsed_frac: frac,
        ideal_pct: ideal,
        delta,
        status,
        projected_end_pct: projected,
        exhaustion,
        resets_at,
        time_to_reset: resets_at - now,
    })
}

/// The weekly (7-day) window length.
pub fn weekly_window() -> Duration {
    Duration::days(7)
}

/// The session (5-hour) window length.
pub fn session_window() -> Duration {
    Duration::hours(5)
}
