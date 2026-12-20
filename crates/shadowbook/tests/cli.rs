//! What a new user sees when a first command goes wrong: each message has to say what to do
//! next. Runs the real binary; nothing here uses the network.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};

fn shadowbook() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_shadowbook"));
    cmd.env_remove("SHADOWBOOK_ADMIN_TOKEN")
        .env_remove("SHADOWBOOK_MCP_TOKEN");
    cmd
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sb-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn help_never_prints_a_token_from_the_environment() {
    for sub in ["mcp", "serve", "scope"] {
        let out = shadowbook()
            .args([sub, "--help"])
            .env("SHADOWBOOK_ADMIN_TOKEN", "hunter2-admin")
            .env("SHADOWBOOK_MCP_TOKEN", "hunter2-mcp")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{sub} --help failed");
        assert!(text.contains("SHADOWBOOK_ADMIN_TOKEN"), "{sub}: {text}");
        assert!(!text.contains("hunter2"), "{sub} --help shows a token");
    }
}

#[test]
fn a_missing_recording_says_where_recordings_come_from() {
    let dir = temp_dir("missing");
    let out = shadowbook()
        .current_dir(&dir)
        .args(["serve", "--replay", "fixtures/ws/BTC.all.jsonl"])
        .output()
        .unwrap();
    let err = stderr(&out);
    assert!(!out.status.success());
    assert!(
        err.contains("the recording fixtures/ws/BTC.all.jsonl does not exist"),
        "{err}"
    );
    assert!(err.contains("shadowbook.recording()"), "{err}");
    assert!(err.contains("shadowbook record BTC"), "{err}");
    assert!(!err.contains("info fixtures"), "{err}");
}

#[test]
fn a_directory_that_is_no_recording_is_named_as_such() {
    let dir = temp_dir("emptydir");
    let out = shadowbook()
        .args(["serve", "--replay"])
        .arg(&dir)
        .output()
        .unwrap();
    let err = stderr(&out);
    assert!(!out.status.success());
    assert!(
        err.contains("is not a recording made by `shadowbook record`"),
        "{err}"
    );
}

#[test]
fn a_lone_recording_file_asks_for_replay_info() {
    let dir = temp_dir("lonefile");
    let file = dir.join("ws").join("mine.jsonl");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "{}\n").unwrap();
    let out = shadowbook()
        .args(["serve", "--replay"])
        .arg(&file)
        .output()
        .unwrap();
    let err = stderr(&out);
    assert!(!out.status.success());
    assert!(err.contains("--replay-info DIR"), "{err}");

    let out = shadowbook()
        .args(["serve", "--replay"])
        .arg(&file)
        .arg("--replay-info")
        .arg(dir.join("nope"))
        .output()
        .unwrap();
    let err = stderr(&out);
    assert!(
        err.contains("--replay-info") && err.contains("is not a directory"),
        "{err}"
    );
}

#[test]
fn mcp_http_on_a_taken_port_suggests_another() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap();
    let dir = temp_dir("mcp-port");
    let out = shadowbook()
        .args(["mcp", "--http", &addr.to_string(), "--key-file"])
        .arg(dir.join("key"))
        .output()
        .unwrap();
    let err = stderr(&out);
    assert!(!out.status.success());
    assert!(err.contains(&format!("{addr} is already in use")), "{err}");
    assert!(err.contains("shadowbook mcp --http 127.0.0.1:"), "{err}");
}

#[test]
fn serve_on_a_taken_port_suggests_another() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap();
    let out = shadowbook()
        .args(["serve", "--no-persist", "--listen", &addr.to_string()])
        .output()
        .unwrap();
    let err = stderr(&out);
    assert!(!out.status.success());
    assert!(err.contains("is already in use"), "{err}");
    assert!(err.contains("shadowbook serve --listen"), "{err}");
}

#[test]
fn explain_order_reconciles_every_piece_and_is_deterministic() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sessions/demo");
    let run = |oid: &str| {
        shadowbook()
            .arg("explain")
            .arg(&dir)
            .args(["--oid", oid, "--json"])
            .output()
            .unwrap()
    };
    let out = run("3");
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(out.stdout, run("3").stdout);
    let order: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(order["status"], "filled");
    assert_eq!(order["filledSize"], "0.1");
    assert_eq!(order["fees"]["USDC"], "0.888925");
    let rows = order["events"].as_array().unwrap();
    assert!(
        rows.windows(2)
            .all(|p| p[0]["step"].as_u64() <= p[1]["step"].as_u64())
    );
    assert!(rows.iter().any(|r| r["kind"] == "submit"));
    assert!(
        rows.iter()
            .any(|r| r["kind"] == "queue" && r["ahead"].is_string())
    );
    let fills: Vec<_> = rows.iter().filter(|r| r["kind"] == "fill").collect();
    assert_eq!(fills.len(), 10);
    assert_eq!(fills[0]["step"], 824);
    assert_eq!(fills[0]["source"], "Trade");
    let annotated: serde_json::Value = serde_json::from_slice(&run("1").stdout).unwrap();
    assert_eq!(annotated["notes"].as_array().unwrap().len(), 4);
    let missing = run("999999");
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("999999"));
}
