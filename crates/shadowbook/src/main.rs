//! The `shadowbook` command line.

mod mcp_clients;
mod record;

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use rust_decimal::Decimal;
use sb_server::{DefaultSource, LatencyProfile, ReplayConfig, ReplayPace, Server, ServerConfig};

/// Shadowbook: a paper-trading exchange that answers like Hyperliquid's API.
///
/// Point a bot's base URL at Shadowbook and it trades fake money against the live mainnet
/// order book. Market data is mirrored from Hyperliquid; accounts, orders and fills are
/// simulated locally. Nothing is ever sent to Hyperliquid on your behalf.
#[derive(Parser)]
#[command(name = "shadowbook", version, propagate_version = true)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Record public markets for hours or days: one gzip file per coin per hour.
    ///
    /// Reads mainnet's public market data only. Runs until stopped (Ctrl-C or SIGTERM close
    /// the files cleanly), reconnects by itself, and marks every stretch it missed as a gap.
    /// `shadowbook serve --replay DIR --from T --to T` replays any window of the result.
    Record(record::RecordArgs),

    /// Run the server.
    ///
    /// Serves POST /info, POST /exchange and GET /ws like api.hyperliquid.xyz, plus an admin
    /// API under /shadowbook/ (health, accounts, agents, config, event stream).
    ///
    /// Settings come from built-in defaults, then the config file, then flags.
    #[command(after_long_help = EXAMPLES)]
    Serve(Box<ServeArgs>),

    /// Replay a Flight Recorder session and check it is deterministic.
    ///
    /// Re-applies every recorded engine input to the session's starting state and compares
    /// each step's effects, every checkpoint and the final state (byte for byte) with the
    /// recording. Exits with status 1 and reports the first divergence if anything differs.
    #[command(after_long_help = REPLAY_EXAMPLES)]
    Replay(ReplayArgs),

    /// Trace an order through a Flight Recorder session, including queue bounds and fills.
    Explain {
        /// Session directory, session name under --dir, or latest.
        session: Option<String>,
        /// Paper order ID.
        #[arg(long)]
        oid: u64,
        /// Root of the recorded sessions.
        #[arg(long, default_value = "data/recordings")]
        dir: PathBuf,
        /// Include every queue change in machine-readable output.
        #[arg(long)]
        json: bool,
    },

    /// Scrub through a recorded session like race telemetry (terminal UI).
    ///
    /// Equity curve with fills, positions, open orders, fills with their liquidity source,
    /// the mirrored book and the agent's annotations at the cursor, over a timeline of the
    /// session. Press ? inside for the keys.
    #[command(after_long_help = SCOPE_EXAMPLES)]
    Scope(ScopeArgs),

    /// Summarize a recorded session per account: PnL, drawdown, fills, fees, liquidity sources.
    ///
    /// Prints the results without opening the terminal UI, for scripts, CI and comparing runs:
    /// also realized PnL net of fees, round trips (win rate, average and largest win and loss,
    /// profit factor, holding time) and annualized Sharpe and Sortino ratios of hourly equity
    /// returns. With --json, prints them as JSON instead.
    #[command(after_long_help = REPORT_EXAMPLES)]
    Report {
        /// Session: a directory, a session name under --dir, or `latest` (the default).
        session: Option<String>,
        /// Directory that holds sessions by name.
        #[arg(long, value_name = "DIR", default_value = "data/recordings")]
        dir: PathBuf,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },

    /// Let an LLM agent paper-trade: a Model Context Protocol server on stdin and stdout.
    ///
    /// Talks to a running `shadowbook serve` and signs with a throwaway key kept in --key-file
    /// (created on first use). Add it to an MCP client as the command `shadowbook mcp`, or
    /// serve it over Streamable HTTP with --http for clients that connect by URL.
    #[command(after_long_help = MCP_EXAMPLES)]
    Mcp {
        /// Base URL of the running server.
        #[arg(long, value_name = "URL", default_value = "http://127.0.0.1:3001")]
        url: String,
        /// Where the throwaway signing key lives. One key is one paper account.
        #[arg(long, value_name = "FILE", default_value = "~/.shadowbook/mcp-key")]
        key_file: String,
        /// Bearer token for the admin API, if the server has one.
        #[arg(
            long,
            value_name = "TOKEN",
            env = "SHADOWBOOK_ADMIN_TOKEN",
            hide_env_values = true
        )]
        admin_token: Option<String>,
        /// Refuse any order whose size x price is over this many USDC.
        #[arg(long, value_name = "USDC")]
        max_order_notional: Option<Decimal>,
        /// Only these coins may be traded (comma-separated, e.g. BTC,ETH).
        #[arg(long, value_name = "COINS", value_delimiter = ',')]
        coins: Option<Vec<String>>,
        /// Refuse orders that would grow a position past this many USDC.
        #[arg(long, value_name = "USDC")]
        max_position_notional: Option<Decimal>,
        /// Refuse set_leverage above this.
        #[arg(long, value_name = "X")]
        max_leverage: Option<u64>,
        /// Refuse orders that would leave more than this many resting.
        #[arg(long, value_name = "N")]
        max_open_orders: Option<usize>,
        /// Refuse prices more than this many basis points through the mid.
        #[arg(long, value_name = "BPS")]
        price_band_bps: Option<u64>,
        /// Serve MCP over Streamable HTTP at http://ADDR/mcp instead of stdio. Binding anything
        /// but loopback needs --http-clients or --http-token.
        #[arg(long, value_name = "ADDR")]
        http: Option<SocketAddr>,
        /// Bearer token every HTTP request must carry (Authorization: Bearer TOKEN).
        #[arg(
            long,
            value_name = "TOKEN",
            env = "SHADOWBOOK_MCP_TOKEN",
            hide_env_values = true
        )]
        http_token: Option<String>,
        /// Clients with their own tokens over HTTP, written by `shadowbook mcp-clients add`
        /// (TOML, `[clients.<name>]`). Each gets its own paper account. Re-read when it changes.
        #[arg(long, value_name = "FILE")]
        http_clients: Option<String>,
        /// On a bind other than loopback, accept a client name (Shadowbook-Client header or
        /// _meta) that no per-client token backs. Anyone holding --http-token can then act as
        /// any client and trade its account.
        #[arg(long)]
        allow_unauthenticated_client_names: bool,
        /// Named clients kept in memory at once over HTTP; a new one past this is refused until
        /// one has been idle for 30 minutes.
        #[arg(long, value_name = "N", default_value_t = 256)]
        max_clients: usize,
    },

    /// The named clients of `shadowbook mcp --http`: add one with its own token, rotate a token,
    /// list them (account, last seen, account value) or remove one.
    McpClients {
        #[command(subcommand)]
        action: Option<McpClientsAction>,
        /// The endpoint's key file; named clients live in `<key file>.clients`.
        #[arg(
            long,
            value_name = "FILE",
            default_value = "~/.shadowbook/mcp-key",
            global = true
        )]
        key_file: String,
        /// The clients file `shadowbook mcp --http-clients` reads.
        #[arg(
            long,
            value_name = "FILE",
            default_value = "~/.shadowbook/mcp-clients.toml",
            global = true
        )]
        clients_file: String,
        /// Base URL of the running server (for account values).
        #[arg(
            long,
            value_name = "URL",
            default_value = "http://127.0.0.1:3001",
            global = true
        )]
        url: String,
        /// Print JSON.
        #[arg(long, global = true)]
        json: bool,
    },

    /// List the recorded sessions in a directory.
    Sessions {
        /// Recording directory.
        #[arg(long, value_name = "DIR", default_value = "data/recordings")]
        dir: PathBuf,
    },
}

