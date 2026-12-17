# Performance: how many bots one server handles

One `shadowbook serve` handled 2000 concurrent bots on a laptop: about 8000 requests a second, every request answered, using 1.5 cores and 0.7 GB. The first bottleneck was lock contention in the websocket fan-out, not the engine. It is fixed (below), which cut server CPU by about 16% at 1000 to 2000 bots and removed the connection resets seen when 2000 bots connected within one second.

## The benchmark

[`tools/bench`](../tools/bench/src/main.rs) (`shadowbook-bench`) starts a fresh server for each bot count, on the bundled recording (`fixtures/ws/BTC.all.jsonl`, recorded pace, offline), and runs N bots against it:

```sh
cargo build --release -p shadowbook -p shadowbook-bench
ulimit -n 20000        # two sockets per bot on each side
target/release/shadowbook-bench --bots 1,10,100,500,1000,2000 --ramp-secs 5 --secs 20
```

Each bot has its own key and signs like the official SDKs. Once a second it places a resting BTC limit order with a cloid, modifies it, cancels it by cloid and polls `openOrders`. That is four requests a second. It also holds one websocket subscribed to its own `orderUpdates` and to the BTC `bbo`. Bots connect evenly over `--ramp-secs`. After 3 s of warm-up the tool measures for 20 s:

| Column | Meaning |
|---|---|
| `/exchange`, `/info` | Round trip of each request (order, modify and cancel together; `openOrders`) |
| order push | From sending an order to its `open` update arriving on that bot's websocket |
| bbo vs replay | A `bbo` frame's arrival minus the time the recording received it, less the smallest such value in the run. The replay's own pacing spreads this by the same amount at every N. |
| bbo fan-out | How much later each bot gets a `bbo` frame than the first bot that got the same frame |
| server CPU | Server CPU time over the window, as a share of one core (200 = two cores) |
| server RSS | Peak resident memory of the server |
| client CPU | The load generator's own CPU, since it shares the machine |

The server runs with `--latency-ms 0 --latency-jitter-ms 0 --no-rate-limit --no-persist`. The IP rate limit is off because every bot comes from 127.0.0.1. **The `/exchange` floor of about 90 ms is not server time.** A command is applied at the next exchange time on the feed. A replay advances that time only when the next recorded event arrives: median gap 47 ms, longest 735 ms. That gap also sets the p99 of 450 to 500 ms. The meaningful signal is how these numbers change as N grows.

Machine: Apple M5 Pro (18 cores), 24 GB, macOS 27.0, server and bots on the same machine. Results are from one run per row on top of main at 84a036d. Runs vary by about 10% in CPU and more in tail latency, because the load generator uses 0.8 of a core at 2000 bots and the machine is shared.

## Results (with the fix)

| bots | req/s | /exchange p50 / p99 ms | /info p50 / p99 ms | order push p50 / p99 ms | bbo fan-out p50 / p99 ms | server CPU % | server RSS MB | errors |
|---:|---:|---|---|---|---|---:|---:|---:|
| 1 | 4 | 82 / 441 | 0.1 / 1.1 | 68 / 441 | 0 / 0 | 0 | 15 | 0 |
| 10 | 40 | 98 / 376 | 0.1 / 0.3 | 75 / 312 | 0.0 / 0.2 | 1 | 17 | 0 |
| 100 | 402 | 90 / 447 | 0.6 / 4.7 | 72 / 362 | 0.6 / 4.9 | 6 | 49 | 0 |
| 500 | 2001 | 90 / 448 | 2.6 / 5.9 | 73 / 367 | 2.2 / 6.5 | 30 | 190 | 0 |
| 1000 | 4046 | 91 / 449 | 5.9 / 14.7 | 82 / 385 | 4.8 / 11.5 | 63 | 354 | 0 |
| 2000 | 7908 | 188 / 520 | 19.4 / 64.0 | 187 / 500 | 11.8 / 37.1 | 145 | 686 | 0 |

