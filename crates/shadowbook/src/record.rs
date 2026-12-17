//! `shadowbook record`: unattended recording of public markets into one directory, and
//! `--list` to see what a directory holds. The format is described in `sb_feed::archive`.
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use clap::{ArgAction, Args};
use sb_feed::archive::{self, ArchiveConfig, ArchiveWriter, Retention, StreamSummary};
use sb_feed::{Feed, FeedConfig, FeedError};
use tokio::signal::unix::{SignalKind, signal};

const AFTER_HELP: &str = "\
Examples:
  shadowbook record BTC ETH --out data/markets
      Record until Ctrl-C or SIGTERM. Run it again on the same directory to continue.

  shadowbook record BTC xyz:XYZ100 @107 --out data/markets --retain-days 14
      A builder-dex perp and a spot pair too; files older than 14 days are removed.

  shadowbook record --list data/markets
      Coins, time span, gaps and size of a recording.

  shadowbook serve --replay data/markets --from 2026-12-17T14:00:00Z --to 2026-12-17T16:00:00Z
      Replay two hours of it.

Nothing is ever removed unless --retain-days or --retain-size is given.";

#[derive(Args)]
#[command(after_help = AFTER_HELP)]
pub struct RecordArgs {
    /// Markets to record, as the API names them: BTC, ETH, xyz:XYZ100, @107, PURR/USDC.
    #[arg(value_name = "COIN")]
    coins: Vec<String>,
    /// Another way to name a market; may be repeated.
    #[arg(long = "coin", value_name = "COIN")]
    coin: Vec<String>,
    /// The recording directory. Created when missing; an existing recording is continued.
    #[arg(long, value_name = "DIR", default_value = "data/markets")]
    out: PathBuf,
    /// Stop after this many seconds. Without it, record until stopped.
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
    duration_secs: Option<u64>,
    /// Seconds one file covers. An hour; a shorter period is for testing.
    #[arg(long, value_name = "SECS", default_value_t = 3600, value_parser = clap::value_parser!(u64).range(1..))]
    rollover_secs: u64,
    /// Remove this recording's files older than this many days. Off unless given.
    #[arg(long, value_name = "DAYS", value_parser = clap::value_parser!(u64).range(1..))]
    retain_days: Option<u64>,
    /// Remove this recording's oldest files once it is larger than this (500MB, 20GB; binary
    /// units). Off unless given.
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    retain_size: Option<u64>,
    /// Keep a second connection subscribed, so losing one of them leaves no gap.
    #[arg(long, action = ArgAction::SetTrue)]
    standby: bool,
    /// Show what a recording directory holds and exit.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["coins", "coin", "duration_secs", "retain_days", "retain_size", "standby"])]
    list: Option<PathBuf>,
    /// With --list: print JSON, with per-file figures.
    #[arg(long, action = ArgAction::SetTrue, requires = "list")]
    json: bool,
    /// More logging: -v info (reconnects, files closed or removed), -vv debug.
    #[arg(short, long, action = ArgAction::Count)]
    verbose: u8,
}

fn parse_size(text: &str) -> Result<u64, String> {
    let t = text.trim().to_ascii_uppercase();
    let t = t
        .strip_suffix("IB")
        .map_or(t.as_str(), |_| &t[..t.len() - 2]);
    let t = t.strip_suffix('B').unwrap_or(t);
    let (number, unit) = match t.chars().last() {
        Some('K') => (&t[..t.len() - 1], 1u64 << 10),
        Some('M') => (&t[..t.len() - 1], 1 << 20),
        Some('G') => (&t[..t.len() - 1], 1 << 30),
        Some('T') => (&t[..t.len() - 1], 1 << 40),
        _ => (t, 1),
    };
    let bytes = number
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| (n * unit as f64) as u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("cannot read {text:?} as a size; use for example 500MB or 20GB"))?;
    Ok(bytes)
}

fn size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= (1u64 << 30) as f64 {
        format!("{:.2} GB", b / (1u64 << 30) as f64)
    } else if b >= (1u64 << 20) as f64 {
        format!("{:.2} MB", b / (1u64 << 20) as f64)
    } else {
        format!("{:.1} KB", b / 1024.0)
    }
}