const REPORT_EXAMPLES: &str = "\
Examples:
  shadowbook report                            the newest session under ./data/recordings
  shadowbook report fixtures/sessions/demo     the demo session in this repository
  shadowbook report latest --json | jq '.accounts[0].pnl'";

const REPLAY_EXAMPLES: &str = "\
Examples:
  shadowbook replay 20261121T030800Z           a session under ./data/recordings
  shadowbook replay data/recordings/20261121T030800Z --json
  shadowbook replay latest --dir /tmp/rec";

const SCOPE_EXAMPLES: &str = "\
Examples:
  shadowbook scope                             the newest session under ./data/recordings
  shadowbook scope --live                      the session a local server is recording now
  shadowbook scope fixtures/sessions/demo      the demo session in this repository
  shadowbook scope --live --url http://127.0.0.1:3001

Opens at the end of the session, with every fill on screen; space replays from the start,
shift+arrows jump between fills and notes, ? lists the keys, q quits.";

#[derive(Args)]
struct ScopeArgs {
    /// Session: a directory, a session name under --dir, or `latest` (the default). To follow
    /// the session a running server is recording, pass --live instead.
    session: Option<String>,

    /// Directory that holds sessions by name.
    #[arg(long, value_name = "DIR", default_value = "data/recordings")]
    dir: PathBuf,

    /// Attach to the session a running server is recording (asks its admin API), and follow
    /// it as it grows.
    #[arg(long, action = ArgAction::SetTrue, conflicts_with = "session")]
    live: bool,

    /// The server's base URL, for --live.
    #[arg(long, value_name = "URL", default_value = "http://127.0.0.1:3001")]
    url: String,

    /// Admin token, when the server requires one (also read from SHADOWBOOK_ADMIN_TOKEN).
    #[arg(
        long,
        value_name = "TOKEN",
        env = "SHADOWBOOK_ADMIN_TOKEN",
        hide_env_values = true
    )]
    admin_token: Option<String>,
}

#[derive(Args)]
struct ReplayArgs {
    /// Session: a directory, a session name under --dir, or `latest`.
    session: String,

    /// Directory that holds sessions by name.
    #[arg(long, value_name = "DIR", default_value = "data/recordings")]
    dir: PathBuf,

    /// Print the report as JSON.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

const EXAMPLES: &str = "\
Examples:
  shadowbook serve
      Live mainnet data on 127.0.0.1:3001, the local URL the official SDKs already know
      (Python: constants.LOCAL_API_URL, Rust: BaseUrl::Localhost).

  shadowbook serve --replay fixtures/ws/BTC.all.jsonl --replay-pace fast
      Offline: run against a recording. No network is used.

  shadowbook serve --replay data/markets --from 2026-12-17T14:00:00Z --to 2026-12-17T16:00:00Z
      Offline: two hours of a directory made by `shadowbook record`.

