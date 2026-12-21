use std::collections::BTreeMap;
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug)]
pub enum CodexError {
    Io(String),
    Protocol(String),
    Rpc(String),
    Parse(String),
}

impl std::fmt::Display for CodexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CodexError::Io(e) => write!(f, "codex io: {e}"),
            CodexError::Protocol(e) => write!(f, "codex protocol: {e}"),
            CodexError::Rpc(e) => write!(f, "codex rpc: {e}"),
            CodexError::Parse(e) => write!(f, "codex parse: {e}"),
        }
    }
}

impl std::error::Error for CodexError {}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodexRateLimitsResult {
    pub rate_limits: Option<CodexRateLimit>,
    #[serde(default)]
    pub rate_limits_by_limit_id: BTreeMap<String, CodexRateLimit>,
    pub rate_limit_reset_credits: Option<CodexResetCredits>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodexRateLimit {
    #[serde(default)]
    pub limit_id: String,
    pub limit_name: Option<String>,
    pub plan_type: Option<String>,
    pub primary: Option<CodexQuotaWindow>,
    pub secondary: Option<CodexQuotaWindow>,
    pub credits: Option<CodexCredits>,
    pub individual_limit: Option<Value>,
    pub rate_limit_reached_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodexQuotaWindow {
    #[serde(default)]
    pub used_percent: f64,
    pub window_duration_mins: Option<i64>,
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodexCredits {
    pub balance: Option<String>,
    pub has_credits: Option<bool>,
    pub unlimited: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodexResetCredits {
    pub available_count: Option<i64>,
}

pub struct CodexClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl CodexClient {
    pub fn connect() -> Result<Self, CodexError> {
        let mut child = codex_command()?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| CodexError::Io(e.to_string()))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CodexError::Protocol("missing app-server stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CodexError::Protocol("missing app-server stdout".to_string()))?;

        let mut client = Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 0,
        };

        client.request(
            "initialize",
            Some(json!({
                "clientInfo": {
                    "name": "token_planner",
                    "title": "Token Planner",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "capabilities": {
                    "experimentalApi": true
                }
            })),
        )?;
        client.notify("initialized", json!({}))?;
        Ok(client)
    }

    pub fn read_rate_limits(&mut self) -> Result<CodexRateLimitsResult, CodexError> {
        let value = self.request("account/rateLimits/read", None)?;
        serde_json::from_value(value).map_err(|e| CodexError::Parse(e.to_string()))
    }

    fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value, CodexError> {
        let id = self.next_id;
        self.next_id += 1;

        let mut msg = json!({
            "method": method,
            "id": id,
        });
        if let Some(params) = params {
            msg["params"] = params;
        }
        self.write_msg(&msg)?;

        loop {
            let mut line = String::new();
            let n = self
                .stdout
                .read_line(&mut line)
                .map_err(|e| CodexError::Io(e.to_string()))?;
            if n == 0 {
                return Err(CodexError::Protocol("app-server closed stdout".to_string()));
            }
            let msg: Value =
                serde_json::from_str(line.trim()).map_err(|e| CodexError::Parse(e.to_string()))?;
            if msg.get("id").and_then(|v| v.as_u64()) != Some(id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                return Err(CodexError::Rpc(err.to_string()));
            }
            return msg
                .get("result")
                .cloned()
                .ok_or_else(|| CodexError::Protocol("response missing result".to_string()));
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), CodexError> {
        self.write_msg(&json!({
            "method": method,
            "params": params,
        }))
    }

    fn write_msg(&mut self, msg: &Value) -> Result<(), CodexError> {
        writeln!(self.stdin, "{msg}").map_err(|e| CodexError::Io(e.to_string()))?;
        self.stdin
            .flush()
            .map_err(|e| CodexError::Io(e.to_string()))
    }
}

impl Drop for CodexClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn codex_command() -> Result<Command, CodexError> {
    let bin = find_codex_bin()
        .ok_or_else(|| CodexError::Io("codex executable not found (set CODEX_BIN)".to_string()))?;
    let mut cmd = Command::new(bin);
    cmd.arg("app-server");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(cmd)
}

fn find_codex_bin() -> Option<PathBuf> {
    if let Ok(bin) = env::var("CODEX_BIN") {
        if !bin.trim().is_empty() {
            let p = PathBuf::from(bin);
            if p.exists() {
                return Some(p);
            }
        }
    }

    let names: &[&str] = if cfg!(windows) {
        &["codex.exe", "codex.cmd", "codex.bat", "codex"]
    } else {
        &["codex"]
    };

    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            for name in names {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }

    // Apps started from a desktop launcher or at login get a minimal PATH, and
    // the ChatGPT/Codex desktop package ships its own copy outside PATH.
    #[cfg(unix)]
    {
        let home = env::var("HOME").unwrap_or_default();
        let fallbacks = [
            format!("{home}/.local/bin/codex"),
            format!("{home}/.npm-global/bin/codex"),
            format!("{home}/.bun/bin/codex"),
            "/usr/local/bin/codex".to_string(),
            "/opt/homebrew/bin/codex".to_string(),
            "/usr/lib/chatgpt/resources/codex".to_string(),
        ];
        for f in fallbacks {
            let p = PathBuf::from(f);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}
