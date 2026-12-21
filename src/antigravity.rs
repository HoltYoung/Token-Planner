//! Antigravity (Google's agentic IDE) quota reader.
//!
//! While Antigravity is running, its bundled language server listens on a
//! loopback port and publishes that port plus a per-launch CSRF token in
//! `~/.gemini/antigravity/daemon/hub_<port>.json` — the same discovery file
//! Antigravity's own windows use. `GetUserStatus` on that server returns, per
//! model, the fraction of quota remaining and when it resets.
//!
//! Nothing leaves the machine: the only request goes to 127.0.0.1, and only
//! the quota figures are kept from the reply.

use std::env;
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{json, Value};

/// One model's quota as Antigravity reports it.
#[derive(Debug, Clone)]
pub struct ModelQuota {
    /// Display label, e.g. `Gemini Neon (High)`.
    pub label: String,
    /// 0.0-1.0 of the quota still available.
    pub remaining: f64,
    /// RFC 3339 reset time, when given.
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AntigravityStatus {
    /// e.g. `Google AI Ultra`.
    pub plan: Option<String>,
    pub models: Vec<ModelQuota>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hub {
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    http_port: u16,
    #[serde(default)]
    csrf_token: String,
}

fn daemon_dir() -> PathBuf {
    let home = env::var("USERPROFILE")
        .or_else(|_| env::var("HOME"))
        .unwrap_or_default();
    PathBuf::from(home).join(".gemini").join("antigravity").join("daemon")
}

/// Discovery files left by running (or crashed) Antigravity instances.
fn hubs() -> Vec<Hub> {
    let Ok(entries) = fs::read_dir(daemon_dir()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("hub_") && name.ends_with(".json")
        })
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str::<Hub>(&s).ok())
        .filter(|h| h.http_port != 0 && !h.csrf_token.is_empty())
        // On Linux, skip files whose process is gone (a stale file after a crash).
        .filter(|h| !cfg!(target_os = "linux") || h.pid == 0 || PathBuf::from(format!("/proc/{}", h.pid)).exists())
        .collect()
}

fn query(hub: &Hub) -> Result<Value, String> {
    let url = format!(
        "http://127.0.0.1:{}/exa.language_server_pb.LanguageServerService/GetUserStatus",
        hub.http_port
    );
    ureq::post(&url)
        .set("Content-Type", "application/json")
        .set("Connect-Protocol-Version", "1")
        .set("X-Codeium-Csrf-Token", &hub.csrf_token)
        .timeout(std::time::Duration::from_secs(8))
        .send_json(json!({
            "metadata": { "ideName": "antigravity", "extensionName": "antigravity", "locale": "en" }
        }))
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("Antigravity answered HTTP {code}"),
            other => format!("Antigravity not reachable: {other}"),
        })?
        .into_json::<Value>()
        .map_err(|e| format!("Antigravity reply unreadable: {e}"))
}

/// Read the current per-model quota from a running Antigravity.
pub fn read_status() -> Result<AntigravityStatus, String> {
    let hubs = hubs();
    if hubs.is_empty() {
        return Err("Antigravity is not running".to_string());
    }
    let mut last_err = String::new();
    for hub in &hubs {
        match query(hub) {
            Ok(v) => return Ok(parse(&v)),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn parse(v: &Value) -> AntigravityStatus {
    let user = v.get("userStatus").unwrap_or(v);
    let plan = user
        .pointer("/userTier/description")
        .or_else(|| user.pointer("/userTier/name"))
        .or_else(|| user.pointer("/planStatus/planInfo/planName"))
        .and_then(|p| p.as_str())
        .filter(|p| !p.is_empty())
        .map(str::to_string);

    let models = user
        .pointer("/cascadeModelConfigData/clientModelConfigs")
        .and_then(|m| m.as_array())
        .map(|configs| {
            configs
                .iter()
                .filter_map(|c| {
                    let quota = c.get("quotaInfo")?;
                    Some(ModelQuota {
                        label: c.get("label")?.as_str()?.to_string(),
                        // An exhausted model omits the field (proto3 zero value).
                        remaining: quota
                            .get("remainingFraction")
                            .and_then(|f| f.as_f64())
                            .unwrap_or(0.0)
                            .clamp(0.0, 1.0),
                        resets_at: quota
                            .get("resetTime")
                            .and_then(|t| t.as_str())
                            .map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    AntigravityStatus { plan, models }
}

/// `Gemini Neon (High)` -> `Gemini Neon`: the thinking levels of one model
/// share a quota, so they are shown as one line.
pub fn family(label: &str) -> &str {
    match label.rfind(" (") {
        Some(i) if label.ends_with(')') => &label[..i],
        _ => label,
    }
}
