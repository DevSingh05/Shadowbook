//! Recording directories: rollover, the index, time ranges, gaps, crash recovery, retention and
//! the older formats. Every test owns a new directory under the target's tmp directory.
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rust_decimal::Decimal;
use sb_core::{Level, MarketEvent, Side};
use sb_feed::{
    MarketCache, Pace,
    archive::{self, ArchiveConfig, ArchiveWriter, Retention},
    replay::{SteppedReplay, spawn_archive},
};

const H: u64 = 3_600_000;
/// 2026-12-17T14:00:00Z.
const T0: u64 = 1_797_516_000_000;

fn fresh(name: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "sb-archive-{name}-{}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn hourly(dir: &Path) -> ArchiveConfig {
    ArchiveConfig {
        // Tests decide when bytes reach the file.
        flush_every: Duration::from_secs(3600),
        ..ArchiveConfig::new(dir)
    }
}

fn book(coin: &str, time_ms: u64) -> MarketEvent {
    let level = |price| Level {
        px: Decimal::from(price),
        sz: Decimal::ONE,
        n: 1,
    };
    MarketEvent::Book {
        coin: coin.into(),
        time_ms,
        bids: vec![level(100u32)],
        asks: vec![level(101u32)],
    }
}

fn trade(coin: &str, time_ms: u64, tid: u64) -> MarketEvent {
    MarketEvent::Trade {
        coin: coin.into(),
        time_ms,
        px: Decimal::from(100u32),
        sz: Decimal::ONE,
        aggressor: Side::Bid,
        tid,
        hash: format!("0x{tid:064x}"),
    }
}

fn clock(time_ms: u64) -> MarketEvent {
    MarketEvent::Clock { time_ms }
}

fn gap(coin: Option<&str>, time_ms: u64, reason: &str) -> MarketEvent {
    MarketEvent::Gap {
        coin: coin.map(Into::into),
        time_ms,
        reason: reason.into(),
    }
}

fn write(dir: &Path, events: impl IntoIterator<Item = MarketEvent>) {
    let mut w = ArchiveWriter::open(hourly(dir)).unwrap();
    let cache = MarketCache::new();
    for event in events {
        w.push(event, &cache).unwrap();
    }
    w.finish().unwrap();
}

fn read(dir: &Path, from: Option<u64>, until: Option<u64>) -> Vec<MarketEvent> {
    let mut replay = SteppedReplay::window(dir, from, until).unwrap();
    let mut out = Vec::new();
    while let Some(event) = replay.release().unwrap() {
        out.push(event);
    }
    out
}