  shadowbook serve --config shadowbook.toml --starting-balance 50000 -v

Config file (TOML), every key optional:
  listen = \"127.0.0.1:3001\"
  starting_balance = \"10000\"
  latency_profile = \"default\"     # colocated | default | home-wifi (see docs/configuration.md)
  latency_ms = 530                 # overrides the profile's base delay
  latency_jitter_ms = 120          # overrides the profile's jitter, 0 to turn it off
  cancel_share = \"0.5\"
  auto_create = true
  fund_on_read = true              # fund an address the first time a user-scoped read names it
  strict_builder = false
  default_source = \"testnet\"      # chain clients sign for: testnet | mainnet (also the
                                   # hyperliquidChain user-signed actions must carry)
  data_dir = \"data\"
  record = true                    # Flight Recorder on whenever a directory is known
  record_dir = \"data/recordings\"  # default: <data_dir>/recordings
  record_segment_mb = 256          # new segment file past this size
  record_checkpoint_secs = 60      # exchange time between checkpoints (seek granularity)
  liquidations = true              # liquidate below maintenance margin on mark updates
  unified_accounts = false         # new accounts start in unified mode (spot = perp USDC)
  liquidation_partial_threshold = \"100000\"   # notional above which 20% goes at a time
  ip_rate_limit = true             # mainnet's 1200 weight/min per IP, 429 + null past it
  address_rate_limit = true        # mainnet's 10000 + 1 per USDC traded actions per address
  sub_account_volume_requirement = false  # createSubAccount needs $100k traded, as on mainnet
  schedule_cancel_volume_requirement = false  # scheduleCancel needs $1M traded, as on mainnet
  vault_create_fee = false         # createVault charges mainnet's 10000 USDC fee
  replay_funding = true            # replays compute hourly funding the recording lacks
  auto_deleverage = false          # bankrupt accounts ADL paper accounts instead of the vault
  admin_token = \"...\"            # admin API from any address with Authorization: Bearer
  [chaos]                          # fault injection, all off by default
  http_error_rate = 0.02           # share of requests answered 429 / 502, unprocessed
  lost_reply_rate = 0.01           # share of /exchange requests processed, answered 502
  ws_drop_secs = 300               # drop each websocket after 0.5x-1.5x of this
  ws_error_frame_rate = 0.05       # share of websocket posts preceded by a stray error frame
  [replay]
  recording = \"fixtures/ws/BTC.all.jsonl\"
  pace = \"recorded\"               # recorded | fast | strategy

Admin API (loopback callers only, unless admin_token is set; then the token is required):
  GET  /shadowbook/health                      POST /shadowbook/accounts {address, balance?}
  GET  /shadowbook/accounts                    POST /shadowbook/accounts/<addr>/fund {amount}
  GET  /shadowbook/config                      POST /shadowbook/accounts/<addr>/reset {balance?}
  GET  /shadowbook/events (NDJSON stream)      POST /shadowbook/agents {master, agent, name?}
  DELETE /shadowbook/agents/<addr>             POST /shadowbook/mark {coin, markPx}
  GET  /shadowbook/recordings                  POST /shadowbook/annotate {user, kind, text, ...}
  GET  /shadowbook/chaos                       POST /shadowbook/chaos {httpErrorRate?, lostReplyRate?, wsDropSecs?, wsErrorFrameRate?}
  GET  /shadowbook/accounts/<addr>/queue       POST /shadowbook/chaos/drop-websockets
  GET  /shadowbook/accounts/<addr>/rules       POST /shadowbook/accounts/<addr>/rules {maxDailyLoss?, maxDrawdown?, profitTarget?}
  GET  /shadowbook/leaderboard?window=&sort=   POST /shadowbook/accounts/<addr>/fees {hypeStaked?, referred?}
                                               POST /shadowbook/oi-cap {coins}
                                               POST /shadowbook/clock/advance {toMs?} (--replay-pace strategy)
                                               (annotate is open to any caller; every route: docs/configuration.md)";

#[derive(Clone, Copy, ValueEnum)]
enum PaceArg {
    /// Paced by recorded time.
    Recorded,
    /// As fast as possible; the book then stays at the end of the recording.
    Fast,
    /// Hold at the first book until a strategy advances the exchange clock.
    Strategy,
}

#[derive(Clone, Copy, ValueEnum)]
enum ProfileArg {
    /// A server next to the API in Tokyo (base 450 ms, jitter 70 ms).
    Colocated,
    /// A wired connection about 80 ms from the API (base 530 ms, jitter 120 ms).
    Default,
    /// Residential wifi far from Tokyo (base 570 ms, jitter 220 ms).
    HomeWifi,
}

#[derive(Clone, Copy, ValueEnum)]
enum SourceArg {
    /// `source: "a"` (ccxt, nktkas).
    Mainnet,
    /// `source: "b"` (official Python, Rust and Go SDKs pointed at a custom URL).
    Testnet,
}

#[derive(Args)]
struct ServeArgs {
    /// TOML config file. Flags override it.
    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Address to listen on [default: 127.0.0.1:3001]. The admin API answers only loopback
    /// callers unless --admin-token is set.
    #[arg(short, long, value_name = "ADDR")]
    listen: Option<SocketAddr>,

    /// Upstream HTTP base URL [default: https://api.hyperliquid.xyz].
    #[arg(long, value_name = "URL")]
    upstream_http: Option<String>,

    /// Upstream websocket URL [default: wss://api.hyperliquid.xyz/ws].
    #[arg(long, value_name = "URL")]
    upstream_ws: Option<String>,

    /// USDC a new paper account starts with [default: 10000].
    #[arg(long, value_name = "USDC")]
    starting_balance: Option<Decimal>,

    /// Latency preset: where the bot would run on mainnet [default: default].
    #[arg(long, value_name = "PROFILE")]
    latency_profile: Option<ProfileArg>,

    /// Modelled order latency in milliseconds, overriding the profile's base [default profile:
    /// 530]. An order lands this long (plus jitter) after the latest exchange time on the feed.
    #[arg(long, value_name = "MS")]
    latency_ms: Option<u64>,

    /// Largest jitter added to the latency, in milliseconds; 0 turns it off [default profile:
    /// 120]. Drawn from the request's hash, so the same request always gets the same delay.
    #[arg(long, value_name = "MS")]
    latency_jitter_ms: Option<u64>,

    /// Share of unexplained queue shrinkage assumed to be ahead of a resting order, 0 to 1
    /// [default: 0.5]. The main accuracy setting of resting fills.
    #[arg(long, value_name = "SHARE")]
    cancel_share: Option<Decimal>,
    /// Stress large taker orders by withholding a fraction of each level (0 to <1).
    #[arg(long)]
    impact_share: Option<Decimal>,

    /// Never liquidate: positions survive any mark price (trigger orders still fire).
    #[arg(long, action = ArgAction::SetTrue)]
    no_liquidations: bool,

    /// New accounts start as unified accounts: one USDC balance for spot and perps, as bots
    /// configured for Hyperliquid's unified mode (nofx's default) expect.
    #[arg(long, action = ArgAction::SetTrue)]
    unified_accounts: bool,

    /// Do not create accounts for unknown signers; create them through the admin API instead.
    #[arg(long, action = ArgAction::SetTrue)]
    no_auto_create: bool,

    /// Do not fund an address the first time a user-scoped /info request or websocket
    /// subscription names it; such an address then reads as an empty account until it signs.
    #[arg(long, action = ArgAction::SetTrue)]
    no_fund_on_read: bool,