fn span(ms: u64) -> String {
    let s = ms / 1000;
    match (s / 86_400, s % 86_400 / 3600, s % 3600 / 60, s % 60) {
        (0, 0, 0, s) => format!("{s}s"),
        (0, 0, m, s) => format!("{m}m{s:02}s"),
        (0, h, m, _) => format!("{h}h{m:02}m"),
        (d, h, _, _) => format!("{d}d{h:02}h"),
    }
}

fn list(dir: &Path, json: bool) -> anyhow::Result<()> {
    let summary = archive::summarize(dir)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
        return Ok(());
    }
    if summary.streams.is_empty() {
        println!("{}: no recorded market data", dir.display());
        return Ok(());
    }
    let coins: Vec<&StreamSummary> = summary
        .streams
        .iter()
        .filter(|s| s.name != "feed")
        .collect();
    let first = summary
        .streams
        .iter()
        .map(|s| s.first_ms)
        .min()
        .unwrap_or(0);
    let last = summary.streams.iter().map(|s| s.last_ms).max().unwrap_or(0);
    let (raw, disk): (u64, u64) = summary
        .streams
        .iter()
        .fold((0, 0), |a, s| (a.0 + s.raw_bytes, a.1 + s.bytes));
    println!(
        "{}: {} coin{}, {} to {} ({}), {} on disk ({} before compression)",
        dir.display(),
        coins.len(),
        if coins.len() == 1 { "" } else { "s" },
        archive::iso(first),
        archive::iso(last),
        span(last - first),
        size(disk),
        size(raw),
    );
    println!(
        "\n{:<16} {:>5}  {:<20}  {:<20} {:>10} {:>8} {:>5} {:>10} {:>10} {:>12} {:>12}",
        "coin",
        "files",
        "from (UTC)",
        "to (UTC)",
        "events",
        "trades",
        "gaps",
        "raw",
        "on disk",
        "raw/hour",
        "disk/hour"
    );
    for s in &summary.streams {
        let hours = (s.last_ms - s.first_ms) as f64 / 3_600_000.0;
        let per_hour = |bytes: u64| {
            if hours > 0.0 {
                size((bytes as f64 / hours) as u64)
            } else {
                "-".into()
            }
        };
        println!(
            "{:<16} {:>5}  {:<20}  {:<20} {:>10} {:>8} {:>5} {:>10} {:>10} {:>12} {:>12}",
            s.name,
            s.files,
            archive::iso(s.first_ms / 1000 * 1000),
            archive::iso(s.last_ms / 1000 * 1000),
            s.events,
            s.trades,
            s.gap_count,
            size(s.raw_bytes),
            size(s.bytes),
            per_hour(s.raw_bytes),
            per_hour(s.bytes),
        );
    }
    for s in &summary.streams {
        if s.unindexed > 0 {
            println!(
                "\n{}: {} file{} not in the index yet (being written, or left by a crash){}",
                s.name,
                s.unindexed,
                if s.unindexed == 1 { "" } else { "s" },
                if s.unfinished > 0 {
                    "; the end is unfinished and replays as a gap"
                } else {
                    ""
                }
            );
        }
        if s.gap_count == 0 {
            continue;
        }
        println!("\n{}: {} gap{}", s.name, s.gap_count, plural(s.gap_count));
        let mut gaps = s.gaps.clone();
        gaps.sort();
        for (time, reason) in gaps.iter().take(20) {
            println!("  {}  {reason}", archive::iso(*time));
        }
        if s.gap_count > 20 {
            println!(
                "  ... {} more (--json lists up to 32 per file)",
                s.gap_count - 20
            );
        }
    }
    Ok(())
}

