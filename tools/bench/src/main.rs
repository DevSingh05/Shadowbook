//! How many concurrent bots can one Shadowbook server handle?
//!
//! For each bot count N this starts a fresh `shadowbook serve` on a bundled recording (offline,
//! recorded pace, no modelled latency, no IP rate limit since every bot shares 127.0.0.1) and
//! runs N bots against it. Each bot has its own key and, once per cycle, places a resting BTC
//! order, modifies it, cancels it by cloid and polls `openOrders`, while holding one websocket
//! subscribed to its `orderUpdates` and to the BTC `bbo`. After a warm-up the run measures:
//!
//! - `/exchange` and `/info` round trips (p50, p99, max);
//! - order push lag: from sending an order to its `open` update arriving on the websocket;
//! - book push lag: a `bbo` frame's arrival minus the time the recording received it (which,
//!   at recorded pace, is when the replay hands it to the server, plus a constant), less the
//!   smallest such difference in the run (replay pacing alone spreads this, at any N);
//! - bbo fan-out: how much later each bot gets a `bbo` frame than the first bot that got it;
//! - CPU (share of one core, from the process's CPU time) and peak RSS of the server, and the
//!   CPU of this load generator (it shares the machine, so it says when the client saturated).
//!
//! Run from the repository root after `cargo build --release -p shadowbook -p shadowbook-bench`:
//!
//! ```text
//! ulimit -n 20000  # two sockets per bot, on each side
//! target/release/shadowbook-bench --bots 1,10,100,500
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

#[derive(Parser)]
#[command(about = "N simulated bots against one local Shadowbook server")]
struct Args {
    /// The `shadowbook` binary to benchmark.
    #[arg(long, default_value = "target/release/shadowbook")]
    server: PathBuf,
    /// Recording the server replays.
    #[arg(long, default_value = "fixtures/ws/BTC.all.jsonl")]
    recording: PathBuf,
    /// Bot counts to run, one fresh server each.
    #[arg(long, value_delimiter = ',', default_value = "1,10,100,500")]
    bots: Vec<usize>,
    /// Seconds measured per bot count (the recording lasts about 190 s).
    #[arg(long, default_value_t = 20)]
    secs: u64,
    /// Seconds of load before measuring.
    #[arg(long, default_value_t = 3)]
    warmup_secs: u64,
    /// Each bot starts one cycle (order, modify, cancel, info) this often.
    #[arg(long, default_value_t = 1000)]
    cycle_ms: u64,
    /// Seconds over which the bots connect [default: one cycle].
    #[arg(long)]
    ramp_secs: Option<f64>,
    /// Port the server listens on [default: a free one].
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Extra arguments for `shadowbook serve`, e.g. `--extra=--single-connection`.
    #[arg(long, allow_hyphen_values = true)]
    extra: Vec<String>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn now_ms_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// Exchange time of every `bbo` frame in the recording -> the local time it was recorded at,
/// which is when a recorded-pace replay hands it to the server (plus a constant).
fn bbo_schedule(recording: &std::path::Path) -> Result<HashMap<i64, f64>, String> {
    let text = std::fs::read_to_string(recording)
        .map_err(|e| format!("reading {}: {e}", recording.display()))?;
    let mut out = HashMap::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["msg"]["channel"] == "bbo"
            && let (Some(time), Some(recv)) =
                (v["msg"]["data"]["time"].as_i64(), v["recv_ms"].as_f64())
        {
            out.insert(time, recv);
        }
    }
    Ok(out)
}

/// Samples of one run, filled by every bot while `measuring` is set.
#[derive(Default)]
struct Samples {
    exchange_ms: Vec<f64>,
    info_ms: Vec<f64>,
    order_push_ms: Vec<f64>,
    /// Arrival minus the recording's receive time, for `bbo` frames found in the recording.
    book_offset_ms: Vec<f64>,
    /// (exchange time, arrival) of every `bbo` frame, for the spread across bots.
    book_arrivals: Vec<(i64, f64)>,
    errors: Vec<String>,
}