    /// Reject orders whose builder fee was not approved, as mainnet does. Off by default
    /// because several clients attach a builder without asking.
    #[arg(long, action = ArgAction::SetTrue)]
    strict_builder: bool,

    /// Chain assumed for an L1 signature from a signer seen for the first time, and the
    /// `hyperliquidChain` user-signed actions must name [default: testnet].
    #[arg(long, value_enum, value_name = "CHAIN")]
    default_source: Option<SourceArg>,

    /// Directory for engine snapshots (written periodically and on shutdown, loaded on start).
    /// [default: ./data when live; none when replaying]
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,

    /// Keep nothing on disk (no snapshots; no recording unless --record is given).
    #[arg(long, action = ArgAction::SetTrue, conflicts_with = "data_dir")]
    no_persist: bool,

    /// Record the run with the Flight Recorder into DIR (one sub-directory per run).
    /// [default: <data dir>/recordings, so live runs record to ./data/recordings; replays
    /// record only when asked]
    #[arg(long, value_name = "DIR")]
    record: Option<PathBuf>,

    /// Do not record the run.
    #[arg(long, action = ArgAction::SetTrue, conflicts_with = "record")]
    no_record: bool,

    /// Run against a recording instead of mainnet: a directory made by `shadowbook record`,
    /// or a single file of websocket frames (fixtures/ws/*.all.jsonl format).
    #[arg(long, value_name = "RECORDING")]
    replay: Option<PathBuf>,
    /// Start of the replayed range of a recording directory, UTC, inclusive:
    /// 2026-12-17T14:00:00Z, 2026-12-17, or epoch milliseconds [default: its first event].
    #[arg(long, value_name = "TIME", requires = "replay", value_parser = sb_feed::archive::parse_time)]
    from: Option<u64>,
    /// End of the replayed range, UTC, exclusive [default: its last event].
    #[arg(long, value_name = "TIME", requires = "replay", value_parser = sb_feed::archive::parse_time)]
    to: Option<u64>,
    /// --from in epoch milliseconds (the 0.1.0 name).
    #[arg(long, requires = "replay", conflicts_with = "from", hide = true)]
    replay_from_ms: Option<u64>,
    /// --to in epoch milliseconds (the 0.1.0 name).
    #[arg(long, requires = "replay", conflicts_with = "to", hide = true)]
    replay_to_ms: Option<u64>,

    /// How a replay is paced [default: recorded].
    #[arg(long, value_enum, value_name = "PACE", requires = "replay")]
    replay_pace: Option<PaceArg>,

    /// Playback rate of a recorded-pace replay [default: 1.0].
    #[arg(long, value_name = "RATE", requires = "replay")]
    replay_speed: Option<f64>,

    /// Directory of captured /info responses that stand in for upstream during a replay
    /// [default: the `info` directory next to the recording's directory].
    #[arg(long, value_name = "DIR", requires = "replay")]
    replay_info: Option<PathBuf>,

    /// Token for the admin API (`Authorization: Bearer <token>`); lets non-loopback callers in.
    /// Also read from SHADOWBOOK_ADMIN_TOKEN.
    #[arg(
        long,
        value_name = "TOKEN",
        env = "SHADOWBOOK_ADMIN_TOKEN",
        hide_env_values = true
    )]
    admin_token: Option<String>,

    /// Do not apply mainnet's REST IP rate limit.
    #[arg(long, action = ArgAction::SetTrue)]
    no_rate_limit: bool,

    /// Do not apply mainnet's address-based action limit (10000 + 1 per USDC traded).
    #[arg(long, action = ArgAction::SetTrue)]
    no_address_rate_limit: bool,

    /// Refuse createSubAccount until the master traded $100,000, as mainnet does.
    #[arg(long, action = ArgAction::SetTrue)]
    sub_account_volume_requirement: bool,

    /// Refuse scheduleCancel until the account traded $1,000,000, as mainnet does.
    #[arg(long, action = ArgAction::SetTrue)]
    schedule_cancel_volume_requirement: bool,

    /// Charge mainnet's 10000 USDC createVault fee.
    #[arg(long, action = ArgAction::SetTrue)]
    vault_create_fee: bool,

    /// In a replay, do not compute hourly funding for hours the recording has no settlement for.
    #[arg(long, action = ArgAction::SetTrue)]
    no_replay_funding: bool,

    /// Close bankrupt accounts against opposite paper positions (ADL) instead of the vault.
    #[arg(long, action = ArgAction::SetTrue)]
    auto_deleverage: bool,

    /// Use one upstream websocket instead of a primary and a warm standby.
    #[arg(long, action = ArgAction::SetTrue)]
    single_connection: bool,

    /// Websocket URL of a Hyperliquid node's order_book_server: take market data from its
    /// l4Book channel and count real queues instead of estimating them.
    #[arg(long, value_name = "URL")]
    order_level_url: Option<String>,

    /// Fault injection: answer this share (0-1) of /info and /exchange requests with 429 or 502,
    /// unprocessed. Tests a bot's retry logic.
    #[arg(long, value_name = "RATE")]
    chaos_http_error_rate: Option<f64>,

    /// Fault injection: process this share (0-1) of /exchange requests but answer them with 502,
    /// so the bot cannot tell whether its order went through.
    #[arg(long, value_name = "RATE")]
    chaos_lost_reply_rate: Option<f64>,

    /// Fault injection: send a stray websocket error frame (no request id) ahead of this share
    /// (0-1) of websocket post answers. Tests clients that fail every pending request on one.
    #[arg(long, value_name = "RATE")]
    chaos_ws_error_frame_rate: Option<f64>,

    /// Fault injection: drop each websocket connection, without a close frame, after a random
    /// 0.5x-1.5x of this many seconds. Tests reconnect and resubscribe logic.
    #[arg(long, value_name = "SECS")]
    chaos_ws_drop_secs: Option<f64>,

    /// More logging: -v info, -vv debug, -vvv trace. The default prints warnings only.
    #[arg(short, long, action = ArgAction::Count)]
    verbose: u8,

    /// Log as JSON lines.
    #[arg(long, action = ArgAction::SetTrue)]
    log_json: bool,
}