fn plural(n: u64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Replaces `path` with `value` through a temporary file, so a reader never sees half of it.
fn write_json(path: &Path, value: &serde_json::Value) -> anyhow::Result<()> {
    let tmp = path.with_extension("json.tmp");
    serde_json::to_writer(std::fs::File::create(&tmp)?, value)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub async fn run(args: RecordArgs) -> anyhow::Result<()> {
    if let Some(dir) = &args.list {
        return list(dir, args.json);
    }
    crate::init_logging(args.verbose, false);
    let mut coins: Vec<String> = Vec::new();
    for coin in args.coins.iter().chain(&args.coin) {
        if !coin.is_empty() && !coins.contains(coin) {
            coins.push(coin.clone());
        }
    }
    anyhow::ensure!(
        !coins.is_empty(),
        "name at least one market to record, e.g. `shadowbook record BTC ETH --out data/markets`"
    );
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    // Opened first: a directory that is not a recording, or one another recorder holds, fails
    // here before anything is subscribed.
    let mut writer = ArchiveWriter::open(ArchiveConfig {
        rollover_ms: args.rollover_secs * 1000,
        retention: Retention {
            max_age_ms: args.retain_days.map(|d| d * 86_400_000),
            max_bytes: args.retain_size,
        },
        ..ArchiveConfig::new(&args.out)
    })?;
    let (feed, mut events) = Feed::spawn(FeedConfig {
        standby: args.standby,
        ..FeedConfig::default()
    })?;
    // The replies an SDK asks for at start, so a replay of this directory needs nothing else.
    // A continued recording keeps the ones it has when upstream cannot be reached.
    let info = writer.dir().join("info");
    std::fs::create_dir_all(&info)?;
    for name in [
        "meta",
        "allPerpMetas",
        "spotMeta",
        "allMids",
        "perpsAtOpenInterestCap",
    ] {
        let request = serde_json::json!({"type": name});
        let response = info.join(format!("{name}.response.json"));
        match feed.rest().info_raw(&request).await {
            Ok(value) => {
                write_json(&info.join(format!("{name}.request.json")), &request)?;
                write_json(&response, &value)?;
            }
            Err(e) if response.exists() => {
                eprintln!("shadowbook: keeping the saved {name} reply ({e})");
            }
            Err(e) => return Err(e).with_context(|| format!("loading {name}")),
        }
    }
    for coin in &coins {
        tokio::time::timeout(Duration::from_secs(60), feed.subscribe(coin))
            .await
            .with_context(|| format!("waiting for the first {coin} book"))?
            .with_context(|| format!("subscribing {coin}"))?;
    }
    println!(
        "recording {} in {} (Ctrl-C to stop)",
        coins.join(", "),
        writer.dir().display()
    );
    let stop = async {
        let limit = async {
            match args.duration_secs {
                Some(s) => tokio::time::sleep(Duration::from_secs(s)).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = limit => {}
        }
    };
    let outcome = archive::record(&feed, &mut events, &mut writer, stop).await;
    let removed = writer.removed().len();
    // Whatever stopped the loop, close the files so they are complete and indexed.
    let dir = writer.dir().to_owned();
    writer.finish()?;
    let stats = feed.stats();
    println!(
        "{} books, {} trades, {} gaps, {} reconnects{}",
        stats.core.books,
        stats.core.trades,
        stats.core.gaps,
        stats.connects.saturating_sub(1),
        if removed > 0 {
            format!(", {removed} old files removed by retention")
        } else {
            String::new()
        }
    );
    println!("see it with: shadowbook record --list {}", dir.display());
    match outcome {
        Ok(()) => Ok(()),
        Err(FeedError::Closed) => anyhow::bail!("public feed stopped unexpectedly"),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_parse_in_binary_units() {
        assert_eq!(parse_size("500MB"), Ok(500 << 20));
        assert_eq!(parse_size("20gb"), Ok(20 << 30));
        assert_eq!(parse_size("1.5 GiB"), Ok(3 << 29));
        assert_eq!(parse_size("2T"), Ok(2 << 40));
        assert_eq!(parse_size("4096"), Ok(4096));
        assert_eq!(parse_size("64k"), Ok(64 << 10));
        for bad in ["", "0", "-1GB", "lots", "GB", "nanGB"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn spans_read_naturally() {
        assert_eq!(span(42_000), "42s");
        assert_eq!(span(605_000), "10m05s");
        assert_eq!(span(3_600_000 + 120_000), "1h02m");
        assert_eq!(span(86_400_000 * 2 + 3_600_000 * 5), "2d05h");
    }
}
