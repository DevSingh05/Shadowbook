//! The Flight Recorder wired into the server: record a replay-mode session driven over HTTP and
//! the websocket, replay it to the identical state, and check the annotations.

mod common;

use std::path::PathBuf;

use common::*;
use sb_recorder::{AnnotationKind, Session};
use sb_signing::Source;
use serde_json::{Value, json};

fn scratch(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("sb-server-recorder")
        .join(format!("{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn oid_of(status: &Value) -> u64 {
    status["resting"]["oid"]
        .as_u64()
        .or_else(|| status["filled"]["oid"].as_u64())
        .unwrap_or_else(|| panic!("no oid in {status}"))
}

#[tokio::test]
async fn a_server_session_records_replays_identically_and_keeps_annotations() {
    let dir = scratch("session");
    let mut cfg = config();
    cfg.record_dir = Some(dir.clone());
    // Several checkpoints even in a short run.
    cfg.record_checkpoint_secs = 1;
    let t = start_with(cfg).await;
    let w = Wallet::new(0x51, Source::Testnet);

    // A decision before any order: linked to the next order the address places.
    let (status, first) = t
        .post(
            "/shadowbook/annotate",
            &json!({"user": w.address, "kind": "decision", "text": "buy the dip",
                    "data": {"confidence": 0.8}, "tags": ["llm"], "decisionId": "d-1"}),
        )
        .await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["kind"], "decision");
    assert_eq!(first["decision_id"], "d-1");
    // Answered only once the note is out of the recorder's buffer: it is in the file already.
    let session = t
        .server
        .state()
        .rt
        .recording()
        .expect("recording")
        .dir
        .clone();
    let on_disk = std::fs::read_to_string(session.join(sb_recorder::segment_name(0))).unwrap();
    let id = first["id"].as_str().expect("id");
    assert!(
        on_disk.contains(&format!(r#""id":"{id}""#)),
        "the acknowledged note is on disk"
    );
    let taker = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.002", "Ioc")])))
        .await;
    let taker_oid = oid_of(&statuses(&taker)[0]);

    // A prompt that names a cloid, sent over the websocket: linked to the order carrying it.
    let cloid = "0x000000000000000000000000000000ab";
    let mut ws = t.ws().await;
    ws.send(
        json!({"method": "post", "id": 7, "request": {"type": "annotate", "payload":
        {"user": w.address, "kind": "prompt", "text": "should I bid 50000?", "cloid": cloid}}}),
    )
    .await;
    let reply = ws.next_on("post").await;
    assert_eq!(reply["data"]["id"], 7);
    assert_eq!(reply["data"]["response"]["type"], "annotate", "{reply}");
    let prompt_id = reply["data"]["response"]["payload"]["id"].clone();
    // Another order first: the cloid note must not take it.
    t.exchange(&w.l1(order_action(vec![limit(0, true, "50001", "0.001", "Gtc")])))
        .await;
    let mut order = limit(0, true, "50000", "0.001", "Gtc");
    order["c"] = json!(cloid);
    let resting = t.exchange(&w.l1(order_action(vec![order]))).await;
    let resting_oid = oid_of(&statuses(&resting)[0]);
    t.exchange(&w.l1(json!({"type": "cancel", "cancels": [{"a": 0, "o": resting_oid}]})))
        .await;
    let (status, _) = t
        .post(
            "/shadowbook/mark",
            &json!({"coin": "BTC", "markPx": "59000"}),
        )
        .await;
    assert_eq!(status, 200);

    // Bad annotations are refused with a reason.
    let (status, err) = t
        .post(
            "/shadowbook/annotate",
            &json!({"user": w.address, "kind": "rant"}),
        )
        .await;
    assert_eq!(status, 400);
    assert!(err["error"].as_str().unwrap().contains("kind"));
    // ... and so is a note that says nothing.
    for body in [
        json!({"user": w.address, "kind": "note"}),
        json!({"user": w.address, "kind": "note", "text": "  "}),
    ] {
        let (status, err) = t.post("/shadowbook/annotate", &body).await;
        assert_eq!(status, 400, "{err}");
        assert!(
            err["error"].as_str().unwrap().contains("says nothing"),
            "{err}"
        );
    }

    let listing = t.get("/shadowbook/recordings").await;
    let current = listing["current"].as_str().unwrap().to_string();
    assert_eq!(listing["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listing["sessions"][0]["recording"], true);
    assert_eq!(listing["sessions"][0]["closed"], false);
    // Absolute, so `scope --live` from another directory finds it.
    let listed_dir = PathBuf::from(listing["dir"].as_str().unwrap());
    assert!(listed_dir.is_absolute(), "{listing}");
    assert_eq!(listed_dir, std::fs::canonicalize(&dir).unwrap());

    let state = t.server.state().clone();
    let user = w.address.to_lowercase();
    let live_state = state
        .rt
        .view(move |e| e.clearinghouse_state(&user))
        .await
        .unwrap();
    drop(ws);
    t.server.shutdown().await.unwrap();

    let session = Session::open(dir.join(&current)).unwrap();
    assert!(session.is_closed());
    let report = session.replay().unwrap();
    assert!(report.ok(), "{report:?}");
    assert!(report.final_state_matched);
    assert!(report.steps > 10);

    // The state at the end is what the server had.
    let end = session.state_at(u64::MAX).unwrap();
    let account = end.account(&w.address).expect("account recorded");
    assert_eq!(account.equity, live_state.margin_summary.account_value);
    assert_eq!(account.positions.len(), 1);
    assert!(account.open_orders.len() == 1, "the 50001 bid still rests");
    assert!(!end.recent_fills(&w.address, 10).is_empty());
    assert!(end.book("BTC").is_some());

    let notes = session.annotations();
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0].kind, AnnotationKind::Decision);
    assert_eq!(notes[0].data, json!({"confidence": 0.8}));
    assert_eq!(notes[0].linked_oids, vec![taker_oid]);
    assert_eq!(json!(notes[1].id), prompt_id);
    assert_eq!(notes[1].linked_oids, vec![resting_oid]);

    let listed = sb_recorder::list_sessions(&dir).unwrap();
    assert!(listed[0].meta.as_ref().is_some_and(|m| m.closed));
}

#[tokio::test]
async fn annotating_without_a_recording_is_a_conflict() {
    let t = start().await;
    let w = Wallet::new(0x52, Source::Testnet);
    let (status, body) = t
        .post(
            "/shadowbook/annotate",
            &json!({"user": w.address, "kind": "note", "text": "flat into the close"}),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("recording is off"));
    let listing = t.get("/shadowbook/recordings").await;
    assert_eq!(listing["current"], Value::Null);
}

#[tokio::test]
async fn a_port_clash_fails_before_a_session_or_data_dir_is_created() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = scratch("clash");
    let mut cfg = config();
    cfg.listen = taken.local_addr().unwrap();
    cfg.data_dir = Some(dir.join("data"));
    cfg.record_dir = Some(dir.join("recordings"));
    let err = match sb_server::Server::start(cfg).await {
        Ok(_) => panic!("started on a port that is in use"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("binding"), "{err}");
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

#[tokio::test]
async fn shutting_down_during_the_metadata_wait_closes_the_session() {
    let dir = scratch("early-stop");
    let mut cfg = config();
    cfg.record_dir = Some(dir.clone());
    // Launched but not waited on, as the CLI does when Ctrl-C arrives during the wait.
    let server = sb_server::Server::launch(cfg).await.expect("launches");
    server.shutdown().await.expect("shuts down");
    let sessions = sb_recorder::list_sessions(&dir).unwrap();
    assert_eq!(sessions.len(), 1);
    assert!(
        sessions[0].meta.as_ref().is_some_and(|m| m.closed),
        "closed cleanly, not left open or interrupted"
    );
}