fn init_logging(verbose: u8, json: bool) {
    use tracing_subscriber::EnvFilter;
    let level = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    // SHADOWBOOK_LOG takes a full filter, e.g. `sb_feed=debug,sb_server=info`.
    let filter = std::env::var("SHADOWBOOK_LOG")
        .ok()
        .and_then(|f| EnvFilter::try_new(f).ok())
        .unwrap_or_else(|| EnvFilter::new(level));
    // Colour only when stderr is a terminal, so a redirected log has no escape codes.
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr);
    if json {
        builder.json().init();
    } else {
        builder.init();
    }
}

fn build_config(args: &ServeArgs) -> anyhow::Result<ServerConfig> {
    let mut cfg = match &args.config {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            toml::from_str::<ServerConfig>(&text)
                .with_context(|| format!("parsing {}", path.display()))?
        }
        None => ServerConfig::default(),
    };
    if let Some(v) = args.listen {
        cfg.listen = v;
    }
    if let Some(v) = &args.upstream_http {
        cfg.upstream_http.clone_from(v);
    }
    if let Some(v) = &args.upstream_ws {
        cfg.upstream_ws.clone_from(v);
    }
    if let Some(v) = args.starting_balance {
        cfg.starting_balance = v;
    }
    if let Some(v) = args.latency_profile {
        cfg.latency_profile = match v {
            ProfileArg::Colocated => LatencyProfile::Colocated,
            ProfileArg::Default => LatencyProfile::Default,
            ProfileArg::HomeWifi => LatencyProfile::HomeWifi,
        };
    }
    if let Some(v) = args.latency_ms {
        cfg.latency_ms = Some(v);
    }
    if let Some(v) = args.latency_jitter_ms {
        cfg.latency_jitter_ms = Some(v);
    }
    if let Some(v) = args.impact_share {
        cfg.impact_share = v;
    }
    if let Some(v) = args.cancel_share {
        cfg.cancel_share = v;
    }
    if args.unified_accounts {
        cfg.unified_accounts = true;
    }
    if args.no_liquidations {
        cfg.liquidations = false;
    }
    if args.no_auto_create {
        cfg.auto_create = false;
    }
    if args.no_fund_on_read {
        cfg.fund_on_read = false;
    }
    if args.strict_builder {
        cfg.strict_builder = true;
    }
    if let Some(t) = &args.admin_token {
        cfg.admin_token = Some(t.clone());
    }
    if args.no_rate_limit {
        cfg.ip_rate_limit = false;
    }
    if args.no_address_rate_limit {
        cfg.address_rate_limit = false;
    }
    if args.sub_account_volume_requirement {
        cfg.sub_account_volume_requirement = true;
    }
    if args.schedule_cancel_volume_requirement {
        cfg.schedule_cancel_volume_requirement = true;
    }
    if args.vault_create_fee {
        cfg.vault_create_fee = true;
    }
    if args.no_replay_funding {
        cfg.replay_funding = false;
    }
    if args.auto_deleverage {
        cfg.auto_deleverage = true;
    }
    if args.single_connection {
        cfg.feed_standby = false;
    }
    if let Some(url) = args.order_level_url.clone() {
        cfg.feed_order_level_url = Some(url);
    }
    if let Some(v) = args.chaos_http_error_rate {
        cfg.chaos.http_error_rate = v;
    }
    if let Some(v) = args.chaos_lost_reply_rate {
        cfg.chaos.lost_reply_rate = v;
    }
    if let Some(v) = args.chaos_ws_error_frame_rate {
        cfg.chaos.ws_error_frame_rate = v;
    }
    if let Some(v) = args.chaos_ws_drop_secs {
        cfg.chaos.ws_drop_secs = Some(v);
    }
    cfg.chaos = cfg
        .chaos
        .clone()
        .validated()
        .map_err(|e| anyhow::anyhow!("fault injection: {e}"))?;
    if let Some(v) = args.default_source {
        cfg.default_source = match v {
            SourceArg::Mainnet => DefaultSource::Mainnet,
            SourceArg::Testnet => DefaultSource::Testnet,
        };
    }
    if let Some(recording) = &args.replay {
        let base = cfg.replay.take();
        cfg.replay = Some(ReplayConfig {
            recording: recording.clone(),
            pace: base.as_ref().map_or(ReplayPace::Recorded, |r| r.pace),
            speed: base.as_ref().map_or(1.0, |r| r.speed),
            info_fixtures: base.and_then(|r| r.info_fixtures),
        });
    }
    cfg.replay_from_ms = args.from.or(args.replay_from_ms).or(cfg.replay_from_ms);
    cfg.replay_to_ms = args.to.or(args.replay_to_ms).or(cfg.replay_to_ms);
    if let (Some(from), Some(to)) = (cfg.replay_from_ms, cfg.replay_to_ms)
        && to <= from
    {
        anyhow::bail!("--to must be later than --from");
    }
    if let Some(replay) = &mut cfg.replay {
        if let Some(p) = args.replay_pace {
            replay.pace = match p {
                PaceArg::Recorded => ReplayPace::Recorded,
                PaceArg::Fast => ReplayPace::Fast,
                PaceArg::Strategy => ReplayPace::Strategy,
            };
        }
        if let Some(s) = args.replay_speed {
            replay.speed = s;
        }
        if let Some(d) = &args.replay_info {
            replay.info_fixtures = Some(d.clone());
        }
    }
    if let Some(dir) = &args.data_dir {
        cfg.data_dir = Some(dir.clone());
    } else if args.no_persist {
        cfg.data_dir = None;
    } else if cfg.data_dir.is_none() && cfg.replay.is_none() {
        // A replay starts from the recording's time every run, so its state is not kept
        // unless asked for.
        cfg.data_dir = Some(PathBuf::from("data"));
    }
    if let Some(dir) = &args.record {
        cfg.record = true;
        cfg.record_dir = Some(dir.clone());
    } else if args.no_record {
        cfg.record = false;
    }
    anyhow::ensure!(
        (Decimal::ZERO..Decimal::ONE).contains(&cfg.impact_share),
        "impact_share must be at least 0 and below 1"
    );
    anyhow::ensure!(
        cfg.cancel_share >= Decimal::ZERO && cfg.cancel_share <= Decimal::ONE,
        "cancel_share must be between 0 and 1"
    );
    anyhow::ensure!(
        !cfg.starting_balance.is_sign_negative(),
        "starting_balance must not be negative"
    );
    Ok(cfg)
}

