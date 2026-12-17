# Releasing

How a version reaches GitHub Releases, crates.io, the official MCP Registry, Glama, mcp.so and PyPI.
Run the steps in order. `X.Y.Z` stands for the new version.

What each channel gets:

| Channel | What | Users install with |
|---|---|---|
| GitHub Releases | four binaries, `SHA256SUMS`, the MCP bundle `shadowbook-X.Y.Z.mcpb` | `tools/install.sh`, or open the `.mcpb` in Claude Desktop |
| crates.io | `shadowbook` and the nine library crates it needs (`shadowbook-core`, `-types`, `-signing`, `-engine`, `-feed`, `-recorder`, `-server`, `-tui`, `-mcp`) | `cargo install shadowbook` |
| MCP Registry | `server.json` (metadata only, pointing at crates.io and the bundle) | MCP clients that read the registry |
| Glama, mcp.so | a listing of the GitHub repository | their directories |
| PyPI | four platform wheels of `shadowbook`, each with one binary, the Python test API and the pytest plugin | `pip install shadowbook` |

The packages are named `shadowbook-*` on crates.io because `sb-core` is taken there. The
directories stay `crates/sb-*` and the libraries keep their names (`sb_core`, `sb_mcp`, ...), so
code and `use` lines do not change; `cargo test -p shadowbook-mcp` selects a package.
`sb-calibrate` is a research tool and is not published (`publish = false`).

## 1. Prepare

```sh
git switch main && git pull
# Lift the lockfile off yanked versions (seen 2026-12-16: serde, serde_core, serde_derive
# 1.0.229, pin-project-lite 0.2.18, ecdsa 0.17.0); all patch updates.
cargo update -p serde -p serde_core -p serde_derive -p pin-project-lite -p ecdsa
```

Set the version in four places (a test fails if they disagree):

```sh
# Cargo.toml                         [workspace.package] version = "X.Y.Z"
# server.json                        "version" and packages[cargo].version
# packaging/mcpb/manifest.json       "version"
# CHANGELOG.md                       "## X.Y.Z (YYYY-MM-DD)" instead of "(unreleased)"
tools/check.sh
cargo publish --dry-run --workspace      # packages and builds all ten crates; uploads nothing
git commit -am "Release X.Y.Z" && git push
```

## 2. Tag: binaries and checksums

```sh
git tag -a vX.Y.Z -m "Shadowbook X.Y.Z" && git push origin vX.Y.Z
gh run watch "$(gh run list --workflow release.yml --limit 1 --json databaseId -q '.[0].databaseId')"
```

`release.yml` builds the four targets, checks `shadowbook --version` against the tag, replays the
demo session, and publishes the binaries with `SHA256SUMS` as the GitHub release `vX.Y.Z`.

The two Linux binaries are built in the manylinux_2_28 container (`tools/linux-build.sh`), so
they need glibc 2.28 and run on Ubuntu 20.04, Debian 10, RHEL 8 and later. The workflow fails
if one asks for a newer glibc (`tools/glibc-floor.sh`) or does not run on AlmaLinux 8. To try
the build without a tag, run the workflow by hand (`gh workflow run release.yml`): it builds,
checks and makes the wheels, and publishes nothing. The same build on a laptop with Docker:
`tools/linux-build.sh dist`.

## 3. MCP bundle

```sh
rm -rf dist && mkdir dist
gh release download vX.Y.Z --pattern 'shadowbook-*' --pattern SHA256SUMS --dir dist
(cd dist && shasum -a 256 -c SHA256SUMS)
tools/mcpb.sh X.Y.Z dist dist            # prints the bundle path and its fileSha256
gh release upload vX.Y.Z dist/shadowbook-X.Y.Z.mcpb
```

The bundle holds the four binaries and a launcher (`packaging/mcpb/server/shadowbook-mcp`) that
picks the one for the machine and turns the bundle's settings (server URL, admin token, order and
position caps, allowed coins) into `shadowbook mcp` flags. Optional check with the official
tool: `npx @anthropic-ai/mcpb validate packaging/mcpb/manifest.json`.

Add the bundle to `server.json` as a second package:

```sh
sha=$(shasum -a 256 dist/shadowbook-X.Y.Z.mcpb | cut -d' ' -f1)
jq --arg v X.Y.Z --arg sha "$sha" '.packages |= (map(select(.registryType != "mcpb")) + [{
  "registryType": "mcpb",
  "identifier": ("https://github.com/DevSingh05/Shadowbook/releases/download/v" + $v + "/shadowbook-" + $v + ".mcpb"),
  "fileSha256": $sha,
  "transport": {"type": "stdio"}
}])' server.json > server.json.new && mv server.json.new server.json
```

## 4. crates.io

Needs a crates.io account and an API token (crates.io, Account Settings, API Tokens, scope
`publish-new` and `publish-update`).

```sh
cargo login                              # paste the token once
cargo publish --workspace                # all ten, dependencies first
cargo install shadowbook --locked        # from a clean machine or another shell: it installs
shadowbook --version
```

