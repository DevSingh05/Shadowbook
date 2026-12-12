//! Accelerated archive rotation, gaps and replay boundaries. Every test owns a new directory.
use rust_decimal::Decimal;
use sb_core::{Level, MarketEvent};
use sb_feed::{
    MarketCache, Pace,
    archive::ArchiveWriter,
    replay::{SteppedReplay, spawn_archive},
};
use std::path::{Path, PathBuf};

const H: u64 = 3_600_000;
fn create(retain: Option<u64>) -> ArchiveWriter {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "sb-archive-{:?}-{}-{}",
        std::thread::current().id(),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    ArchiveWriter::create(&root, "BTC", 1, retain).unwrap()
}

fn book(time_ms: u64) -> MarketEvent {
    let level = |price| Level {
        px: Decimal::from(price),
        sz: Decimal::ONE,
        n: 1,
    };
    MarketEvent::Book {
        coin: "BTC".into(),
        time_ms,
        bids: vec![level(100u32)],
        asks: vec![level(101u32)],
    }
}

fn count(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|p| p.path().extension().is_some_and(|s| s == "gz"))
        .count()
}

#[tokio::test]
async fn a_day_is_indexed_by_hour_and_a_window_spans_only_the_requested_events() {
    let mut a = create(None);
    let cache = MarketCache::new();
    let dir = a.dir().to_owned();
    for hour in 0..24 {
        for time in [hour * H, hour * H + 100, (hour + 1) * H - 1] {
            a.push(book(time), &cache).unwrap();
        }
    }
    a.finish().unwrap();
    assert_eq!(count(&dir), 24);
    let mut stepped = SteppedReplay::window(&dir, Some(18 * H - 1), Some(18 * H + 100)).unwrap();
    assert!(stepped.visible().book("BTC").is_none());
    assert_eq!(stepped.release().unwrap(), Some(book(18 * H - 1)));
    assert_eq!(stepped.visible().book("BTC").unwrap().time, 18 * H - 1);
    assert_eq!(stepped.release().unwrap(), Some(book(18 * H)));
    assert!(stepped.release().unwrap().is_none());
    assert!(SteppedReplay::window(&dir, Some(H), Some(H)).is_err());
    assert!(SteppedReplay::window(&dir, Some(24 * H), None).is_err());
    let source = SteppedReplay::window(&dir, Some(H), Some(H + 101)).unwrap();
    let mut rx = spawn_archive(source, Pace::AsFast);
    assert_eq!(rx.recv().await, Some(book(H)));
    assert_eq!(rx.recv().await, Some(book(H + 100)));
    assert_eq!(rx.recv().await, None);
}

#[test]
fn both_reported_and_silent_outages_replay_as_gaps() {
    let mut a = create(None);
    let dir = a.dir().to_owned();
    let cache = MarketCache::new();
    let gap = MarketEvent::Gap {
        time_ms: 11,
        coin: Some("BTC".into()),
        reason: "disconnected".into(),
    };
    for event in [book(10), gap.clone(), book(12), book(2 * H)] {
        a.push(event, &cache).unwrap();
    }
    a.finish().unwrap();
    let mut source = SteppedReplay::open(&dir).unwrap();
    assert_eq!(source.release().unwrap(), Some(book(10)));
    assert_eq!(source.release().unwrap(), Some(gap));
    assert!(source.visible().book("BTC").is_none());
    assert_eq!(source.release().unwrap(), Some(book(12)));
    assert!(matches!(
        source.release().unwrap(),
        Some(MarketEvent::Gap { time_ms: 13, .. })
    ));
    assert!(source.visible().book("BTC").is_none());
    assert_eq!(source.release().unwrap(), Some(book(2 * H)));
}

#[test]
fn retention_archives_closed_hours_without_reusing_paths() {
    let mut a = create(Some(2));
    let dir = a.dir().to_owned();
    assert!(ArchiveWriter::create(dir.parent().unwrap(), "BTC", 1, None).is_err());
    for hour in 0..4 {
        a.push(book(hour * H), &MarketCache::new()).unwrap();
    }
    a.finish().unwrap();
    assert_eq!(count(&dir), 2);
    assert_eq!(count(&dir.join("archive")), 2);
    assert_eq!(SteppedReplay::open(&dir).unwrap().next_time(), Some(2 * H));
    assert_eq!(
        SteppedReplay::open(&dir.join("archive"))
            .unwrap()
            .next_time(),
        Some(0)
    );
}