async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    init_logging(args.verbose, args.log_json);
    let cfg = build_config(&args)?;
    // Installed before anything starts, so a Ctrl-C during startup reaches the clean shutdown
    // below (the recording is closed) instead of killing the process.
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).context("installing the SIGINT handler")?;
    let mut terminate =
        signal(SignalKind::terminate()).context("installing the SIGTERM handler")?;
    if let Some(replay) = &cfg.replay {
        check_replay(replay)?;
    }
    // Binds first: a port clash fails here, before a recording session is created.
    let server = match Server::launch(cfg.clone()).await {
        Ok(s) => s,
        Err(e) => return Err(explain_start_error(e.into(), &cfg)),
    };
    if cfg.replay.is_none() {
        eprintln!(
            "shadowbook: loading market metadata from {} ...",
            cfg.upstream_http
        );
    }
    let loaded = tokio::select! {
        loaded = server.wait_for_metadata() => loaded,
        _ = interrupt.recv() => return stop(server).await,
        _ = terminate.recv() => return stop(server).await,
    };
    let addr = server.local_addr();
    let state = server.state();
    let source = match &cfg.replay {
        Some(r) => format!("replay of {} (offline)", r.recording.display()),
        None => format!("live, mirroring {}", cfg.upstream_http),
    };
    let signing = match cfg.default_source {
        DefaultSource::Testnet => "testnet (official Python, Rust and Go SDKs)",
        DefaultSource::Mainnet => "mainnet (ccxt, nktkas)",
    };
    let recording = match state.rt.recording() {
        Some(r) => std::fs::canonicalize(&r.dir)
            .unwrap_or_else(|_| r.dir.clone())
            .display()
            .to_string(),
        None => "off (--record <dir> to record)".to_string(),
    };
    let base_url = if addr.ip().is_unspecified() {
        format!("http://127.0.0.1:{}", addr.port())
    } else {
        format!("http://{addr}")
    };
    eprintln!();
    eprintln!("  shadowbook {}  paper exchange", env!("CARGO_PKG_VERSION"));
    eprintln!("  listening    http://{addr}");
    eprintln!("  market       {source}");
    eprintln!("  signing      new signers assumed to sign for {signing}");
    eprintln!(
        "  balance      {} USDC per new paper account",
        cfg.starting_balance
    );
    eprintln!("  recording    {recording}");
    eprintln!("  admin        {base_url}/shadowbook/health");
    eprintln!();
    eprintln!("  point your bot at:  BASE_URL = \"{base_url}\"");
    eprintln!();
    if !loaded {
        eprintln!(
            "  warning: market metadata did not load from {}; orders are refused until it does.\n  \
             Check your network, or run offline on a recording with --replay \
             (in a checkout: fixtures/ws/BTC.all.jsonl)\n",
            cfg.upstream_http
        );
    }
    if !addr.ip().is_loopback() && cfg.admin_token.is_none() {
        eprintln!(
            "  note: listening on {addr}; the admin API refuses non-loopback callers (set --admin-token to allow them)"
        );
    }
    eprintln!("  Ctrl-C to stop.");

    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    stop(server).await
}

async fn stop(server: Server) -> anyhow::Result<()> {
    eprintln!("shutting down");
    server.shutdown().await?;
    Ok(())
}

/// Says what to do about a `--replay` path that cannot work, before anything starts. The
/// README's `fixtures/ws/BTC.all.jsonl` exists only in a checkout, so a pip or binary install
/// lands here first.
fn check_replay(replay: &ReplayConfig) -> anyhow::Result<()> {
    let recording = &replay.recording;
    if !recording.exists() {
        anyhow::bail!(
            "the recording {} does not exist.\n\
             `fixtures/ws/BTC.all.jsonl` is in a checkout of the repository. Installed with pip? \
             The package carries the same recording:\n  \
             shadowbook serve --replay \"$(python3 -c 'import shadowbook; print(shadowbook.recording())')\"\n\
             Or record the market yourself: shadowbook record BTC --out data/markets",
            recording.display()
        );
    }
    let info = replay.info_fixtures.clone().unwrap_or_else(|| {
        if recording.is_dir() {
            recording.join("info")
        } else {
            sb_server::market::default_fixtures_dir(recording)
        }
    });
    if info.is_dir() {
        return Ok(());
    }
    if replay.info_fixtures.is_some() {
        anyhow::bail!("--replay-info {} is not a directory", info.display());
    }
    if recording.is_dir() {
        anyhow::bail!(
            "{} is not a recording made by `shadowbook record`: it has no `info` directory.\n\
             `shadowbook record --list {}` shows what a recording holds.",
            recording.display(),
            recording.display()
        );
    }
    anyhow::bail!(
        "a single-file recording needs the captured /info responses that go with it, and {} is \
         not a directory.\nName them with --replay-info DIR (in a checkout: fixtures/info).",
        info.display()
    )
}