struct Run {
    schedule: Arc<HashMap<i64, f64>>,
    measuring: AtomicBool,
    stop: AtomicBool,
    cycles: AtomicU64,
    error_count: AtomicU64,
    samples: Mutex<Samples>,
}

impl Run {
    fn record(&self, f: impl FnOnce(&mut Samples)) {
        if self.measuring.load(Ordering::Relaxed) {
            f(&mut self.samples.lock().unwrap_or_else(|e| e.into_inner()));
        }
    }

    fn error(&self, what: String) {
        if self.measuring.load(Ordering::Relaxed) {
            self.error_count.fetch_add(1, Ordering::Relaxed);
            let mut s = self.samples.lock().unwrap_or_else(|e| e.into_inner());
            if s.errors.len() < 5 {
                s.errors.push(what);
            }
        }
    }
}

struct Bot {
    key: [u8; 32],
    address: String,
    last_nonce: u64,
}

impl Bot {
    fn new(index: usize) -> Bot {
        let mut key = [0x01u8; 32];
        key[0] = 0x22;
        key[24..32].copy_from_slice(&(index as u64).to_be_bytes());
        let address = sb_signing::address_from_private_key(&key)
            .expect("a valid key")
            .to_string();
        Bot {
            key,
            address,
            last_nonce: 0,
        }
    }

    /// The `/exchange` body for an L1 action, signed as the official SDKs do for testnet.
    fn signed(&mut self, action: Value) -> Value {
        let nonce = (now_ms() as u64).max(self.last_nonce + 1);
        self.last_nonce = nonce;
        let sig = sb_signing::sign_l1_action(
            &self.key,
            &action,
            nonce,
            None,
            None,
            sb_signing::Source::Testnet,
        )
        .expect("signs");
        json!({"action": action, "nonce": nonce, "signature": sig.to_value(),
               "vaultAddress": null, "expiresAfter": null})
    }
}

fn order_wire(px: u64, cloid: &str) -> Value {
    json!({"a": 0, "b": true, "p": px.to_string(), "s": "0.001", "r": false,
           "t": {"limit": {"tif": "Gtc"}}, "c": cloid})
}

