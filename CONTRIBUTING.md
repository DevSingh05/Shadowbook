# Contributing to Shadowbook

Thanks for helping. The most useful thing you can send is evidence that Shadowbook answers differently from Hyperliquid mainnet, so if that is all you have, open a [Differs from mainnet](https://github.com/DevSingh05/Shadowbook/issues/new?template=differs_from_mainnet.yml) issue and you have already helped. Questions go to [Discussions](https://github.com/DevSingh05/Shadowbook/discussions), security problems to a private report ([SECURITY.md](SECURITY.md)).

Everyone taking part follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## Set up

You need Rust 1.90 or newer. Node 24 is only for the dashboard, Python 3.12 only for the SDK end-to-end scripts.

```sh
git clone https://github.com/DevSingh05/Shadowbook && cd Shadowbook
tools/check.sh                                   # fmt, clippy -D warnings, every test: what CI's first job runs
cargo run -p shadowbook -- serve --replay fixtures/ws/BTC.all.jsonl --no-persist   # offline, on the bundled recording
```

`cargo test -p shadowbook-engine` runs one crate's tests (packages are named `shadowbook-*`, see below).

If you touch the terminal dashboard or the web dashboard in `tools/demo/dashboard`, run the frame tests. They need no server:

```sh
cd tools/json-render-tui
npm ci --ignore-scripts
node test/frames.mjs            # node test/frames.mjs --update rewrites the expected frames; check the diff
```

CI also drives the server with the official Python SDK (`tools/e2e_python_sdk.py`), the TypeScript and Rust SDKs and ccxt (`tools/compat`), and runs the MCP agent scenarios (`tools/demo/agent_eval.py`). If your change is in what those touch, run the matching one against a local server; [ci.yml](.github/workflows/ci.yml) shows the exact commands.

## The rules

Every change in behaviour comes with three things:

1. **A test that fails without the change.** Write it first, watch it fail, then fix. For a fix found against a real client, the test reproduces what the client sent.
2. **The spec updated.** `docs/spec/` is what the mirror is built from (`info.md`, `exchange.md`, `trading-rules.md`, `websocket.md`, `outcome-markets.md`). If the behaviour is described there, change the section and its source; if it is not, add it. User-facing changes also update the guide or `docs/configuration.md`.
3. **A line in `CHANGELOG.md` under `## Unreleased`**, written for someone running a bot: what changes for them, and for a fidelity fix, what mainnet showed.

Pure refactors and doc fixes need none of the three, but `tools/check.sh` still has to pass.

## Proving what mainnet does

Shadowbook copies mainnet; it does not guess. A change to what a client sees needs evidence, and the evidence must come from places that cost nobody anything:

- **Public `/info` reads.** Anyone can repeat them, so they are the best evidence. Note the UTC time.

  ```sh
  curl -s https://api.hyperliquid.xyz/info -H 'Content-Type: application/json' \
    -d '{"type":"userFills","user":"0x<a public address>"}'
  ```

  Other people's fills, orders and positions are public this way, so behaviour that only an order shows (a fee, a liquidation price, a fill's direction) can usually be found in an existing account's history. Captured replies go in `fixtures/info/` as `<name>.request.json` and `<name>.response.json`.
- **Hyperliquid's docs and the official SDKs' source**, pinned to a commit, as `docs/spec` cites them (`[DOCS]`, `[PY]`, `[RS]`, `[LIVE]`).
- **Error strings** that need a signed request were captured on testnet with a throwaway key that was never funded ([docs/compat/testnet-rejections.md](docs/compat/testnet-rejections.md)). Do the same if you must.

**Never sign anything against mainnet** for a Shadowbook change, and never put a private key, API wallet secret or signature in an issue, a fixture or a commit. Shadowbook itself never needs a real-funds key.

Put the evidence in the pull request's "Matches mainnet" section and cite it in the spec.

## Crate layout

The directories are `crates/sb-*`; on crates.io the packages are `shadowbook-*` (`sb-core` was taken there). Library names stay `sb_core`, `sb_engine`, ..., so `use` lines match the directories. `cargo test -p` takes the package name.