/// Turns the startup errors a new user is likely to hit into one actionable message.
fn explain_start_error(err: anyhow::Error, cfg: &ServerConfig) -> anyhow::Error {
    let in_use = err.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
    });
    if in_use {
        let next = SocketAddr::new(cfg.listen.ip(), cfg.listen.port().wrapping_add(1));
        return anyhow::anyhow!(
            "{} is already in use, probably by another `shadowbook serve`.\n\
             Stop that one, or listen somewhere else: shadowbook serve --listen {next}",
            cfg.listen
        );
    }
    err
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Cmd::Record(args) => record::run(args).await,
        Cmd::Serve(args) => serve(*args).await,
        Cmd::Replay(args) => replay(&args),
        Cmd::Explain {
            session,
            oid,
            dir,
            json,
        } => {
            let path = resolve_session(session.as_deref().unwrap_or("latest"), &dir)?;
            let session = sb_recorder::Session::open(path)?;
            let trace = sb_tui::explain::order(&session, oid)?
                .with_context(|| format!("no order {oid} in session {}", session.id()))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&trace)?);
            } else {
                print!("{}", trace.to_text());
            }
            Ok(())
        }
        Cmd::Scope(args) => scope(&args),
        Cmd::Report { session, dir, json } => report(session.as_deref(), &dir, json),
        Cmd::Sessions { dir } => sessions(&dir),
        Cmd::Mcp {
            url,
            key_file,
            admin_token,
            max_order_notional,
            coins,
            max_position_notional,
            max_leverage,
            max_open_orders,
            price_band_bps,
            http,
            http_token,
            http_clients,
            allow_unauthenticated_client_names,
            max_clients,
        } => {
            let limits = sb_mcp::RiskLimits {
                max_order_notional,
                coins,
                max_position_notional,
                max_leverage,
                max_open_orders,
                price_band_bps,
            };
            let key_path = expand_home(&key_file);
            let clients_file =
                http_clients.map(|p| sb_mcp::clients::ClientsFile::new(expand_home(&p)));
            let http = http.map(|listen| sb_mcp::http::HttpConfig {
                token: http_token,
                clients_file,
                allow_unauthenticated_names: allow_unauthenticated_client_names,
                clients_dir: Some(
                    sb_mcp::clients::Store::beside(&key_path)
                        .dir()
                        .to_path_buf(),
                ),
                max_clients,
                ..sb_mcp::http::HttpConfig::new(listen)
            });
            mcp(url, &key_path, admin_token, limits, http).await
        }
        Cmd::McpClients {
            action,
            key_file,
            clients_file,
            url,
            json,
        } => {
            let store = sb_mcp::clients::Store::beside(&expand_home(&key_file));
            let file = sb_mcp::clients::ClientsFile::new(expand_home(&clients_file));
            match action {
                None | Some(McpClientsAction::List) => {
                    mcp_clients::list(&store, &file, &url, json).await
                }
                Some(McpClientsAction::Add { name }) => mcp_clients::add(&file, &name),
                Some(McpClientsAction::Rotate { name }) => mcp_clients::rotate(&file, &name),
                Some(McpClientsAction::Remove { name }) => {
                    mcp_clients::remove(&store, &file, &name)
                }
            }
        }
    }
}

const MCP_EXAMPLES: &str = "\
Examples:
  shadowbook serve &                       # the exchange the agent trades on
  claude mcp add shadowbook -- shadowbook mcp
  shadowbook mcp --key-file ./agent-a.key  # a second agent, a second paper account
  shadowbook mcp --http 127.0.0.1:3010     # Streamable HTTP at http://127.0.0.1:3010/mcp
  shadowbook mcp-clients add alice         # a token of its own for agent alice (shown once)
  shadowbook mcp --http 0.0.0.0:3010 --http-clients ~/.shadowbook/mcp-clients.toml
  shadowbook mcp-clients                   # who has an account, last seen, account value";

#[derive(Subcommand)]
enum McpClientsAction {
    /// Every named client (the default). Tokens are never shown.
    List,
    /// Adds a client to the clients file with a new random token, printed once.
    Add {
        /// The client's name: 1 to 64 letters, digits, `.`, `_` or `-`.
        name: String,
    },
    /// Gives a client a new token, printed once; the old one stops working.
    Rotate {
        /// The client's name, as `shadowbook mcp-clients` lists it.
        name: String,
    },
    /// Takes a client's token out of the clients file and moves its key and journal to
    /// `removed/` in the clients directory; the name gets a new account next time.
    Remove {
        /// The client's name, as `shadowbook mcp-clients` lists it.
        name: String,
    },
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(path),
    }
}

async fn mcp(
    url: String,
    path: &std::path::Path,
    admin_token: Option<String>,
    limits: sb_mcp::RiskLimits,
    http: Option<sb_mcp::http::HttpConfig>,
) -> anyhow::Result<()> {
    let key = sb_mcp::load_or_create_key(path).map_err(anyhow::Error::msg)?;
    let cfg = sb_mcp::McpConfig {
        url,
        key,
        admin_token,
        limits,
    };
    match http {
        Some(http) => {
            let mode = http.mode();
            let listen = http.listen;
            if let Some(f) = http.clients_file.as_ref().filter(|f| f.too_open()) {
                eprintln!(
                    "shadowbook mcp: warning: {} can be read by other users (chmod 600 it)",
                    f.path().display()
                );
            }
            if http.allow_unauthenticated_names && !http.listen.ip().is_loopback() {
                eprintln!(
                    "shadowbook mcp: WARNING: --allow-unauthenticated-client-names on {}: anyone \
                     who can reach this endpoint (with --http-token, if set) can name any client \
                     and trade its account. Use `shadowbook mcp-clients add NAME` instead",
                    http.listen
                );
            }
            sb_mcp::http::serve_http(cfg, http, |addr| {
                eprintln!(
                    "shadowbook mcp: Streamable HTTP on http://{addr}{}, mode: {mode}",
                    sb_mcp::http::ENDPOINT
                )
            })
            .await
            .map_err(|e| explain_mcp_http_error(e, listen))
        }
        None => sb_mcp::serve_stdio(cfg).await.map_err(anyhow::Error::msg),
    }
}

/// A port clash on `mcp --http` says which port and what to try, like `serve` does.
fn explain_mcp_http_error(err: String, listen: SocketAddr) -> anyhow::Error {
    // `serve_http` reports errors as text; the operating system's wording is the same on Linux
    // and macOS.
    if err.to_ascii_lowercase().contains("address already in use") {
        let next = SocketAddr::new(listen.ip(), listen.port().wrapping_add(1));
        return anyhow::anyhow!(
            "{listen} is already in use (`shadowbook serve` itself listens on 127.0.0.1:3001).\n\
             Serve MCP somewhere else: shadowbook mcp --http {next}"
        );
    }
    anyhow::Error::msg(err)
}