async fn post(client: &reqwest::Client, url: &str, body: &Value) -> Result<(Value, f64), String> {
    let started = Instant::now();
    let response = client
        .post(url)
        .json(body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status();
    let value: Value = response.json().await.map_err(|e| e.to_string())?;
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    if !status.is_success() {
        return Err(format!("{status}: {value}"));
    }
    Ok((value, ms))
}

/// The exchange's answer is ok and its first status is not an error.
fn exchange_ok(v: &Value) -> bool {
    v["status"] == "ok"
        && v["response"]["data"]["statuses"]
            .get(0)
            .is_none_or(|s| s.get("error").is_none())
}

async fn run_bot(
    index: usize,
    n: usize,
    port: u16,
    (cycle, ramp): (Duration, Duration),
    run: Arc<Run>,
) {
    let mut bot = Bot::new(index);
    let base = format!("http://127.0.0.1:{port}");
    let (exchange, info) = (format!("{base}/exchange"), format!("{base}/info"));
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(1)
        .build()
        .expect("client");

    // Spread connects evenly over the ramp, and so the cycles over the cycle.
    let offset = ramp.mul_f64(index as f64 / n as f64);
    tokio::time::sleep(offset).await;

    let sent: Arc<Mutex<HashMap<String, Instant>>> = Arc::default();
    let ws = match tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws")).await {
        Ok((ws, _)) => ws,
        Err(e) => {
            run.error_count.fetch_add(1, Ordering::Relaxed);
            eprintln!("bot {index}: websocket connect failed: {e}");
            return;
        }
    };
    let (mut tx, mut rx) = ws.split();
    for sub in [
        json!({"type": "orderUpdates", "user": bot.address}),
        json!({"type": "bbo", "coin": "BTC"}),
    ] {
        let text = json!({"method": "subscribe", "subscription": sub}).to_string();
        if tx.send(Message::text(text)).await.is_err() {
            return;
        }
    }
    let reader = {
        let (run, sent) = (run.clone(), sent.clone());
        tokio::spawn(async move {
            while let Some(Ok(msg)) = rx.next().await {
                let Message::Text(text) = msg else { continue };
                let text = text.as_str();
                let arrived = (Instant::now(), now_ms_f64());
                if text.starts_with(r#"{"channel":"bbo""#) {
                    // The exchange time of the top of book, without parsing the levels.
                    if let Some(time) = text
                        .find(r#""time":"#)
                        .map(|i| &text[i + 7..])
                        .and_then(|t| t.split([',', '}']).next())
                        .and_then(|t| t.parse::<i64>().ok())
                    {
                        let recv = run.schedule.get(&time).copied();
                        run.record(|s| {
                            s.book_arrivals.push((time, arrived.1));
                            if let Some(recv) = recv {
                                s.book_offset_ms.push(arrived.1 - recv);
                            }
                        });
                    }
                } else if text.starts_with(r#"{"channel":"orderUpdates""#) {
                    let Ok(v) = serde_json::from_str::<Value>(text) else {
                        continue;
                    };
                    for u in v["data"].as_array().into_iter().flatten() {
                        if u["status"] != "open" {
                            continue;
                        }
                        let Some(cloid) = u["order"]["cloid"].as_str() else {
                            continue;
                        };
                        let started = sent.lock().unwrap_or_else(|e| e.into_inner()).remove(cloid);
                        if let Some(t) = started {
                            let ms = arrived.0.duration_since(t).as_secs_f64() * 1000.0;
                            run.record(|s| s.order_push_ms.push(ms));
                        }
                    }
                }
            }
        })
    };

    let px = 50_000 + (index as u64 % 90);
    let mut ticker = tokio::time::interval(cycle);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut seq: u64 = 0;
    while !run.stop.load(Ordering::Relaxed) {
        ticker.tick().await;
        seq += 1;
        let cloid = format!("0x{:016x}{:016x}", index as u64 + 1, seq);
        let place = bot
            .signed(json!({"type": "order", "orders": [order_wire(px, &cloid)], "grouping": "na"}));
        sent.lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cloid.clone(), Instant::now());
        let oid = match post(&client, &exchange, &place).await {
            Ok((v, ms)) if exchange_ok(&v) => {
                run.record(|s| s.exchange_ms.push(ms));
                v["response"]["data"]["statuses"][0]["resting"]["oid"].as_u64()
            }
            Ok((v, _)) => {
                run.error(format!("order: {v}"));
                None
            }
            Err(e) => {
                run.error(format!("order: {e}"));
                None
            }
        };
        let Some(oid) = oid else { continue };
        let steps = [
            json!({"type": "modify", "oid": oid, "order": order_wire(px + 10, &cloid)}),
            json!({"type": "cancelByCloid", "cancels": [{"asset": 0, "cloid": cloid}]}),
        ];
        for action in steps {
            let what = action["type"].as_str().unwrap_or("").to_string();
            let body = bot.signed(action);
            match post(&client, &exchange, &body).await {
                Ok((v, ms)) if exchange_ok(&v) => run.record(|s| s.exchange_ms.push(ms)),
                Ok((v, _)) => run.error(format!("{what}: {v}")),
                Err(e) => run.error(format!("{what}: {e}")),
            }
        }
        let query = json!({"type": "openOrders", "user": bot.address});
        match post(&client, &info, &query).await {
            Ok((v, ms)) if v.is_array() => run.record(|s| s.info_ms.push(ms)),
            Ok((v, _)) => run.error(format!("openOrders: {v}")),
            Err(e) => run.error(format!("openOrders: {e}")),
        }
        if run.measuring.load(Ordering::Relaxed) {
            run.cycles.fetch_add(1, Ordering::Relaxed);
        }
    }
    reader.abort();
}

