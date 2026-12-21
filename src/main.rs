//! `tokplan` — the Token Planner CLI.
//!
//! Reads Claude usage and prints an at-a-glance readout of every limit bucket
//! with pacing ("on schedule vs off schedule") and reset countdowns. `--watch`
//! turns it into a live terminal dashboard; the underlying engine is the same
//! `token_planner` library the overlay will use.

use std::fs;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::thread::sleep;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Local, Utc};
use token_planner::*;

struct Opts {
    watch: bool,
    interval: u64,
    json: bool,
    status: bool,
    only: Vec<String>,
    color: bool,
    help: bool,
}

fn parse_opts() -> Opts {
    let mut o = Opts {
        watch: false,
        interval: 120,
        json: false,
        status: false,
        only: Vec::new(),
        color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        help: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--watch" | "-w" => o.watch = true,
            "--json" => o.json = true,
            "--status" => o.status = true,
            "--only" => {
                if let Some(v) = args.next() {
                    o.only = v
                        .split(',')
                        .map(|s| s.trim().to_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
            }
            "--no-color" => o.color = false,
            "--interval" | "-i" => {
                if let Some(v) = args.next() {
                    o.interval = v.parse().unwrap_or(120).max(30);
                }
            }
            "--help" | "-h" => o.help = true,
            _ => {}
        }
    }
    o
}

// --- ANSI palette (empty strings when color is off) --------------------------

struct Palette {
    red: &'static str,
    grn: &'static str,
    ylw: &'static str,
    cyn: &'static str,
    bold: &'static str,
    dim: &'static str,
    rst: &'static str,
}

fn palette(on: bool) -> Palette {
    if on {
        Palette {
            red: "\x1b[31m",
            grn: "\x1b[32m",
            ylw: "\x1b[33m",
            cyn: "\x1b[36m",
            bold: "\x1b[1m",
            dim: "\x1b[2m",
            rst: "\x1b[0m",
        }
    } else {
        Palette {
            red: "",
            grn: "",
            ylw: "",
            cyn: "",
            bold: "",
            dim: "",
            rst: "",
        }
    }
}

fn util_color<'a>(u: f64, c: &'a Palette) -> &'a str {
    if u >= 85.0 {
        c.red
    } else if u >= 60.0 {
        c.ylw
    } else {
        c.grn
    }
}

fn bar(pct: f64, width: usize) -> String {
    let filled = (((pct / 100.0) * width as f64).round() as i64).clamp(0, width as i64) as usize;
    let mut s = String::with_capacity(width * 3);
    for _ in 0..filled {
        s.push('█');
    }
    for _ in filled..width {
        s.push('░');
    }
    s
}

