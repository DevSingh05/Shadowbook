//! Unattended recording of a public market. Each invocation owns a new directory.
use anyhow::Context;
use clap::Args;
use sb_feed::{Feed, FeedConfig, archive::ArchiveWriter};
use std::path::PathBuf;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};

#[derive(Args)]
pub struct RecordArgs {
    /// Market name, e.g. BTC, ETH, SOL.
    #[arg(long)]
    coin: String,
    /// Parent directory. Each run creates a new COIN-start_ms subdirectory.
    #[arg(long, default_value = "data/markets")]
    out: PathBuf,
    /// Stop after this many seconds of capture. Defaults to continuous.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    duration_secs: Option<u64>,
    /// Move older hours to archive/ within this run. Never deletes files.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    retain_hours: Option<u64>,
}

pub async fn run(args: RecordArgs) -> anyhow::Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let (feed, mut events) = Feed::spawn(FeedConfig::default())?;
    // Capture static SDK bootstrap replies once. Do not require fixtures from
    // this checkout to trade on a recording made by an installed binary.
    let mut metadata = Vec::new();
    for name in [
        "meta",
        "allPerpMetas",
        "spotMeta",
        "allMids",
        "perpsAtOpenInterestCap",
    ] {
        let request = serde_json::json!({"type":name});
        let response = feed
            .rest()
            .info_raw(&request)
            .await
            .with_context(|| format!("loading {name}"))?;
        metadata.push((name, request, response));
    }
    tokio::time::timeout(Duration::from_secs(60), feed.subscribe(&args.coin))
        .await
        .context("waiting for the first book")??;
    let mut run = ArchiveWriter::create(
        &args.out,
        &args.coin,
        sb_feed::live::now_ms(),
        args.retain_hours,
    )?;
    let info = run.dir().join("info");
    std::fs::create_dir(&info)?;
    for (name, request, response) in metadata {
        for (kind, value) in [("request", request), ("response", response)] {
            let path = info.join(format!("{name}.{kind}.json"));
            serde_json::to_writer(std::fs::File::create_new(path)?, &value)?;
        }
    }
    println!("recording {} in {}", args.coin, run.dir().display());
    let deadline = async {
        match args.duration_secs {
            Some(s) => tokio::time::sleep(Duration::from_secs(s)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = interrupt.recv() => break,
            _ = terminate.recv() => break,
            _ = &mut deadline => break,
            event = events.recv() => {
                let Some(event) = event else {
                    run.finish()?;
                    anyhow::bail!("public feed stopped unexpectedly");
                };
                run.push(event, feed.cache())?;
            }
        }
    }
    // Drain while shutting down so a full event channel cannot block the feed.
    let shutdown = feed.shutdown();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            event = events.recv() => match event {
                Some(event) => run.push(event, feed.cache())?,
                None => break,
            }
        }
    }
    while let Ok(event) = events.try_recv() {
        run.push(event, feed.cache())?;
    }
    run.finish()?;
    let stats = feed.stats().core;
    println!(
        "{} books, {} trades, {} gaps",
        stats.books, stats.trades, stats.gaps
    );
    Ok(())
}