With a Cargo older than 1.90, publish one at a time in this order: `shadowbook-core`,
`shadowbook-types`, `shadowbook-signing`, `shadowbook-engine`, `shadowbook-feed`,
`shadowbook-recorder`, `shadowbook-server`, `shadowbook-tui`, `shadowbook-mcp`, `shadowbook`
(`cargo publish -p <name>` each).

crates.io limits how many brand-new crates an account publishes in a burst: the first release got
five through, then HTTP 429 and one more about every ten minutes. Later versions are updates and
are not limited the same way. On a 429, rerun `cargo publish -p <name>` for the rest, in order.

## 5. MCP Registry

The registry checks that the crate's README on crates.io shows
`mcp-name: io.github.DevSingh05/shadowbook` as visible text (crates.io drops HTML comments).
The README's Links section has it, so publish crates.io first. The name is case-sensitive and
must match the GitHub login `DevSingh05`.

A registry version can be published once and never changed, so publish after both crates.io and
the bundle are live; a package added later waits for the next version. The login token expires
after a few minutes, so log in right before `publish`.

```sh
brew install mcp-publisher               # or the release binary, see the registry's quickstart
mcp-publisher validate                   # checks server.json in this directory
mcp-publisher login github               # device flow in the browser
mcp-publisher publish
curl -s "https://registry.modelcontextprotocol.io/v0.1/servers?search=io.github.DevSingh05/shadowbook"
git commit -am "server.json: X.Y.Z bundle" && git push
```

## 6. Glama and mcp.so

- Glama: `glama.json` at the repository root names `DevSingh05` as maintainer. Add the server
  at <https://glama.ai/mcp/servers> ("Add Server", the GitHub URL), then "Claim" it; after
  changing `glama.json`, claim again so Glama reads it.
  Glama builds its own image for safety checks (listing admin, Dockerfile). Its build step
  downloads `shadowbook-<arch>-unknown-linux-gnu` from the GitHub release and checks it against
  the SHA-256 from `SHA256SUMS`; the command is `["shadowbook","mcp"]`. The step pins the
  version and both checksums, so update them there after each release, run "Build", then
  "Create Release".
- mcp.so: submit the GitHub URL with the form at <https://mcp.so/submit> (type "MCP Server").

## 7. PyPI

Needs Dev's PyPI account (with two-factor authentication) and an API token from
<https://pypi.org/manage/account/token/>. The first upload creates the project, so that token
has to be scoped to the whole account; afterwards make one scoped to the `shadowbook` project
and use it from then on. Nobody else can do this step.

The wheels are built from the release binaries of step 2, not compiled again: one wheel per
target, holding that target's binary, the Python package (`packaging/pypi/src/shadowbook`)
and the BTC and ETH recordings. The version is the argument; there is no fifth place to set it.

```sh
rm -rf dist && mkdir dist                # or keep step 3's dist: the same four binaries
gh release download vX.Y.Z --pattern 'shadowbook-*-*-*' --pattern SHA256SUMS --dir dist
(cd dist && shasum -a 256 -c SHA256SUMS)
tools/pypi.sh X.Y.Z dist dist/pypi       # prints the four wheels and their SHA-256
uvx twine check dist/pypi/*.whl
```

Try the wheel for this machine before uploading (offline; about ten seconds):

```sh
uv venv /tmp/sb-wheel
uv pip install --python /tmp/sb-wheel/bin/python --find-links dist/pypi "shadowbook[hyperliquid,pytest]==X.Y.Z"
/tmp/sb-wheel/bin/shadowbook --version   # shadowbook X.Y.Z
(cd /tmp && /tmp/sb-wheel/bin/python -m pytest -q "$OLDPWD/packaging/pypi/tests")
```

Upload. PyPI never lets a file name be used twice, even after deleting it, so this is final
for X.Y.Z:

```sh
read -rs UV_PUBLISH_TOKEN && export UV_PUBLISH_TOKEN   # paste the pypi-... token, Enter
uv publish dist/pypi/*.whl
unset UV_PUBLISH_TOKEN
pip install shadowbook==X.Y.Z            # from a clean environment: it installs
```

Notes:

- The platform tag is read from each binary: the minimum macOS version in its header, and the
  newest glibc symbol version it needs. From 0.1.1 that is `manylinux_2_28`; the 0.1.0
  binaries were linked on Ubuntu 24.04 and give `manylinux_2_39`, which pip refuses on
  Ubuntu 22.04, Debian 12 and RHEL 9.
- A fix to the Python code alone, with the same binary: `tools/pypi.sh X.Y.Z.post1 dist dist/pypi`.
- `release.yml` builds the same wheels from the binaries it just compiled, tests the Linux
  x86-64 one and keeps all four as the workflow artifact `python-wheels`. It does not upload
  to PyPI.
- No source distribution is published: a build from source needs Cargo, and
  `cargo install shadowbook` already covers that.