fn fmt_dur(d: Duration) -> String {
    let secs = d.num_seconds();
    if secs <= 0 {
        return "now".to_string();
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

// --- Cache (last good response, for fail-soft display) -----------------------

fn cache_dir() -> PathBuf {
    std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(config_dir)
        .join("TokenPlanner")
}

fn save_cache(raw: &str) {
    let dir = cache_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let wrapped = format!(
        "{{\"fetched_at\":\"{}\",\"usage\":{}}}",
        Utc::now().to_rfc3339(),
        raw
    );
    let _ = fs::write(dir.join("last_usage.json"), wrapped);
}

fn load_cache() -> Option<(Usage, DateTime<Utc>)> {
    let s = fs::read_to_string(cache_dir().join("last_usage.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&s).ok()?;
    let when = v
        .get("fetched_at")
        .and_then(|x| x.as_str())
        .and_then(parse_reset)
        .unwrap_or_else(Utc::now);
    let usage: Usage = serde_json::from_value(v.get("usage")?.clone()).ok()?;
    Some((usage, when))
}

// --- Rendering ---------------------------------------------------------------

fn bucket_block(
    label: &str,
    b: &Bucket,
    window: Duration,
    now: DateTime<Utc>,
    big: bool,
    c: &Palette,
) -> String {
    let util = b.utilization;
    let width = if big { 30 } else { 24 };
    let col = util_color(util, c);
    let mut s = String::new();

    s.push_str(&format!(
        "{}{:<20}{} {}{}{} {}{:>3.0}%{}\n",
        c.bold,
        label,
        c.rst,
        col,
        bar(util, width),
        c.rst,
        c.bold,
        util,
        c.rst
    ));

    if let Some(p) = compute_pace(util, b.resets_at.as_deref().unwrap_or(""), window, now) {
        let (ptxt, pcol) = match p.status {
            PaceStatus::Hot => (format!("+{:.0}% over pace", p.delta), c.red),
            PaceStatus::Cool => (format!("{:.0}% under pace", p.delta), c.grn),
            PaceStatus::OnPace => ("on pace".to_string(), c.grn),
        };
        let mut line = format!(
            "   {}{}{}   {}steady ≈ {:.0}%{}",
            pcol, ptxt, c.rst, c.dim, p.ideal_pct, c.rst
        );
        if let Some(ex) = p.exhaustion {
            if ex < p.resets_at {
                line.push_str(&format!(
                    "   {}⚠ on track to hit 100% by {}{}",
                    c.red,
                    ex.with_timezone(&Local).format("%a %H:%M"),
                    c.rst
                ));
            }
        }
        s.push_str(&line);
        s.push('\n');
        s.push_str(&format!(
            "   {}resets in {} · {} UTC ({} local){}\n",
            c.dim,
            fmt_dur(p.time_to_reset),
            p.resets_at.format("%a %d %b %H:%M"),
            p.resets_at.with_timezone(&Local).format("%H:%M"),
            c.rst
        ));
    } else {
        s.push_str(&format!("   {}(could not parse reset time){}\n", c.dim, c.rst));
    }
    s.push('\n');
    s
}

fn render(u: &Usage, fetched: DateTime<Utc>, stale: bool, color: bool) {
    let c = palette(color);
    let now = Utc::now();
    let mut out = String::new();

    out.push_str(&format!(
        "{}{}TOKEN PLANNER{}  {}· account usage{}   {}{} local · {} UTC{}\n",
        c.bold,
        c.cyn,
        c.rst,
        c.dim,
        c.rst,
        c.dim,
        now.with_timezone(&Local).format("%a %d %b %H:%M"),
        now.format("%H:%M"),
        c.rst
    ));
    if stale {
        out.push_str(&format!(
            "{}⚠ cached data from {} — live fetch failed{}\n",
            c.ylw,
            fetched.with_timezone(&Local).format("%H:%M:%S"),
            c.rst
        ));
    }
    out.push('\n');

    if let Some(b) = &u.seven_day {
        out.push_str(&bucket_block(
            "WEEKLY · all models",
            b,
            weekly_window(),
            now,
            true,
            &c,
        ));
    }
    if let Some(b) = &u.five_hour {
        out.push_str(&bucket_block(
            "5-HOUR · session",
            b,
            session_window(),
            now,
            false,
            &c,
        ));
    }
    if let Some(b) = &u.seven_day_opus {
        out.push_str(&bucket_block("WEEKLY · Opus", b, weekly_window(), now, false, &c));
    }
    if let Some(b) = &u.seven_day_sonnet {
        out.push_str(&bucket_block(
            "WEEKLY · Sonnet",
            b,
            weekly_window(),
            now,
            false,
            &c,
        ));
    }
    if let Some(e) = &u.extra_usage {
        if e.is_enabled {
            out.push_str(&format!(
                "{}OVERAGE{}        {} / {} {} used\n\n",
                c.bold,
                c.rst,
                e.used_credits.unwrap_or(0.0),
                e.monthly_limit.unwrap_or(0.0),
                e.currency.clone().unwrap_or_default()
            ));
        }
    }

    // Forward-compat: surface any unknown bucket that carries a utilization.
    for (k, v) in &u.other {
        if let Some(util) = v.get("utilization").and_then(|x| x.as_f64()) {
            let resets = v
                .get("resets_at")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string());
            let b = Bucket {
                utilization: util,
                resets_at: resets,
            };
            out.push_str(&bucket_block(
                &format!("{k} (new)"),
                &b,
                weekly_window(),
                now,
                false,
                &c,
            ));
        }
    }

    print!("{out}");
    let _ = std::io::stdout().flush();
}

fn print_help() {
    println!(
        "tokplan — Token Planner: live Claude usage + pacing\n\n\
         USAGE:\n  \
         tokplan [--watch] [--interval SECS] [--json] [--status [--only LIST]] [--no-color]\n\n\
         OPTIONS:\n  \
         -w, --watch           Refresh continuously (live dashboard)\n  \
         -i, --interval SECS   Poll interval in watch mode (default 120, min 30)\n  \
         --json                Print the raw usage JSON and exit\n  \
         --status              Print Claude, Codex and Antigravity usage with pacing\n  \
         \x20                     as one JSON document (what the GNOME top-bar\n  \
         \x20                     indicator reads)\n  \
         --only LIST           With --status: only these trackers, comma-separated\n  \
         \x20                     (claude,codex,antigravity)\n  \
         --no-color            Disable ANSI color\n  \
         -h, --help            Show this help\n\n\
         ENV:\n  \
         CLAUDE_CONFIG_DIR     Override the ~/.claude location\n  \
         ANTHROPIC_BASE_URL    Override the API host\n  \
         TOKPLAN_USER_AGENT    Override the request User-Agent\n  \
         NO_COLOR              Disable color"
    );
}

fn show_cached_or_note(json: bool, color: bool) {
    if json {
        return;
    }
    if let Some((u, when)) = load_cache() {
        render(&u, when, true, color);
    }
}

fn main() {
    let o = parse_opts();
    if o.help {
        print_help();
        return;
    }
    if o.status {
        let st = token_planner::status::collect(&o.only);
        println!("{}", serde_json::to_string(&st).unwrap_or_else(|_| "{}".into()));
        return;
    }

    let mut backoff: u64 = 0;
    let mut first_ok = false;

    loop {
        if o.watch && o.color {
            print!("\x1b[2J\x1b[H"); // clear screen for a clean live refresh
            let _ = std::io::stdout().flush();
        }

        // Re-read the token every poll: it rotates ~every 8h.
        let token = match read_access_token() {
            Ok(t) => t,
            Err(e) => {
                eprintln!("token error: {e}");
                if !o.watch {
                    std::process::exit(1);
                }
                sleep(StdDuration::from_secs(o.interval));
                continue;
            }
        };

        match fetch_usage(&token) {
            Ok(fr) => {
                backoff = 0;
                first_ok = true;
                save_cache(&fr.raw);
                if o.json {
                    println!("{}", fr.raw);
                } else {
                    render(&fr.usage, Utc::now(), false, o.color);
                }
            }
            Err(FetchError::RateLimited) => {
                backoff = if backoff == 0 { 30 } else { (backoff * 2).min(600) };
                eprintln!("rate limited (429); backing off {backoff}s");
                show_cached_or_note(o.json, o.color);
            }
            Err(FetchError::Overloaded) => {
                eprintln!("anthropic busy (5xx); retrying");
                show_cached_or_note(o.json, o.color);
            }
            Err(e) => {
                eprintln!("fetch error: {e}");
                show_cached_or_note(o.json, o.color);
            }
        }

        if !o.watch {
            if !first_ok {
                std::process::exit(2);
            }
            break;
        }

        // Sleep with a little jitter (or the backoff after a 429).
        let nap = if backoff > 0 {
            backoff
        } else {
            let jitter = (Utc::now().timestamp_subsec_millis() % 21_000) as i64 - 10_000;
            ((o.interval as i64) + jitter / 1_000).max(30) as u64
        };
        sleep(StdDuration::from_secs(nap));
    }
}