| Directory | Package | What it holds |
|---|---|---|
| `crates/sb-core` | `shadowbook-core` | Domain types and the `MarketEvent` contract between feed and engine. No I/O |
| `crates/sb-types` | `shadowbook-types` | Hyperliquid wire types: info, exchange, websocket. Serde only |
| `crates/sb-signing` | `shadowbook-signing` | msgpack action hash, EIP-712, signer recovery |
| `crates/sb-engine` | `shadowbook-engine` | The deterministic simulator: accounts, queue model, matching, fees, funding, margin, liquidations |
| `crates/sb-feed` | `shadowbook-feed` | Mainnet websocket and REST client, recordings and replay |
| `crates/sb-recorder` | `shadowbook-recorder` | Flight Recorder: event log and deterministic replay |
| `crates/sb-server` | `shadowbook-server` | `/info`, `/exchange`, `/ws` and the admin API |
| `crates/sb-tui` | `shadowbook-tui` | `shadowbook scope` |
| `crates/sb-mcp` | `shadowbook-mcp` | The MCP server for LLM agents |
| `crates/shadowbook` | `shadowbook` | The binary |
| `crates/sb-calibrate` | `sb-calibrate` | Queue-model calibration research tool, not published |

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) has how they fit together.

## Commits and pull requests

- Plain commit messages: one line that says what changed, in the imperative or as a statement, no prefixes like `feat:`. Look at `git log` for the tone, for example `Read marginMode: noCross assets allow removing isolated margin`. Add a body when the why is not obvious.
- One topic per pull request. Small is easier to review and merge.
- Fill in the pull request template; the checklist is the rules above.
- CI runs on every pull request. Run `tools/check.sh` before you push so CI is not the first time the checks run.

## Good first issues

Issues labelled [`good first issue`](https://github.com/DevSingh05/Shadowbook/labels/good%20first%20issue) are small and well described. Comment on one to say you are taking it, so two people do not do the same work; if you go quiet for a couple of weeks it goes back to the pool. Ask questions in the issue. When it is ready, open a pull request that says `Closes #<number>`.

Many first contributions do not need an issue at all: a reply that differs from mainnet with the `/info` read that shows it, a client version that now works (or does not) with Shadowbook, or a docs page that was wrong for you.

By contributing you agree that your work is released under the project's [MIT license](LICENSE).

## Dependency updates

Dependabot groups weekly updates. The [patch review workflow](.github/workflows/dependency-merge.yml)
runs from `main` when a pull request finishes CI or Audit. It checks the
[merge policy](.github/scripts/dependency_merge.py) again immediately before
requesting a squash merge for the exact reviewed commit. It never checks out
the proposed branch, runs its code or downloads its build artifacts.

Automatic merging is limited to a single verified Dependabot commit on top
of the current `main` in this repository. Two changes qualify.

- The root `Cargo.lock` changes only registry patch versions and checksums.
- The dashboard npm lockfile and optional package manifest change only patch
  versions, npm registry artifact URLs and integrity values. The package set,
  dependency relationships and scripts must stay unchanged.

Minor, major, prerelease and `0.0.x` moves, Rust manifests, GitHub Actions,
pinned compatibility clients and changes outside those files stay manual.
A patch that adds a package or changes the dependency graph stays manual too.

All nine CI jobs must pass for that commit. Cargo updates also need a successful
Audit workflow. Pending or failed checks, outstanding change requests and a
stale base prevent a merge. For dependency-only PRs GitHub can return the
neutral CodeQL result `4 configurations not found`. Only that specific
GitHub Advanced Security result is allowed, and only with successful Actions,
JavaScript/TypeScript, Python and Rust scans on the exact base commit.

To keep a PR open, add `hold` before the checks finish. To stop automation,
disable **Dependabot patch review** in Actions. Removing a hold does not
trigger a merge on its own. Review manually or rerun CI. The policy uses
the repository workflow token. GitHub normally suppresses a second push CI
run for merges made with that token. The checks on the PR are the gate.

Run `python3 -m unittest discover -s .github/scripts` on Python 3.11+ to
exercise the policy offline. Update the required job names when renaming CI jobs.