/// Every regular file below `dir`, as sorted relative paths.
fn tree(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, at: &Path, out: &mut Vec<String>) {
        for item in std::fs::read_dir(at).unwrap().flatten() {
            let path = item.path();
            if item.file_type().unwrap().is_dir() {
                walk(root, &path, out);
            } else {
                out.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

fn data_files(dir: &Path) -> Vec<String> {
    tree(dir)
        .into_iter()
        .filter(|f| f.ends_with(".events.jsonl.gz"))
        .collect()
}

fn is_gap(event: &MarketEvent, about: &str) -> bool {
    matches!(event, MarketEvent::Gap { reason, .. } if reason.contains(about))
}

#[tokio::test]
async fn a_day_of_two_coins_is_one_file_per_coin_per_hour_and_a_range_reads_only_its_events() {
    let dir = fresh("day");
    let mut events = Vec::new();
    for hour in 0..24 {
        for offset in [0, 100, H - 1] {
            let t = T0 + hour * H + offset;
            // Released in this order; equal times must replay in it.
            events.push(book("BTC", t));
            events.push(book("xyz:XYZ100", t));
        }
        events.push(clock(T0 + hour * H + 1_800_000));
    }
    write(&dir, events.clone());

    let files = data_files(&dir);
    assert_eq!(files.len(), 72, "24 hours of two coins and the feed stream");
    assert!(files.contains(&"coins/BTC/20261217T140000Z.events.jsonl.gz".to_string()));
    assert!(files.contains(&"coins/xyz%3AXYZ100/20261218T130000Z.events.jsonl.gz".to_string()));
    assert!(files.contains(&"feed/20261217T140000Z.events.jsonl.gz".to_string()));

    // The whole recording replays in the order it was released, coins interleaved. (These
    // synthetic hours are nearly empty, which a replay reports as gaps; real ones are not.)
    let mut expected = events.clone();
    expected.sort_by_key(MarketEvent::time_ms);
    let mut replayed = read(&dir, None, None);
    replayed.retain(|e| !is_gap(e, "nothing recorded between"));
    assert_eq!(replayed, expected);

    // A range is inclusive at the start and exclusive at the end, across an hour boundary.
    let (from, until) = (T0 + 18 * H - 1, T0 + 18 * H + 100);
    let window: Vec<MarketEvent> = expected
        .iter()
        .filter(|e| (from..until).contains(&e.time_ms()))
        .cloned()
        .collect();
    assert_eq!(window.len(), 4);
    assert_eq!(read(&dir, Some(from), Some(until)), window);

    // Nothing is visible to a strategy before it is released.
    let mut stepped = SteppedReplay::window(&dir, Some(from), Some(until)).unwrap();
    assert!(stepped.visible().book("BTC").is_none());
    assert_eq!(stepped.release().unwrap(), Some(book("BTC", from)));
    assert_eq!(stepped.visible().book("BTC").unwrap().time, from);

    // Empty and reversed ranges, and one past the end, are errors rather than empty replays.
    assert!(SteppedReplay::window(&dir, Some(T0 + H), Some(T0 + H)).is_err());
    let past = SteppedReplay::window(&dir, Some(T0 + 24 * H), None)
        .err()
        .unwrap();
    assert!(past.to_string().contains("2026-12-18T14:00:00Z"), "{past}");

    let source = SteppedReplay::window(&dir, Some(T0 + H), Some(T0 + H + 1)).unwrap();
    let mut rx = spawn_archive(source, Pace::AsFast);
    assert_eq!(rx.recv().await, Some(book("BTC", T0 + H)));
    assert_eq!(rx.recv().await, Some(book("xyz:XYZ100", T0 + H)));
    assert_eq!(rx.recv().await, None);
}

#[test]
fn the_index_describes_every_closed_file_and_listing_reads_nothing_else() {
    let dir = fresh("index");
    write(
        &dir,
        [
            book("BTC", T0 + 5),
            trade("BTC", T0 + 6, 1),
            trade("BTC", T0 + 7, 2),
            gap(Some("BTC"), T0 + 8, "book diverged"),
            book("BTC", T0 + 9),
            book("BTC", T0 + H + 1),
            trade("ETH", T0 + H + 2, 3),
        ],
    );
    let summary = archive::summarize(&dir).unwrap();
    let names: Vec<&str> = summary.streams.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["BTC", "ETH"]);
    let btc = &summary.streams[0];
    assert_eq!(
        (btc.files, btc.events, btc.trades, btc.gap_count),
        (2, 6, 2, 2)
    );
    assert_eq!((btc.first_ms, btc.last_ms), (T0 + 5, T0 + H + 1));
    // The recorded gap, and the hour with nothing in it between the two files.
    assert_eq!(btc.gaps[0], (T0 + 8, "book diverged".to_string()));
    assert_eq!(btc.gaps[1].0, T0 + 10);
    assert_eq!(btc.segments[0].gap_count, 1);
    assert!(btc.raw_bytes > btc.events * 50);
    let on_disk: u64 = data_files(&dir)
        .iter()
        .filter(|f| f.starts_with("coins/BTC/"))
        .map(|f| std::fs::metadata(dir.join(f)).unwrap().len())
        .sum();
    assert_eq!(btc.bytes, on_disk);
    assert_eq!(btc.segments[0].bucket_ms, T0);
    assert_eq!(btc.segments[0].span_ms, H);
    assert_eq!((btc.unindexed, btc.unfinished), (0, 0));

    // One index line per file, each naming a file that exists.
    let index = std::fs::read_to_string(dir.join("index.jsonl")).unwrap();
    let listed: Vec<String> = index
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["file"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let mut sorted = listed.clone();
    sorted.sort();
    assert_eq!(sorted, data_files(&dir));
}

#[test]
fn recorded_gaps_and_silent_stretches_both_replay_as_gaps() {
    let dir = fresh("gaps");
    let reported = gap(None, T0 + 11, "disconnected");
    write(
        &dir,
        [
            book("BTC", T0 + 10),
            reported.clone(),
            book("BTC", T0 + 12),
            // Nothing for two hours: the recorder was not running.
            book("BTC", T0 + 2 * H),
        ],
    );
    let mut source = SteppedReplay::open(&dir).unwrap();
    assert_eq!(source.release().unwrap(), Some(book("BTC", T0 + 10)));
    assert_eq!(source.release().unwrap(), Some(reported));
    assert!(
        source.visible().book("BTC").is_none(),
        "a gap takes the book away"
    );
    assert_eq!(source.release().unwrap(), Some(book("BTC", T0 + 12)));
    assert!(source.visible().book("BTC").is_some());
    let silent = source.release().unwrap().unwrap();
    assert!(
        matches!(&silent, MarketEvent::Gap { coin: None, time_ms, .. } if *time_ms == T0 + 13),
        "{silent:?}"
    );
    assert!(source.visible().book("BTC").is_none());
    assert_eq!(source.release().unwrap(), Some(book("BTC", T0 + 2 * H)));
    assert_eq!(source.release().unwrap(), None);

    // Listing counts the recorded gap on the feed stream and the hole between BTC's files.
    let summary = archive::summarize(&dir).unwrap();
    let by_name = |n: &str| summary.streams.iter().find(|s| s.name == n).unwrap();
    assert_eq!(by_name("feed").gap_count, 1);
    assert_eq!(by_name("BTC").gap_count, 1);
    assert!(by_name("BTC").gaps[0].1.contains("nothing recorded until"));
}

#[test]
fn a_file_left_half_written_by_a_crash_is_read_then_repaired_and_continued() {
    let live = fresh("crash-live");
    let crashed = fresh("crash");
    let cache = MarketCache::new();
    let mut w = ArchiveWriter::open(hourly(&live)).unwrap();
    let flushed: Vec<MarketEvent> = (0..500).map(|i| book("BTC", T0 + i * 10)).collect();
    for event in &flushed {
        w.push(event.clone(), &cache).unwrap();
    }
    w.flush().unwrap();
    // Written after the last flush: a crash loses these (a second of data at most).
    for i in 500..520 {
        w.push(book("BTC", T0 + i * 10), &cache).unwrap();
    }
    // The crash: what is on disk now, with no gzip trailer and no index line.
    let file = "coins/BTC/20261217T140000Z.events.jsonl.gz";
    std::fs::create_dir_all(crashed.join("coins/BTC")).unwrap();
    for name in ["recording.json", "index.jsonl", file] {
        std::fs::copy(live.join(name), crashed.join(name)).unwrap();
    }
    w.finish().unwrap();
    // Tear it further, in the middle of a compressed block.
    let torn = std::fs::read(crashed.join(file)).unwrap();
    std::fs::write(crashed.join(file), &torn[..torn.len() - 7]).unwrap();

    // Read as it is: every event that decodes, then a gap for the torn end.
    let events = read(&crashed, None, None);
    let (last, good) = events.split_last().unwrap();
    assert!(is_gap(last, "ends unfinished"), "{last:?}");
    assert!(good.len() >= 400 && good.len() <= 500, "{}", good.len());
    assert_eq!(good, &flushed[..good.len()]);
    let summary = archive::summarize(&crashed).unwrap();
    assert_eq!(
        (summary.streams[0].unindexed, summary.streams[0].unfinished),
        (1, 1)
    );
    assert_eq!(summary.streams[0].events, good.len() as u64);

    // The next recorder repairs and indexes the file, marks the restart and carries on in it.
    let mut w = ArchiveWriter::open(hourly(&crashed)).unwrap();
    assert!(!crashed.join(format!("{file}.tmp")).exists());
    // The torn original is kept beside the clean file, byte for byte.
    assert_eq!(
        std::fs::read(crashed.join(format!("{file}.torn"))).unwrap(),
        &torn[..torn.len() - 7]
    );
    let index = std::fs::read_to_string(crashed.join("index.jsonl")).unwrap();
    assert!(
        index.contains(file) && index.contains("\"recovered\":true"),
        "{index}"
    );
    let resumed = book("BTC", T0 + 60_000);
    w.push(resumed.clone(), &cache).unwrap();
    w.finish().unwrap();

    assert_eq!(data_files(&crashed), [file], "still one file for the hour");
    let events = read(&crashed, None, None);
    assert_eq!(events.len(), good.len() + 3);
    assert_eq!(&events[..good.len()], good);
    // Ten seconds of nothing, the recorder's own restart marker, then data again.
    assert!(is_gap(&events[good.len()], "nothing recorded between"));
    assert!(is_gap(&events[good.len() + 1], "recorder restarted"));
    assert_eq!(events[good.len() + 2], resumed);
    assert!(!events.iter().any(|e| is_gap(e, "ends unfinished")));
    let summary = archive::summarize(&crashed).unwrap();
    assert_eq!(
        (summary.streams[0].unindexed, summary.streams[0].unfinished),
        (0, 0)
    );
    assert_eq!(summary.streams[0].events, good.len() as u64 + 2);
}

#[test]
fn only_one_recorder_writes_a_directory_and_a_foreign_directory_is_refused() {
    let dir = fresh("lock");
    let w = ArchiveWriter::open(hourly(&dir)).unwrap();
    let second = ArchiveWriter::open(hourly(&dir)).err().unwrap();
    assert!(second.to_string().contains("another recorder"), "{second}");
    w.finish().unwrap();
    ArchiveWriter::open(hourly(&dir)).unwrap().finish().unwrap();

    let foreign = fresh("foreign");
    std::fs::create_dir_all(&foreign).unwrap();
    std::fs::write(foreign.join("thesis.txt"), "mine").unwrap();
    let refused = ArchiveWriter::open(hourly(&foreign)).err().unwrap();
    assert!(refused.to_string().contains("not a recording"), "{refused}");
    assert_eq!(tree(&foreign), ["thesis.txt"]);
}

#[test]
fn nothing_is_removed_unless_retention_is_asked_for() {
    let dir = fresh("keep");
    write(&dir, (0..24 * 8).map(|h| book("BTC", T0 + h * H)));
    assert_eq!(data_files(&dir).len(), 24 * 8);
    assert_eq!(archive::summarize(&dir).unwrap().streams[0].files, 24 * 8);
}

/// A recording of `hours` hourly BTC files plus things the recorder did not write.
fn with_bystanders(name: &str, hours: u64) -> (PathBuf, Vec<String>, PathBuf) {
    let dir = fresh(name);
    write(&dir, (0..hours).map(|h| book("BTC", T0 + h * H)));
    let outside = fresh(&format!("{name}-outside"));
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("precious.gz"), "outside the recording").unwrap();
    std::fs::create_dir_all(dir.join("info")).unwrap();
    let bystanders = [
        "notes.txt",
        "info/meta.response.json",
        "coins/BTC/notes.txt",
        // Named like a recording file, older than everything, but not the recorder's.
        "coins/BTC/20200101T000000Z.events.jsonl.gz",
        "coins/BTC/20261217T140000Z.events.jsonl.gz.bak",
        // A run directory of 0.1.0 kept inside.
        "000000499310.events.jsonl.gz",
    ];
    for file in bystanders {
        std::fs::write(dir.join(file), "not written by the recorder").unwrap();
    }
    (dir, bystanders.map(String::from).to_vec(), outside)
}

#[test]
fn retention_by_age_removes_only_old_files_the_recorder_wrote() {
    let (dir, bystanders, outside) = with_bystanders("age", 72);
    // The oldest indexed file now points outside the recording.
    let oldest = dir.join("coins/BTC/20261217T140000Z.events.jsonl.gz");
    std::fs::remove_file(&oldest).unwrap();
    std::os::unix::fs::symlink(outside.join("precious.gz"), &oldest).unwrap();

    let mut w = ArchiveWriter::open(ArchiveConfig {
        retention: Retention {
            max_age_ms: Some(24 * H),
            max_bytes: None,
        },
        ..hourly(&dir)
    })
    .unwrap();
    // Opening applies it against the newest recorded event: hours 0..=46 are older than a day
    // before hour 71. The first of them is the symlink, which is left alone.
    assert_eq!(w.removed().len(), 46);
    let cache = MarketCache::new();
    w.push(book("BTC", T0 + 72 * H), &cache).unwrap();
    assert_eq!(w.removed().len(), 47);
    w.finish().unwrap();

    let left = data_files(&dir);
    for file in &bystanders {
        assert_eq!(
            std::fs::read_to_string(dir.join(file)).unwrap(),
            "not written by the recorder",
            "{file}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(outside.join("precious.gz")).unwrap(),
        "outside the recording"
    );
    assert!(oldest.is_symlink());
    // Hours 48..=72 are within a day of the newest event (25 files), plus the symlink and the
    // two bystanders with a recording's extension.
    assert_eq!(left.len(), 25 + 3, "{left:?}");
    assert!(left.contains(&"coins/BTC/20261219T140000Z.events.jsonl.gz".to_string()));
    assert!(!left.contains(&"coins/BTC/20261219T130000Z.events.jsonl.gz".to_string()));

    // The index forgets what was removed, and the rest still replays, from the first kept hour.
    let summary = archive::summarize(&dir).unwrap();
    let btc = summary.streams.iter().find(|s| s.name == "BTC").unwrap();
    assert_eq!(btc.first_ms, T0 + 48 * H);
    assert_eq!(btc.last_ms, T0 + 72 * H);
    let books: Vec<MarketEvent> = read(&dir, Some(T0 + 48 * H), None)
        .into_iter()
        .filter(|e| matches!(e, MarketEvent::Book { .. }))
        .collect();
    assert_eq!(books.len(), 25);
    assert_eq!(books.first(), Some(&book("BTC", T0 + 48 * H)));
    assert_eq!(books.last(), Some(&book("BTC", T0 + 72 * H)));
}

#[test]
fn retention_by_size_removes_the_oldest_files_until_the_recording_fits() {
    let (dir, bystanders, _outside) = with_bystanders("size", 10);
    let one = std::fs::metadata(dir.join("coins/BTC/20261217T140000Z.events.jsonl.gz"))
        .unwrap()
        .len();
    let mut w = ArchiveWriter::open(ArchiveConfig {
        retention: Retention {
            max_age_ms: None,
            max_bytes: Some(one * 4 + one / 2),
        },
        ..hourly(&dir)
    })
    .unwrap();
    assert_eq!(w.removed().len(), 6, "ten files cut to the four that fit");
    assert_eq!(w.removed()[0], "coins/BTC/20261217T140000Z.events.jsonl.gz");
    // The file being written counts towards the cap and is never removed itself.
    let cache = MarketCache::new();
    w.push(book("BTC", T0 + 10 * H), &cache).unwrap();
    w.push(book("BTC", T0 + 11 * H), &cache).unwrap();
    w.finish().unwrap();
    let kept: Vec<String> = data_files(&dir)
        .into_iter()
        .filter(|f| !bystanders.contains(f))
        .collect();
    assert!(kept.len() <= 5 && kept.len() >= 4, "{kept:?}");
    assert_eq!(
        kept.last().unwrap(),
        "coins/BTC/20261218T010000Z.events.jsonl.gz"
    );
    for file in &bystanders {
        assert!(dir.join(file).exists(), "{file}");
    }
    let removed = std::fs::read_to_string(dir.join("index.jsonl"))
        .unwrap()
        .lines()
        .filter(|l| l.contains("\"removed\"") && l.contains("\"size\""))
        .count();
    assert!(removed >= 7, "{removed}");
}

#[test]
fn a_run_directory_written_by_0_1_0_still_replays_and_is_never_written_to() {
    let dir = fresh("legacy");
    std::fs::create_dir_all(&dir).unwrap();
    let hour = T0 / H;
    for h in 0..3 {
        let path = dir.join(format!("{:012}.events.jsonl.gz", hour + h));
        let mut gz = flate2::write::GzEncoder::new(
            std::fs::File::create(path).unwrap(),
            flate2::Compression::fast(),
        );
        for offset in [0, 100] {
            let row = serde_json::json!({"event": book("BTC", T0 + h * H + offset)});
            writeln!(gz, "{row}").unwrap();
        }
        gz.finish().unwrap();
    }
    let before = tree(&dir);
    let events = read(&dir, Some(T0 + H), Some(T0 + H + 101));
    assert_eq!(events, [book("BTC", T0 + H), book("BTC", T0 + H + 100)]);
    assert_eq!(
        read(&dir, None, None).len(),
        6 + 2,
        "six books, two quiet hours"
    );
    let summary = archive::summarize(&dir).unwrap();
    assert_eq!(summary.streams[0].name, "BTC (0.1.0 run)");
    assert_eq!(summary.streams[0].events, 6);
    assert!(ArchiveWriter::open(hourly(&dir)).is_err());
    assert_eq!(tree(&dir), before);
}

#[test]
fn a_single_file_of_websocket_frames_replays_as_before_and_takes_no_range() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/ws/BTC.all.jsonl");
    let mut whole = SteppedReplay::open(&file).unwrap();
    let mut direct = sb_feed::Replay::open(&file, sb_feed::CoreConfig::default()).unwrap();
    let mut count = 0;
    while let Some(event) = whole.release().unwrap() {
        assert_eq!(Some(event), direct.next().transpose().unwrap());
        count += 1;
    }
    assert!(direct.next().is_none());
    assert!(count > 1000, "{count}");
    let ranged = SteppedReplay::window(&file, Some(T0), None).err().unwrap();
    assert!(ranged.to_string().contains("shadowbook record"), "{ranged}");
}
