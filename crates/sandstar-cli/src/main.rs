//! Sandstar CLI — command-line tools for the Sandstar engine.
//!
//! Replaces 12 separate C CLI binaries with a single binary + subcommands.
//!
//! # Usage
//!
//! ```text
//! sandstar-cli read 1113
//! sandstar-cli write 2001 1.0
//! sandstar-cli channels
//! sandstar-cli status
//! sandstar-cli poll
//! sandstar-cli shutdown
//! ```

mod client;

use clap::{Parser, Subcommand};
use sandstar_ipc::types::{EngineCommand, EngineResponse};
use sandstar_server::sax_converter;
use serde_json::json;

#[derive(Parser)]
#[command(name = "sandstar-cli", about = "Sandstar engine CLI tools")]
struct Cli {
    /// Engine server address (Unix socket path or host:port). Without it:
    /// on Unix the installed service's socket,
    /// /var/run/sandstar/sandstar-engine.sock, or /tmp/sandstar-engine.sock
    /// when there is none there; 127.0.0.1:9813 elsewhere.
    #[arg(short, long, global = true)]
    socket: Option<String>,

    /// Output response as JSON instead of human-readable text.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

/// Where the engine's socket is looked for on Unix when `--socket` is not
/// given, the wanted one first: the installed service's (its unit passes
/// this path, in a directory only the service can write into), then the
/// server's own default, which a server started by hand uses (R-89).
const UNIX_SOCKETS: [&str; 2] = [
    "/var/run/sandstar/sandstar-engine.sock",
    "/tmp/sandstar-engine.sock",
];

/// The engine's address elsewhere.
const TCP_ADDRESS: &str = "127.0.0.1:9813";

/// The engine's address and, when there is something to say about it, a
/// note for stderr. `given` (`--socket`) is used as it is. Without it, on
/// Unix the first of `UNIX_SOCKETS` that `exists`; taking the second one
/// is noted, since the engine is then not where the installed service has
/// it. Elsewhere `TCP_ADDRESS`.
fn engine_address(
    given: Option<&str>,
    unix: bool,
    exists: impl Fn(&str) -> bool,
) -> (String, Option<String>) {
    if let Some(address) = given {
        return (address.to_string(), None);
    }
    if !unix {
        return (TCP_ADDRESS.to_string(), None);
    }
    let (path, fell_back) = pick_socket(&UNIX_SOCKETS, exists);
    let note = fell_back.then(|| {
        format!(
            "note: no engine socket at {}; using {path} (is the service running?)",
            UNIX_SOCKETS[0]
        )
    });
    (path.to_string(), note)
}

/// The first of `candidates` that is there, and whether an earlier one was
/// passed over for it. When none is there, the first one: the error then
/// names the place the engine should be at.
fn pick_socket<'a>(candidates: &[&'a str], exists: impl Fn(&str) -> bool) -> (&'a str, bool) {
    let found = candidates.iter().enumerate().find(|(_, p)| exists(p));
    match found {
        Some((index, path)) => (path, index > 0),
        None => (candidates.first().copied().unwrap_or_default(), false),
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Read a channel value.
    Read {
        /// Channel number (e.g., 1113).
        channel: u32,
    },

    /// Write a value to an output channel at a priority level.
    Write {
        /// Channel number (e.g., 2001).
        channel: u32,
        /// Value to write.
        value: f64,
        /// Priority level 1-17 (default 17).
        #[arg(long, default_value_t = 17)]
        level: u8,
    },

    /// Relinquish a priority level (set to null).
    Relinquish {
        /// Channel number.
        channel: u32,
        /// Priority level to relinquish (1-17).
        level: u8,
    },

    /// Show the 17-level priority array for a channel.
    WriteLevels {
        /// Channel number.
        channel: u32,
    },

    /// Convert a raw value without writing to hardware.
    Convert {
        /// Channel number.
        channel: u32,
        /// Raw ADC value.
        raw: f64,
    },

    /// List all configured channels.
    Channels,

    /// List all loaded lookup tables.
    Tables,

    /// List all polled channels.
    Polls,

    /// Show engine status.
    Status,

    /// Trigger a poll cycle immediately.
    Poll,

    /// Shut down the engine server.
    Shutdown,

    /// Reload configuration from disk (database.zinc, tables).
    Reload,

    /// Query channel value history from the ring buffer.
    History {
        /// Channel number.
        channel: u32,
        /// Return points from the last N seconds (default: 3600 = 1 hour).
        #[arg(long, default_value_t = 3600)]
        since: u64,
        /// Maximum number of points to return (default: 100).
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },

    /// Show engine health summary (status + channel breakdown).
    Health,

    /// Show engine diagnostics (poll timing, channel health, I2C backoff).
    Diagnostics,

    /// Convert a Sedona .sax file to control.toml format.
    ConvertSax {
        /// Path to the .sax XML file.
        sax_file: String,
        /// Output path (default: stdout).
        #[arg(short, long)]
        output: Option<String>,
    },
}

fn main() {
    let cli = Cli::parse();

    // ConvertSax is a local command — no IPC needed.
    if let Commands::ConvertSax { sax_file, output } = &cli.command {
        match sax_converter::convert_sax_to_toml(sax_file) {
            Ok(result) => {
                // Print warnings to stderr.
                for w in &result.warnings {
                    eprintln!("{w}");
                }
                // Write TOML to file or stdout.
                if let Some(out_path) = output {
                    if let Err(e) = std::fs::write(out_path, &result.toml) {
                        eprintln!("error writing {out_path}: {e}");
                        std::process::exit(1);
                    }
                    eprintln!("Wrote {}", out_path);
                } else {
                    print!("{}", result.toml);
                }
                return;
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }

    // Every other command goes to the engine. The note is for stderr only:
    // stdout stays what `--json` promises.
    let (socket, note) = engine_address(cli.socket.as_deref(), cfg!(unix), |p| {
        std::path::Path::new(p).exists()
    });
    if let Some(note) = note {
        eprintln!("{note}");
    }

    // Health is a composite command — issues multiple IPC calls.
    if matches!(&cli.command, Commands::Health) {
        run_health(&socket, cli.json);
        return;
    }

    let cmd = match &cli.command {
        Commands::Read { channel } => EngineCommand::ReadChannel { channel: *channel },
        Commands::Write {
            channel,
            value,
            level,
        } => EngineCommand::WriteChannel {
            channel: *channel,
            value: *value,
            level: *level,
        },
        Commands::Relinquish { channel, level } => EngineCommand::RelinquishLevel {
            channel: *channel,
            level: *level,
        },
        Commands::WriteLevels { channel } => EngineCommand::GetWriteLevels { channel: *channel },
        Commands::Convert { channel, raw } => EngineCommand::ConvertValue {
            channel: *channel,
            raw: *raw,
        },
        Commands::Channels => EngineCommand::ListChannels,
        Commands::Tables => EngineCommand::ListTables,
        Commands::Polls => EngineCommand::ListPolls,
        Commands::Status => EngineCommand::Status,
        Commands::Poll => EngineCommand::PollNow,
        Commands::Shutdown => EngineCommand::Shutdown,
        Commands::Reload => EngineCommand::ReloadConfig,
        Commands::History {
            channel,
            since,
            limit,
        } => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            EngineCommand::GetHistory {
                channel: *channel,
                since_secs: now.saturating_sub(*since),
                limit: *limit,
            }
        }
        Commands::Diagnostics => EngineCommand::Diagnostics,
        Commands::Health => unreachable!("handled above"),
        Commands::ConvertSax { .. } => unreachable!("handled above"),
    };

    match client::send_command(&socket, &cmd) {
        Ok(response) => print_response(response, cli.json),
        Err(e) => {
            if cli.json {
                let err = json!({"ok": false, "error": format!("{e}")});
                println!("{}", serde_json::to_string_pretty(&err).unwrap());
            } else {
                eprintln!("error: {}", e);
                eprintln!("  is the engine server running?");
                eprintln!("  socket: {}", socket);
            }
            std::process::exit(1);
        }
    }
}

fn print_response(response: EngineResponse, as_json: bool) {
    if as_json {
        print_json(response);
    } else {
        print_text(response);
    }
}

fn print_json(response: EngineResponse) {
    let output = match response {
        EngineResponse::Ok => json!({"ok": true}),
        EngineResponse::Done(message) => done_json(&message),
        EngineResponse::Value {
            channel,
            status,
            raw,
            cur,
        } => {
            json!({"channel": channel, "status": status, "raw": raw, "cur": cur})
        }
        EngineResponse::Channels(ch) => serde_json::to_value(&ch).unwrap(),
        EngineResponse::Tables(t) => json!({"tables": t}),
        EngineResponse::Polls(p) => serde_json::to_value(&p).unwrap(),
        EngineResponse::Status(s) => serde_json::to_value(&s).unwrap(),
        EngineResponse::WriteLevels(levels) => serde_json::to_value(&levels).unwrap(),
        EngineResponse::History(entries) => serde_json::to_value(&entries).unwrap(),
        EngineResponse::Diagnostics(d) => serde_json::to_value(&d).unwrap(),
        EngineResponse::Error(msg) => {
            let err = json!({"ok": false, "error": msg});
            println!("{}", serde_json::to_string_pretty(&err).unwrap());
            std::process::exit(1);
        }
    };
    println!("{}", serde_json::to_string_pretty(&output).unwrap());
}

/// JSON for a success that carries a result line.
fn done_json(message: &str) -> serde_json::Value {
    json!({"ok": true, "message": message})
}

/// Text for a success that carries a result line. The first line stays
/// `ok`, as for a plain success, so a script that reads it keeps working.
fn done_text(message: &str) -> String {
    format!("ok\n{message}")
}

fn print_text(response: EngineResponse) {
    match response {
        EngineResponse::Ok => {
            println!("ok");
        }

        EngineResponse::Done(message) => {
            println!("{}", done_text(&message));
        }

        EngineResponse::Value {
            channel,
            status,
            raw,
            cur,
        } => {
            println!("channel: {}", channel);
            println!("status:  {}", status);
            println!("raw:     {:.4}", raw);
            println!("cur:     {:.4}", cur);
        }

        EngineResponse::Channels(channels) => {
            if channels.is_empty() {
                println!("(no channels configured)");
                return;
            }
            println!(
                "{:<8} {:<8} {:<8} {:<5} {:<10} {:<12} LABEL",
                "ID", "TYPE", "DIR", "EN", "STATUS", "CUR"
            );
            println!("{}", "-".repeat(70));
            for ch in channels {
                println!(
                    "{:<8} {:<8} {:<8} {:<5} {:<10} {:<12.4} {}",
                    ch.id,
                    ch.channel_type,
                    ch.direction,
                    if ch.enabled { "yes" } else { "no" },
                    ch.status,
                    ch.cur,
                    ch.label,
                );
            }
        }

        EngineResponse::Tables(tables) => {
            if tables.is_empty() {
                println!("(no tables loaded)");
                return;
            }
            for t in tables {
                println!("{}", t);
            }
        }

        EngineResponse::Polls(polls) => {
            if polls.is_empty() {
                println!("(no polls configured)");
                return;
            }
            println!("{:<8} {:<10} {:<12}", "CH", "STATUS", "LAST CUR");
            println!("{}", "-".repeat(32));
            for p in polls {
                println!(
                    "{:<8} {:<10} {:<12.4}",
                    p.channel, p.last_status, p.last_cur
                );
            }
        }

        EngineResponse::Status(info) => {
            println!("Sandstar Engine Status");
            println!("  uptime:      {}s", info.uptime_secs);
            println!("  channels:    {}", info.channel_count);
            println!("  polls:       {}", info.poll_count);
            println!("  tables:      {}", info.table_count);
            println!("  poll interval: {}ms", info.poll_interval_ms);
        }

        EngineResponse::WriteLevels(levels) => {
            println!("{:<6} {:<12} {:<12} WHO", "LVL", "LEVEL DIS", "VALUE");
            println!("{}", "-".repeat(44));
            for l in levels {
                let val_str = match l.val {
                    Some(v) => format!("{:.4}", v),
                    None => "null".to_string(),
                };
                println!(
                    "{:<6} {:<12} {:<12} {}",
                    l.level, l.level_dis, val_str, l.who
                );
            }
        }

        EngineResponse::Diagnostics(d) => {
            println!("Sandstar Engine Diagnostics");
            println!("===========================");
            println!("  uptime:              {}s", d.uptime_secs);
            println!("  poll count:          {}", d.poll_count);
            println!("  poll interval:       {}ms", d.poll_interval_ms);
            println!("  last poll duration:  {}ms", d.last_poll_duration_ms);
            println!("  max poll duration:   {}ms", d.max_poll_duration_ms);
            println!("  poll overruns:       {}", d.poll_overrun_count);
            println!();
            println!("  channels total:      {}", d.channels_total);
            println!("  channels fault:      {}", d.channels_fault);
            println!("  channels down:       {}", d.channels_down);
            println!("  i2c backoff active:  {}", d.i2c_backoff_active);
        }

        EngineResponse::History(entries) => {
            if entries.is_empty() {
                println!("(no history data)");
                return;
            }
            println!("{:<20} {:<12} {:<12} STATUS", "TIMESTAMP", "CUR", "RAW");
            println!("{}", "-".repeat(56));
            for e in entries {
                println!("{:<20} {:<12.4} {:<12.4} {}", e.ts, e.cur, e.raw, e.status);
            }
        }

        EngineResponse::Error(msg) => {
            eprintln!("engine error: {}", msg);
            std::process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------
// Health subcommand — composite view from Status + ListChannels + ListPolls
// ---------------------------------------------------------------------------

fn run_health(socket: &str, as_json: bool) {
    // Issue three IPC calls to gather all the data we need.
    let status = match client::send_command(socket, &EngineCommand::Status) {
        Ok(EngineResponse::Status(s)) => s,
        Ok(EngineResponse::Error(e)) => {
            eprintln!("engine error: {e}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("error: {e}\n  is the engine server running?\n  socket: {socket}");
            std::process::exit(1);
        }
        _ => {
            eprintln!("unexpected response for Status");
            std::process::exit(1);
        }
    };

    let channels = match client::send_command(socket, &EngineCommand::ListChannels) {
        Ok(EngineResponse::Channels(c)) => c,
        Ok(EngineResponse::Error(e)) => {
            eprintln!("engine error: {e}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        _ => {
            eprintln!("unexpected response for ListChannels");
            std::process::exit(1);
        }
    };

    let polls = match client::send_command(socket, &EngineCommand::ListPolls) {
        Ok(EngineResponse::Polls(p)) => p,
        Ok(EngineResponse::Error(e)) => {
            eprintln!("engine error: {e}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        _ => {
            eprintln!("unexpected response for ListPolls");
            std::process::exit(1);
        }
    };

    if as_json {
        print_health_json(&status, &channels, &polls);
    } else {
        print_health_text(&status, &channels, &polls);
    }
}

/// Format uptime seconds as a human-readable string (e.g., "2h 15m").
fn format_uptime(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    let s = secs % 60;

    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {s}s")
    } else {
        format!("{s}s")
    }
}

use sandstar_ipc::types::ChannelInfo;

/// Categorise channels by their type prefix (I2c, Virtual*, Analog, Digital, Pwm, etc.).
fn channel_type_category(ch: &ChannelInfo) -> &'static str {
    let t = ch.channel_type.as_str();
    if t.starts_with("Virtual") {
        "Virtual"
    } else if t == "I2c" {
        "I2C"
    } else if t == "Analog" {
        "Analog"
    } else if t == "Digital" {
        "Digital"
    } else if t == "Pwm" {
        "PWM"
    } else {
        "Other"
    }
}

fn print_health_text(
    status: &sandstar_ipc::types::StatusInfo,
    channels: &[ChannelInfo],
    polls: &[sandstar_ipc::types::PollInfo],
) {
    let version = env!("CARGO_PKG_VERSION");
    let uptime = format_uptime(status.uptime_secs);

    // Classify channels by status.
    let total = channels.len();
    let fault: Vec<&ChannelInfo> = channels.iter().filter(|c| c.status == "Fault").collect();
    let down: Vec<&ChannelInfo> = channels.iter().filter(|c| c.status == "Down").collect();
    let disabled: Vec<&ChannelInfo> = channels.iter().filter(|c| !c.enabled).collect();
    let ok_count = total - fault.len() - down.len() - disabled.len();

    println!("Sandstar Engine Health Report");
    println!("==============================");
    println!("Status:    active | uptime {uptime}");
    println!("Version:   {version}");
    println!();
    println!(
        "Channels:  {total} total | {f} Fault | {d} Down | {dis} Disabled | {ok} Ok",
        f = fault.len(),
        d = down.len(),
        dis = disabled.len(),
        ok = ok_count,
    );
    println!("Polls:     {} active", polls.len());
    println!("Tables:    {} loaded", status.table_count);

    // Faulted channels.
    if !fault.is_empty() {
        println!();
        println!("Faulted Channels:");
        for ch in &fault {
            println!(
                "  {:<6} {:<20} raw={:<10.1} {}",
                ch.id, ch.label, ch.raw, ch.status,
            );
        }
    }

    // Down channels.
    if !down.is_empty() {
        println!();
        println!("Down Channels:");
        for ch in &down {
            println!(
                "  {:<6} {:<20} raw={:<10.1} {}",
                ch.id, ch.label, ch.raw, ch.status,
            );
        }
    }

    // Per-type breakdown.
    let categories: &[&str] = &["Analog", "Digital", "I2C", "PWM", "Virtual", "Other"];
    println!();
    for cat in categories {
        let in_cat: Vec<&ChannelInfo> = channels
            .iter()
            .filter(|c| channel_type_category(c) == *cat)
            .collect();
        if in_cat.is_empty() {
            continue;
        }
        let cat_ok = in_cat
            .iter()
            .filter(|c| c.status == "Ok" || c.status == "Unknown")
            .count();
        let cat_down = in_cat.iter().filter(|c| c.status == "Down").count();
        let cat_fault = in_cat.iter().filter(|c| c.status == "Fault").count();
        let cat_dis = in_cat.iter().filter(|c| !c.enabled).count();
        print!("{:<10} {} channels", format!("{cat}:"), in_cat.len());
        if cat_ok > 0 {
            print!(", {cat_ok} Ok");
        }
        if cat_down > 0 {
            print!(", {cat_down} Down");
        }
        if cat_fault > 0 {
            print!(", {cat_fault} Fault");
        }
        if cat_dis > 0 {
            print!(", {cat_dis} Disabled");
        }
        println!();
    }
}

fn print_health_json(
    status: &sandstar_ipc::types::StatusInfo,
    channels: &[ChannelInfo],
    polls: &[sandstar_ipc::types::PollInfo],
) {
    let version = env!("CARGO_PKG_VERSION");
    let total = channels.len();
    let fault_count = channels.iter().filter(|c| c.status == "Fault").count();
    let down_count = channels.iter().filter(|c| c.status == "Down").count();
    let disabled_count = channels.iter().filter(|c| !c.enabled).count();
    let ok_count = total - fault_count - down_count - disabled_count;

    let fault_list: Vec<_> = channels
        .iter()
        .filter(|c| c.status == "Fault")
        .map(|c| json!({"id": c.id, "label": c.label, "raw": c.raw, "status": c.status}))
        .collect();

    let down_list: Vec<_> = channels
        .iter()
        .filter(|c| c.status == "Down")
        .map(|c| json!({"id": c.id, "label": c.label, "raw": c.raw, "status": c.status}))
        .collect();

    // Per-type breakdown.
    let mut type_breakdown = serde_json::Map::new();
    for cat in &["Analog", "Digital", "I2C", "PWM", "Virtual", "Other"] {
        let in_cat: Vec<&ChannelInfo> = channels
            .iter()
            .filter(|c| channel_type_category(c) == *cat)
            .collect();
        if in_cat.is_empty() {
            continue;
        }
        type_breakdown.insert(
            cat.to_string(),
            json!({
                "total": in_cat.len(),
                "ok": in_cat.iter().filter(|c| c.status == "Ok" || c.status == "Unknown").count(),
                "down": in_cat.iter().filter(|c| c.status == "Down").count(),
                "fault": in_cat.iter().filter(|c| c.status == "Fault").count(),
                "disabled": in_cat.iter().filter(|c| !c.enabled).count(),
            }),
        );
    }

    let output = json!({
        "version": version,
        "uptime_secs": status.uptime_secs,
        "uptime_human": format_uptime(status.uptime_secs),
        "channels": {
            "total": total,
            "ok": ok_count,
            "fault": fault_count,
            "down": down_count,
            "disabled": disabled_count,
        },
        "polls": polls.len(),
        "tables": status.table_count,
        "faulted_channels": fault_list,
        "down_channels": down_list,
        "type_breakdown": type_breakdown,
    });
    println!("{}", serde_json::to_string_pretty(&output).unwrap());
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn try_parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn test_status_subcommand() {
        let cli = try_parse(&["sandstar-cli", "status"]).unwrap();
        assert!(matches!(cli.command, Commands::Status));
    }

    #[test]
    fn test_channels_subcommand() {
        let cli = try_parse(&["sandstar-cli", "channels"]).unwrap();
        assert!(matches!(cli.command, Commands::Channels));
    }

    #[test]
    fn test_polls_subcommand() {
        let cli = try_parse(&["sandstar-cli", "polls"]).unwrap();
        assert!(matches!(cli.command, Commands::Polls));
    }

    #[test]
    fn test_tables_subcommand() {
        let cli = try_parse(&["sandstar-cli", "tables"]).unwrap();
        assert!(matches!(cli.command, Commands::Tables));
    }

    #[test]
    fn test_read_subcommand() {
        let cli = try_parse(&["sandstar-cli", "read", "1113"]).unwrap();
        match cli.command {
            Commands::Read { channel } => assert_eq!(channel, 1113),
            _ => panic!("expected Read command"),
        }
    }

    #[test]
    fn test_write_subcommand_default_level() {
        let cli = try_parse(&["sandstar-cli", "write", "2001", "72.5"]).unwrap();
        match cli.command {
            Commands::Write {
                channel,
                value,
                level,
            } => {
                assert_eq!(channel, 2001);
                assert!((value - 72.5).abs() < f64::EPSILON);
                assert_eq!(level, 17); // default
            }
            _ => panic!("expected Write command"),
        }
    }

    #[test]
    fn test_write_subcommand_custom_level() {
        let cli = try_parse(&["sandstar-cli", "write", "2001", "72.5", "--level", "8"]).unwrap();
        match cli.command {
            Commands::Write {
                channel,
                value,
                level,
            } => {
                assert_eq!(channel, 2001);
                assert!((value - 72.5).abs() < f64::EPSILON);
                assert_eq!(level, 8);
            }
            _ => panic!("expected Write command"),
        }
    }

    #[test]
    fn test_json_flag() {
        let cli = try_parse(&["sandstar-cli", "--json", "status"]).unwrap();
        assert!(cli.json);
        assert!(matches!(cli.command, Commands::Status));
    }

    #[test]
    fn test_history_subcommand_defaults() {
        let cli = try_parse(&["sandstar-cli", "history", "1113"]).unwrap();
        match cli.command {
            Commands::History {
                channel,
                since,
                limit,
            } => {
                assert_eq!(channel, 1113);
                assert_eq!(since, 3600); // default
                assert_eq!(limit, 100); // default
            }
            _ => panic!("expected History command"),
        }
    }

    #[test]
    fn test_history_subcommand_custom_flags() {
        let cli = try_parse(&[
            "sandstar-cli",
            "history",
            "1113",
            "--since",
            "7200",
            "--limit",
            "50",
        ])
        .unwrap();
        match cli.command {
            Commands::History {
                channel,
                since,
                limit,
            } => {
                assert_eq!(channel, 1113);
                assert_eq!(since, 7200);
                assert_eq!(limit, 50);
            }
            _ => panic!("expected History command"),
        }
    }

    #[test]
    fn test_convert_sax_subcommand() {
        let cli = try_parse(&["sandstar-cli", "convert-sax", "app.sax"]).unwrap();
        match cli.command {
            Commands::ConvertSax { sax_file, output } => {
                assert_eq!(sax_file, "app.sax");
                assert!(output.is_none());
            }
            _ => panic!("expected ConvertSax command"),
        }
    }

    #[test]
    fn test_convert_sax_with_output() {
        let cli = try_parse(&[
            "sandstar-cli",
            "convert-sax",
            "app.sax",
            "-o",
            "control.toml",
        ])
        .unwrap();
        match cli.command {
            Commands::ConvertSax { sax_file, output } => {
                assert_eq!(sax_file, "app.sax");
                assert_eq!(output.as_deref(), Some("control.toml"));
            }
            _ => panic!("expected ConvertSax command"),
        }
    }

    #[test]
    fn test_health_subcommand() {
        let cli = try_parse(&["sandstar-cli", "health"]).unwrap();
        assert!(matches!(cli.command, Commands::Health));
    }

    #[test]
    fn test_health_with_json_flag() {
        let cli = try_parse(&["sandstar-cli", "--json", "health"]).unwrap();
        assert!(cli.json);
        assert!(matches!(cli.command, Commands::Health));
    }

    #[test]
    fn test_format_uptime_seconds() {
        assert_eq!(format_uptime(0), "0s");
        assert_eq!(format_uptime(45), "45s");
    }

    #[test]
    fn test_format_uptime_minutes() {
        assert_eq!(format_uptime(65), "1m 5s");
        assert_eq!(format_uptime(3599), "59m 59s");
    }

    #[test]
    fn test_format_uptime_hours() {
        assert_eq!(format_uptime(3600), "1h 0m");
        assert_eq!(format_uptime(8100), "2h 15m");
    }

    #[test]
    fn test_format_uptime_days() {
        assert_eq!(format_uptime(90061), "1d 1h 1m");
        assert_eq!(format_uptime(172800), "2d 0h 0m");
    }

    #[test]
    fn test_channel_type_category() {
        let make = |ct: &str| ChannelInfo {
            id: 0,
            label: String::new(),
            channel_type: ct.to_string(),
            direction: String::new(),
            enabled: true,
            status: "Ok".to_string(),
            cur: 0.0,
            raw: 0.0,
        };
        assert_eq!(channel_type_category(&make("Analog")), "Analog");
        assert_eq!(channel_type_category(&make("Digital")), "Digital");
        assert_eq!(channel_type_category(&make("I2c")), "I2C");
        assert_eq!(channel_type_category(&make("Pwm")), "PWM");
        assert_eq!(channel_type_category(&make("VirtualAnalog")), "Virtual");
        assert_eq!(channel_type_category(&make("VirtualDigital")), "Virtual");
        assert_eq!(channel_type_category(&make("SomeNewType")), "Other");
    }

    const SERVICE_SOCKET: &str = "/var/run/sandstar/sandstar-engine.sock";
    const TMP_SOCKET: &str = "/tmp/sandstar-engine.sock";

    #[test]
    fn no_socket_option_is_not_an_address_yet() {
        let cli = try_parse(&["sandstar-cli", "status"]).unwrap();
        assert_eq!(cli.socket, None);
    }

    #[test]
    fn a_given_socket_is_used_as_it_is_and_nothing_is_looked_for() {
        let never = |_: &str| -> bool { panic!("no place is looked at") };
        assert_eq!(
            engine_address(Some("/somewhere/else.sock"), true, never),
            ("/somewhere/else.sock".to_string(), None)
        );
        assert_eq!(
            engine_address(Some("127.0.0.1:5000"), false, never),
            ("127.0.0.1:5000".to_string(), None)
        );
    }

    #[test]
    fn on_unix_the_services_socket_is_the_address_when_it_is_there() {
        let both = |_: &str| true;
        assert_eq!(
            engine_address(None, true, both),
            (SERVICE_SOCKET.to_string(), None)
        );
        let only_the_services = |p: &str| p == SERVICE_SOCKET;
        assert_eq!(
            engine_address(None, true, only_the_services),
            (SERVICE_SOCKET.to_string(), None)
        );
    }

    #[test]
    fn on_unix_the_socket_in_tmp_is_taken_with_a_note_when_the_services_is_not_there() {
        let only_tmp = |p: &str| p == TMP_SOCKET;
        let (address, note) = engine_address(None, true, only_tmp);
        assert_eq!(address, TMP_SOCKET);
        let note = note.expect("falling back is said");
        assert!(note.starts_with("note: "), "{note}");
        assert!(
            note.contains(SERVICE_SOCKET) && note.contains(TMP_SOCKET),
            "{note}"
        );
    }

    #[test]
    fn on_unix_with_no_socket_anywhere_the_services_place_is_named() {
        let none = |_: &str| false;
        assert_eq!(
            engine_address(None, true, none),
            (SERVICE_SOCKET.to_string(), None)
        );
    }

    #[test]
    fn off_unix_the_address_is_the_tcp_one_and_no_place_is_looked_at() {
        let never = |_: &str| -> bool { panic!("no place is looked at") };
        assert_eq!(
            engine_address(None, false, never),
            ("127.0.0.1:9813".to_string(), None)
        );
    }

    #[test]
    fn picking_from_no_candidates_gives_an_empty_address() {
        assert_eq!(pick_socket(&[], |_| true), ("", false));
    }

    /// The `ExecStart` command of a unit, its continued lines joined and
    /// the comment lines among them left out.
    fn exec_start(unit: &str) -> Vec<&str> {
        let mut words = Vec::new();
        let mut lines = unit.lines().map(str::trim);
        while let Some(line) = lines.next() {
            let Some(first) = line.strip_prefix("ExecStart=") else {
                continue;
            };
            let mut part = first;
            loop {
                words.extend(part.trim_end_matches('\\').split_whitespace());
                if !part.ends_with('\\') {
                    break;
                }
                // A comment line inside the command gives it nothing.
                match lines.find(|l| !l.starts_with(['#', ';'])) {
                    Some(next) => part = next,
                    None => break,
                }
            }
            break;
        }
        words
    }

    #[test]
    fn exec_start_reads_only_the_command_and_its_continued_lines() {
        let unit = "# --socket /tmp/a\nExecStart=/bin/x \\\n  --pid-file /run/p \\\n  --log x\n--socket /tmp/b\n";
        assert_eq!(
            exec_start(unit),
            ["/bin/x", "--pid-file", "/run/p", "--log", "x"]
        );
        assert_eq!(
            exec_start("ExecStart=/bin/x \\\n# --socket /tmp/c \\\n  --log x\n"),
            ["/bin/x", "--log", "x"]
        );
        assert!(exec_start("Restart=on-failure\n").is_empty());
    }

    /// The unit that is installed on the device: the CLI looks first where
    /// it puts the socket, and that is not a place other users can write to.
    #[test]
    fn the_unit_puts_the_socket_where_the_cli_looks_first() {
        let unit = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../etc/sandstar-engine.service"
        ));
        let command = exec_start(unit);
        let value_of = |flag: &str| -> &str {
            let at = command.iter().position(|word| *word == flag);
            at.and_then(|i| command.get(i + 1))
                .copied()
                .unwrap_or_default()
        };
        let socket = value_of("--socket");
        let pid_file = value_of("--pid-file");
        let dir_of = |p: &str| p.rsplit_once('/').map(|(dir, _)| dir.to_string());

        assert_eq!(socket, SERVICE_SOCKET);
        assert_eq!(UNIX_SOCKETS, [SERVICE_SOCKET, TMP_SOCKET]);
        assert_eq!(dir_of(socket), dir_of(pid_file), "beside the pid file");
        assert_eq!(dir_of(socket).as_deref(), Some("/var/run/sandstar"));
        assert!(
            unit.lines()
                .any(|l| l.trim() == "RuntimeDirectory=sandstar"),
            "systemd makes that directory for the service"
        );
    }

    #[test]
    fn test_custom_socket() {
        let cli = try_parse(&["sandstar-cli", "-s", "127.0.0.1:5000", "status"]).unwrap();
        assert_eq!(cli.socket.as_deref(), Some("127.0.0.1:5000"));
    }

    #[test]
    fn test_shutdown_subcommand() {
        let cli = try_parse(&["sandstar-cli", "shutdown"]).unwrap();
        assert!(matches!(cli.command, Commands::Shutdown));
    }

    #[test]
    fn a_result_line_follows_ok_in_text_and_is_a_field_in_json() {
        let summary = "channels: 0 added | errors=0; control: unchanged";
        let text = done_text(summary);
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("ok"));
        assert_eq!(lines.next(), Some(summary));
        assert_eq!(lines.next(), None);

        let v = done_json(summary);
        assert_eq!(v["ok"], true);
        assert_eq!(v["message"], summary);
    }

    #[test]
    fn test_reload_subcommand() {
        let cli = try_parse(&["sandstar-cli", "reload"]).unwrap();
        assert!(matches!(cli.command, Commands::Reload));
    }

    #[test]
    fn test_poll_subcommand() {
        let cli = try_parse(&["sandstar-cli", "poll"]).unwrap();
        assert!(matches!(cli.command, Commands::Poll));
    }

    #[test]
    fn test_relinquish_subcommand() {
        let cli = try_parse(&["sandstar-cli", "relinquish", "2001", "8"]).unwrap();
        match cli.command {
            Commands::Relinquish { channel, level } => {
                assert_eq!(channel, 2001);
                assert_eq!(level, 8);
            }
            _ => panic!("expected Relinquish command"),
        }
    }

    #[test]
    fn test_write_levels_subcommand() {
        let cli = try_parse(&["sandstar-cli", "write-levels", "1113"]).unwrap();
        match cli.command {
            Commands::WriteLevels { channel } => assert_eq!(channel, 1113),
            _ => panic!("expected WriteLevels command"),
        }
    }

    #[test]
    fn test_diagnostics_subcommand() {
        let cli = try_parse(&["sandstar-cli", "diagnostics"]).unwrap();
        assert!(matches!(cli.command, Commands::Diagnostics));
    }
}
