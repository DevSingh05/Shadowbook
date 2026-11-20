//! Every frame in the websocket recordings must parse as a [`ServerMessage`] and re-serialize to
//! the exact bytes the server sent.

mod support;

use std::collections::BTreeMap;

use sb_types::compress;
use sb_types::ws::{L2Data, L2Diff, ServerMessage};
use support::{fixtures, read};

/// The verbatim frame text of one recording line: `{"recv_ms":…,"msg":<frame>}`.
fn frame_text(line: &str) -> &str {
    let start = line.find("\"msg\":").expect("line has msg") + "\"msg\":".len();
    &line[start..line.len() - 1]
}

fn kind(msg: &ServerMessage) -> &'static str {
    match msg {
        ServerMessage::SubscriptionResponse(_) => "subscriptionResponse",
        ServerMessage::L2Book(b) if b.fast => "l2Book fast",
        ServerMessage::L2Book(_) => "l2Book",
        ServerMessage::L2(L2Data::Snapshot(_)) => "l2 snapshot",
        ServerMessage::L2(L2Data::Update(_)) => "l2 diff (u)",
        ServerMessage::L2(L2Data::Compressed(_)) => "l2 diff (c)",
        ServerMessage::Trades(_) => "trades",
        ServerMessage::Bbo(_) => "bbo",
        ServerMessage::Pong => "pong",
        _ => "other",
    }
}

#[test]
fn every_recorded_frame_round_trips_byte_for_byte() {
    let mut files: Vec<_> = std::fs::read_dir(fixtures("ws"))
        .expect("fixtures/ws")
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    assert_eq!(files.len(), 9, "expected the nine recordings");

    let mut total = 0usize;
    let mut failures = Vec::new();
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut diffs_decoded = 0usize;

    for path in &files {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_owned();
        for (i, line) in read(path).lines().enumerate() {
            total += 1;
            let raw = frame_text(line);
            let msg: ServerMessage = match serde_json::from_str(raw) {
                Ok(m) => m,
                Err(e) => {
                    failures.push(format!("{name}:{}: parse: {e}", i + 1));
                    continue;
                }
            };
            *counts.entry(kind(&msg)).or_default() += 1;
            let out = serde_json::to_string(&msg).expect("serialize frame");
            if out != raw {
                failures.push(format!("{name}:{}: re-serialized text differs", i + 1));
                continue;
            }
            // A compressed diff must inflate to JSON that is itself an exact `L2Diff`.
            if let ServerMessage::L2(L2Data::Compressed(c)) = &msg {
                let inner = compress::decode_bytes(c).and_then(|bytes| {
                    let diff: L2Diff = serde_json::from_slice(&bytes)?;
                    Ok((bytes, diff))
                });
                match inner {
                    Ok((bytes, diff)) => {
                        let again = serde_json::to_vec(&diff).expect("serialize diff");
                        if again != bytes {
                            failures.push(format!("{name}:{}: inflated diff differs", i + 1));
                        } else {
                            diffs_decoded += 1;
                        }
                    }
                    Err(e) => failures.push(format!("{name}:{}: inflate: {e}", i + 1)),
                }
            }
        }
    }

    println!(
        "ws conformance: {}/{total} frames round-trip; by kind: {counts:?}",
        total - failures.len()
    );
    println!("ws conformance: {diffs_decoded} compressed l2 diffs inflated and round-tripped");
    assert_eq!(total, 12_504, "frame count of the recordings changed");
    assert!(
        !counts.contains_key("other"),
        "unexpected channel in recordings"
    );
    for k in [
        "subscriptionResponse",
        "l2Book",
        "l2Book fast",
        "l2 snapshot",
        "l2 diff (u)",
        "l2 diff (c)",
        "trades",
        "bbo",
        "pong",
    ] {
        assert!(
            counts.get(k).copied().unwrap_or(0) > 0,
            "no {k} frame in recordings"
        );
    }
    assert_eq!(diffs_decoded, counts["l2 diff (c)"]);
    let shown: Vec<_> = failures.iter().take(20).cloned().collect();
    assert!(
        failures.is_empty(),
        "{} frames failed, first:\n{}",
        failures.len(),
        shown.join("\n")
    );
}

#[test]
fn compressed_payload_encoding_round_trips() {
    let diff: L2Diff = serde_json::from_str(
        r#"{"c":"ENA","t":1795215808889,"l":[[{"p":"0.099561","s":"9913.0"}],[{"p":"0.099614","s":"51234.0"},{"p":"0.099657","s":"2031.0"}]],"r":[[],[1,19]]}"#,
    )
    .expect("spec example diff");
    let packed = compress::encode(&diff).expect("encode");
    let back: L2Diff = compress::decode(&packed).expect("decode");
    assert_eq!(back, diff);
    assert!(compress::decode::<L2Diff>("not base64!").is_err());
    assert!(compress::decode::<L2Diff>("AAAA").is_err());
}
