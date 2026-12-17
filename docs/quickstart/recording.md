# Quickstart: record the market, replay any window

The repository ships about three minutes of market data per coin. To test a strategy on more, record the public feed yourself with `shadowbook record` and replay any stretch of it with `shadowbook serve --replay`. Recording reads public market data only: no account, no key, nothing sent on your behalf.

Measured on mainnet on 2026-12-17, ten minutes of BTC and ETH:

| Coin | Events | Trades | JSON lines per hour | On disk per hour | On disk per day |
|---|---|---|---|---|---|
| BTC | 7240 | 2740 | 21.7 MB | 3.1 MB | about 75 MB |
| ETH | 5255 | 905 | 16.4 MB | 2.1 MB | about 50 MB |

Ten minutes are a sample, not a day: busy hours are larger. Replaying 10:08 to 10:13 UTC of that recording served the same five one-minute candles per coin (open, high, low, close, volume and trade count; 1403 BTC and 504 ETH trades) as the recorded files hold and as mainnet's own `candleSnapshot` returns for those minutes.

## 1. Record

```sh
shadowbook record BTC ETH --out data/markets
```

It prints `recording BTC, ETH in data/markets (Ctrl-C to stop)` and runs until you stop it. Names are the ones the API uses, so builder-dex perps and spot pairs work too:

```sh
shadowbook record BTC xyz:XYZ100 @107 --out data/markets
```

While it runs:

- A dropped connection is reconnected, and the stretch that was missed is written into the recording as a gap. `--standby` keeps a second connection subscribed, so losing one of the two costs nothing.
- Ctrl-C or SIGTERM closes every file cleanly and prints the totals.
- Starting it again on the same directory continues the recording. The stretch in between is marked as a gap.
- If it is killed (`kill -9`, out of memory), at most the last second is lost; after a power cut, also whatever the operating system had not written to disk yet. The next start repairs the unfinished files and carries on. The torn originals stay next to them as `*.torn`; nothing reads them, and you can delete them.

It refuses to write into a directory that has other things in it, and a second recorder on the same directory is refused while the first one runs.

## 2. See what you have

```sh
shadowbook record --list data/markets
```

```
data/markets: 2 coins, 2026-12-17T10:05:45.791Z to 2026-12-17T10:16:03.831Z (10m18s), 914.4 KB on disk (6.51 MB before compression)

coin             files  from (UTC)            to (UTC)                 events   trades  gaps        raw    on disk     raw/hour    disk/hour
feed                 3  2026-12-17T10:05:45Z  2026-12-17T10:15:52Z         21        0     0     1.6 KB     3.4 KB       9.4 KB      20.4 KB
BTC                  7  2026-12-17T10:05:48Z  2026-12-17T10:16:03Z       7240     2740     0    3.71 MB   547.5 KB     21.68 MB      3.13 MB
ETH                  7  2026-12-17T10:05:48Z  2026-12-17T10:16:03Z       5255      905     0    2.80 MB   363.5 KB     16.40 MB      2.08 MB
```

That run used `--rollover-secs 120`, hence seven files per coin; with the default it is one file per coin per hour. `feed` holds the events that belong to no single coin: reconnect gaps and clock ticks. Gaps are listed with their time and reason under the table. `--json` prints the same with per-file figures. Listing works while the recorder is running; the files being written show as not yet in the index.

On disk it is one gzip file of JSON lines per coin per hour, named by the UTC start of the hour, and `index.jsonl`:

```
data/markets/coins/BTC/20261217T140000Z.events.jsonl.gz
data/markets/coins/BTC/20261217T150000Z.events.jsonl.gz
data/markets/coins/ETH/20261217T140000Z.events.jsonl.gz
data/markets/feed/20261217T140000Z.events.jsonl.gz
data/markets/index.jsonl
data/markets/info/
```

`gunzip -c data/markets/coins/BTC/20261217T140000Z.events.jsonl.gz | jq .event` shows the events.

## 3. Replay a window

```sh
shadowbook serve --replay data/markets \
  --from 2026-12-17T14:00:00Z --to 2026-12-17T16:00:00Z \
  --replay-pace fast --no-persist
```

Point a bot at `http://127.0.0.1:3001` as usual. `--from` is inclusive and `--to` exclusive, in UTC (`2026-12-17T14:00:00Z`, `2026-12-17`, or epoch milliseconds). Without them the whole recording is replayed. Every coin in the directory is replayed, merged in time order.

- `--replay-pace recorded` (the default) plays at the recorded speed, `--replay-speed 10` ten times faster.
- `--replay-pace fast` runs through the range at once and leaves the book at its end.
- `--replay-pace strategy` waits for your strategy between steps, which makes a backtest repeatable. See [the strategy clock](../../tools/demo/README.md#drive-another-python-strategy).

A gap in the recording replays as a feed gap: the book of the affected coins is not served until the next full book arrives, as when the live feed loses its connection. Candles (`candleSnapshot`) and funding history are built from the replayed range.

## 4. Run it unattended

The recorder reconnects by itself and continues an existing recording when started again, so any supervisor that restarts it will do. Give it SIGTERM to stop; that closes the files.

**systemd** (`/etc/systemd/system/shadowbook-record.service`):

```ini
[Unit]
Description=Shadowbook market recorder
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/shadowbook record BTC ETH --out /var/lib/shadowbook/markets --standby
Restart=always
RestartSec=5
KillSignal=SIGTERM
TimeoutStopSec=30
User=shadowbook

[Install]
WantedBy=multi-user.target
```

```sh
sudo systemctl enable --now shadowbook-record
journalctl -u shadowbook-record -f
```

**macOS (launchd)**: a `~/Library/LaunchAgents/xyz.shadowbook.record.plist` with `ProgramArguments` set to the same command and `KeepAlive` true does the same; `launchctl bootout` sends SIGTERM.

**tmux or nohup**, for a day or two:

```sh
nohup shadowbook record BTC ETH --out data/markets >> record.log 2>&1 &
kill -TERM %1        # stop cleanly
```

**Docker**: run the image with `record BTC ETH --out /data/markets` as the command, `/data` on a volume and `--restart unless-stopped`.

Check on it with `shadowbook record --list`, from cron if you like: the `to` column should be the current time, and the gap count tells you how often the connection dropped.

## 5. Keep the disk from filling

Nothing is ever removed unless you ask. Two flags turn retention on:

```sh
shadowbook record BTC ETH --out data/markets --retain-days 30
shadowbook record BTC ETH --out data/markets --retain-size 50GB
```

`--retain-days 30` removes files whose data is more than 30 days older than the newest recorded event. `--retain-size 50GB` removes the oldest files once the recording is larger than that. Both can be given. Retention runs when the recorder starts and each time an hourly file is closed.

It only removes closed hourly files that the recording's own index lists, at the path the recorder writes them to. It does not touch `info/`, `*.torn` files, anything else you put in the directory, or anything a symlink points to. Each removal is a line in `index.jsonl` and a log line with `-v`. To keep a stretch for good, copy its hourly files (and `info/`) to another directory; that copy replays on its own.

Every flag is in [configuration.md](../configuration.md#recording-the-public-feed).