fn report(session: Option<&str>, dir: &std::path::Path, json: bool) -> anyhow::Result<()> {
    let path = resolve_session(session.unwrap_or("latest"), dir)?;
    let model = sb_tui::Model::open(&path)
        .map_err(|e| anyhow::anyhow!("{e}"))
        .with_context(|| format!("report of {}", path.display()))?;
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let report = sb_tui::Report::of(&model, &name);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", report.to_text());
    }
    Ok(())
}

fn scope(args: &ScopeArgs) -> anyhow::Result<()> {
    let path = if args.live {
        live_session(&args.url, args.admin_token.as_deref())?
    } else {
        resolve_session(args.session.as_deref().unwrap_or("latest"), &args.dir)?
    };
    sb_tui::run(&path, args.live)
        .map_err(|e| anyhow::anyhow!("{e}"))
        .with_context(|| format!("scope of {}", path.display()))
}

/// Asks a running server (`GET /shadowbook/recordings`) which session it is recording.
fn live_session(url: &str, token: Option<&str>) -> anyhow::Result<PathBuf> {
    let listing = http_get_json(url, "/shadowbook/recordings", token)?;
    let current = listing["current"]
        .as_str()
        .with_context(|| format!("{url} is not recording (start it with --record <dir>)"))?;
    let dir = listing["dir"]
        .as_str()
        .context("the server did not say where it records")?;
    let path = PathBuf::from(dir).join(current);
    anyhow::ensure!(
        path.is_dir(),
        "the server records to {}, which is not visible from here (a relative directory is \
         relative to where the server was started)",
        path.display()
    );
    Ok(path)
}

/// A minimal HTTP/1.0 GET of a JSON document from a plain `http://` server, enough for the
/// local admin API without pulling an HTTP client into the binary.
fn http_get_json(base: &str, path: &str, token: Option<&str>) -> anyhow::Result<serde_json::Value> {
    use std::io::{Read, Write};
    let rest = base
        .strip_prefix("http://")
        .with_context(|| format!("{base}: only http:// URLs are supported for --live"))?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let host_port = if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let mut stream = std::net::TcpStream::connect(&host_port)
        .with_context(|| format!("connecting to {host_port}; is `shadowbook serve` running?"))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    write!(
        stream,
        "GET {path} HTTP/1.0\r\nHost: {authority}\r\nAccept: application/json\r\n{auth}\r\n"
    )?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .context("malformed HTTP response")?;
    let status = head.split_whitespace().nth(1).unwrap_or("");
    anyhow::ensure!(
        status == "200",
        "GET {path}: HTTP {status}: {}",
        body.trim()
    );
    serde_json::from_str(body).with_context(|| format!("GET {path}: not JSON"))
}

fn resolve_session(name: &str, dir: &std::path::Path) -> anyhow::Result<PathBuf> {
    let direct = PathBuf::from(name);
    if direct.is_dir() {
        return Ok(direct);
    }
    if name == "latest" {
        let sessions = sb_recorder::list_sessions(dir)?;
        return sessions
            .last()
            .map(|s| s.path.clone())
            .with_context(|| no_sessions(dir));
    }
    let named = dir.join(name);
    anyhow::ensure!(
        named.is_dir(),
        "no session {name:?} (neither a directory nor a session in {})",
        dir.display()
    );
    Ok(named)
}

/// Why there is nothing to open in `dir`, and what to do about it.
fn no_sessions(dir: &std::path::Path) -> String {
    let what = if dir.is_dir() {
        format!("no sessions in {}", dir.display())
    } else {
        format!("{} does not exist", dir.display())
    };
    format!(
        "{what}. A live `shadowbook serve` records to data/recordings under the directory it \
         was started in (pick another with --dir); `shadowbook scope --live` asks a running \
         server where it records. To look around first, from the Shadowbook checkout: \
         shadowbook scope fixtures/sessions/demo"
    )
}

fn replay(args: &ReplayArgs) -> anyhow::Result<()> {
    let path = resolve_session(&args.session, &args.dir)?;
    let session =
        sb_recorder::Session::open(&path).with_context(|| format!("opening {}", path.display()))?;
    for w in session.warnings() {
        eprintln!("warning: {w}");
    }
    let started = std::time::Instant::now();
    let report = session.replay()?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("session     {}", report.session);
        println!(
            "steps       {} replayed, {} checkpoints matched, in {:.2?}",
            report.steps,
            report.checkpoints_checked,
            started.elapsed()
        );
        println!("annotations {}", session.annotations().len());
        let final_state = match (report.closed, report.final_state_matched) {
            (true, true) => "identical (byte for byte)",
            (true, false) => "NOT checked: replay stopped first",
            (false, _) => "not recorded (the session was not closed cleanly)",
        };
        println!("final state {final_state}");
        match &report.divergence {
            None => println!("result      deterministic"),
            Some(d) => {
                println!("result      DIVERGED after step {} ({})", d.seq, d.what);
                println!("  at        {}", d.at);
                println!("  first     {}", d.detail);
            }
        }
    }
    if !report.ok() {
        std::process::exit(1);
    }
    Ok(())
}

fn sessions(dir: &std::path::Path) -> anyhow::Result<()> {
    let sessions = sb_recorder::list_sessions(dir)?;
    if sessions.is_empty() {
        println!("{}", no_sessions(dir));
    }
    for s in sessions {
        let state = match &s.meta {
            Some(m) => format!("closed, {} steps, {} annotations", m.steps, m.annotations),
            None => "open or interrupted".to_string(),
        };
        println!(
            "{}  {} segment(s), {:.1} MiB, {state}",
            s.session,
            s.segments,
            s.bytes as f64 / 1_048_576.0
        );
    }
    Ok(())
}