/// CPU time (seconds) and resident memory (KiB) of a process, from `ps`.
fn cpu_and_rss(pid: u32) -> Option<(f64, u64)> {
    let out = Command::new("ps")
        .args(["-o", "time=,rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut parts = text.split_whitespace();
    let (time, rss) = (parts.next()?, parts.next()?.parse().ok()?);
    // [[DD-]HH:]MM:SS.ss
    let (days, clock) = match time.split_once('-') {
        Some((d, rest)) => (d.parse::<f64>().ok()?, rest),
        None => (0.0, time),
    };
    let secs = clock
        .split(':')
        .try_fold(0.0, |acc, p| p.parse::<f64>().ok().map(|v| acc * 60.0 + v))?;
    Some((days * 86_400.0 + secs, rss))
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn summary(mut v: Vec<f64>) -> (f64, f64, f64, usize) {
    v.sort_by(f64::total_cmp);
    let max = v.last().copied().unwrap_or(f64::NAN);
    (percentile(&v, 50.0), percentile(&v, 99.0), max, v.len())
}

struct Server {
    child: Child,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A port nothing listens on now.
fn free_port() -> Result<u16, String> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| e.to_string())
}

async fn start_server(args: &Args, port: u16) -> Result<Server, String> {
    let log = std::env::temp_dir().join(format!("shadowbook-bench-server-{port}.log"));
    let log_file = std::fs::File::create(&log).map_err(|e| e.to_string())?;
    let child = Command::new(&args.server)
        .args(["serve", "--listen", &format!("127.0.0.1:{port}")])
        .arg("--replay")
        .arg(&args.recording)
        .args([
            "--no-persist",
            "--no-rate-limit",
            "--latency-ms",
            "0",
            "--latency-jitter-ms",
            "0",
        ])
        .args(&args.extra)
        .stdout(Stdio::null())
        .stderr(log_file)
        .spawn()
        .map_err(|e| format!("starting {}: {e}", args.server.display()))?;
    let mut server = Server { child };
    let health = format!("http://127.0.0.1:{port}/shadowbook/health");
    let client = reqwest::Client::new();
    for _ in 0..150 {
        // Whoever answers must be our child, not another server on the same port.
        if let Ok(Some(status)) = server.child.try_wait() {
            return Err(format!(
                "the server exited ({status}); its log is {}",
                log.display()
            ));
        }
        if client
            .get(&health)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
            && matches!(server.child.try_wait(), Ok(None))
        {
            return Ok(server);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!(
        "the server did not come up; its log is {}",
        log.display()
    ))
}

struct Row {
    n: usize,
    cycles_per_s: f64,
    requests_per_s: f64,
    exchange: (f64, f64, f64, usize),
    info: (f64, f64, f64, usize),
    order_push: (f64, f64, f64, usize),
    book_lag: (f64, f64, f64, usize),
    fan_out: (f64, f64, f64, usize),
    server_cpu: f64,
    server_rss_mb: f64,
    client_cpu: f64,
    errors: u64,
    first_errors: Vec<String>,
}

async fn run_once(args: &Args, schedule: &Arc<HashMap<i64, f64>>, n: usize) -> Result<Row, String> {
    let port = if args.port == 0 {
        free_port()?
    } else {
        args.port
    };
    let server = start_server(args, port).await?;
    let pid = server.child.id();
    let run = Arc::new(Run {
        schedule: schedule.clone(),
        measuring: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        cycles: AtomicU64::new(0),
        error_count: AtomicU64::new(0),
        samples: Mutex::new(Samples::default()),
    });
    let cycle = Duration::from_millis(args.cycle_ms);
    let ramp = args.ramp_secs.map_or(cycle, Duration::from_secs_f64);
    let bots: Vec<_> = (0..n)
        .map(|i| tokio::spawn(run_bot(i, n, port, (cycle, ramp), run.clone())))
        .collect();
    tokio::time::sleep(ramp + Duration::from_secs(args.warmup_secs)).await;

    let me = std::process::id();
    let (s0, c0, t0) = (cpu_and_rss(pid), cpu_and_rss(me), Instant::now());
    run.measuring.store(true, Ordering::Relaxed);
    let mut peak_rss = 0;
    let end = Instant::now() + Duration::from_secs(args.secs);
    while Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Some((_, rss)) = cpu_and_rss(pid) {
            peak_rss = peak_rss.max(rss);
        }
    }
    run.measuring.store(false, Ordering::Relaxed);
    let (s1, c1, wall) = (
        cpu_and_rss(pid),
        cpu_and_rss(me),
        t0.elapsed().as_secs_f64(),
    );
    run.stop.store(true, Ordering::Relaxed);
    for b in bots {
        let _ = tokio::time::timeout(Duration::from_secs(10), b).await;
    }
    drop(server);

    let share = |a: Option<(f64, u64)>, b: Option<(f64, u64)>| match (a, b) {
        (Some(a), Some(b)) => 100.0 * (b.0 - a.0) / wall,
        _ => f64::NAN,
    };
    let samples = std::mem::take(&mut *run.samples.lock().unwrap_or_else(|e| e.into_inner()));
    let min_offset = samples
        .book_offset_ms
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    let book_lag: Vec<f64> = samples
        .book_offset_ms
        .iter()
        .map(|o| o - min_offset)
        .collect();
    let mut first: HashMap<i64, f64> = HashMap::new();
    for &(time, at) in &samples.book_arrivals {
        let e = first.entry(time).or_insert(at);
        *e = e.min(at);
    }
    let spread: Vec<f64> = samples
        .book_arrivals
        .iter()
        .map(|(time, at)| at - first[time])
        .collect();
    let requests = samples.exchange_ms.len() + samples.info_ms.len();
    Ok(Row {
        n,
        cycles_per_s: run.cycles.load(Ordering::Relaxed) as f64 / wall,
        requests_per_s: requests as f64 / wall,
        exchange: summary(samples.exchange_ms),
        info: summary(samples.info_ms),
        order_push: summary(samples.order_push_ms),
        book_lag: summary(book_lag),
        fan_out: summary(spread),
        server_cpu: share(s0, s1),
        server_rss_mb: peak_rss as f64 / 1024.0,
        client_cpu: share(c0, c1),
        errors: run.error_count.load(Ordering::Relaxed),
        first_errors: samples.errors,
    })
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let schedule = match bbo_schedule(&args.recording) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    println!(
        "| bots | cycles/s | req/s | /exchange p50 / p99 / max ms | /info p50 / p99 / max ms | order push p50 / p99 ms | bbo vs replay p50 / p99 ms | bbo fan-out p50 / p99 / max ms | server CPU % | server RSS MB | client CPU % | errors |"
    );
    println!("|---:|---:|---:|---|---|---|---|---|---:|---:|---:|---:|");
    let mut failed = false;
    for &n in &args.bots {
        match run_once(&args, &schedule, n).await {
            Ok(r) => {
                let f = |(p50, p99, max, _): (f64, f64, f64, usize)| {
                    format!("{p50:.1} / {p99:.1} / {max:.0}")
                };
                let g = |(p50, p99, _, _): (f64, f64, f64, usize)| format!("{p50:.1} / {p99:.1}");
                println!(
                    "| {} | {:.0} | {:.0} | {} | {} | {} | {} | {} | {:.0} | {:.0} | {:.0} | {} |",
                    r.n,
                    r.cycles_per_s,
                    r.requests_per_s,
                    f(r.exchange),
                    f(r.info),
                    g(r.order_push),
                    g(r.book_lag),
                    f(r.fan_out),
                    r.server_cpu,
                    r.server_rss_mb,
                    r.client_cpu,
                    r.errors
                );
                for e in &r.first_errors {
                    eprintln!("  n={}: {}", r.n, &e[..e.len().min(300)]);
                }
                failed |= r.errors > 0;
            }
            Err(e) => {
                eprintln!("n={n}: {e}");
                failed = true;
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
}