Up to 1000 bots, `/exchange` and order pushes stay at the replay floor, and `/info` stays under 15 ms at p99. At 2000 bots the requests start to queue: `/exchange` p50 roughly doubles across runs (134 to 256 ms in the repeats below), and `/info` p50 reaches 14 to 28 ms. Memory grows by about 0.35 MB per bot, and CPU by about 0.07% of a core per bot.

## The first bottleneck: waking every websocket for everything

A profile of the server at 2000 bots (macOS `sample`, symbolized build) was dominated by threads waiting on a mutex: 4110 samples in `__psynch_mutexwait`. Nearly all of them came from `ws::serve` waiting on `tokio::sync::broadcast` receivers. Two things caused that:

1. Each connection's `select!` loop created fresh `recv()` futures on every turn for three broadcast channels: engine effects, market notes and the chaos drop signal. It also created a fresh idle `sleep`. Whenever one branch won, the others were dropped. Dropping a registered `recv()` unlinks its waiter under the channel's one lock, and the next turn links it again. Every market event woke all 2000 connections, and each did that dance on the same locks.
2. Every batch of engine effects, for any account, went to every connection. Each connection then threw away everything not for its own subscriptions. Polling a pending broadcast `recv()` takes that same lock again.

The fix, in [`crates/sb-server/src/ws.rs`](../crates/sb-server/src/ws.rs) and [`fanout.rs`](../crates/sb-server/src/fanout.rs):

- The notes receiver is held in a stream, so its pending `recv()` survives other branches winning. The idle timer is armed once and re-armed only when it fires before the (moved) deadline.
- Engine effects now go through an `EffectRouter`. Each connection has its own queue (4096 batches, like the broadcast before) and follows the accounts its subscriptions name. The engine task hands a batch only to connections following an account in it. A connection follows an account before reading the subscription's snapshot, so nothing that lands in between is missed. The admin `/shadowbook/events` stream still gets every batch from the broadcast.
- The chaos "drop all websockets" signal travels on the same per-connection queue instead of a third broadcast.

Server CPU, same benchmark, same machine, before and after (main at 84a036d without and with the fix):

| bots | before | after |
|---:|---:|---:|
| 500 | 37% | 30% |
| 1000 | 76% | 63% |
| 2000 (4 runs each) | 184, 164, 168, 178% | 145, 149, 145, 144% |

Measured on the previous main in the same way, the first step alone (persistent receivers and timer) brought 2000 bots from about 185% to 155% over four runs each, and the mutex samples in the profile from 4110 to 3579. Routing took it to about 140%. Latency at 2000 bots improved in most paired runs (`/info` p50 35, 38 and 25 ms before against 28, 18 and 14 ms after). Medians up to 1000 bots did not move, and tail latency varied more between runs than between versions.

**Connection bursts.** With all 2000 bots connecting within one second (`--ramp-secs 1`), the old server reset 213, 442 and 168 websocket connects in three runs. The fixed server reset none in three runs. The server's listen backlog is 128: tokio binds through mio, which asks for 128 like the standard library, and macOS caps it at `kern.ipc.somaxconn` = 128 anyway. The likely reason for the resets is that worker threads stuck on the broadcast locks let the accept loop fall behind and that queue overflow. With the locks gone, accept keeps up. A deployment that expects larger bursts on Linux could bind with a bigger backlog; that was not needed here.

## Limits of these numbers

- The bots and the server share one machine. At 2000 bots the load generator itself uses 0.8 of a core, so a separate client machine would leave the server more room.
- The recording is one coin. More subscribed coins mean more market notes per second, and those still reach every connection through the notes broadcast. The order and state channels scale with accounts, not connections.
- The `/exchange` numbers include the replay's wait for the next event. Live, the floor is the modelled latency (530 ms by default) plus the time until the next feed event, so the server's own share is smaller still.
