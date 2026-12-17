# Security

## Shadowbook never needs a real key

Shadowbook is a paper exchange. It recovers the signer's address from each request's signature, and nothing it receives is sent to Hyperliquid. Any key works, so use a throwaway one (`Account.create()` in the Python SDK; `shadowbook mcp` makes its own in `~/.shadowbook/mcp-key`). Never point a bot that holds a funded key at a Shadowbook you do not run yourself, and never paste a key, an API wallet secret or a signature into an issue.

## Reporting a vulnerability

Report it privately through GitHub: [open a private vulnerability report](https://github.com/DevSingh05/Shadowbook/security/advisories/new) (the **Report a vulnerability** button on the Security tab). Only the maintainer sees it. Please do not open a public issue, discussion or pull request for it.

Include the version (`shadowbook --version` or the commit), how Shadowbook was run (command line and config), and the steps or a script that shows the problem. Once a fix is released, the advisory is published with credit to you unless you prefer otherwise.

## Supported versions

The latest release and `main`. Fixes are not backported.

## In scope

- **Signing.** Recovering the signer (`crates/sb-signing`): a request accepted for an address that did not sign it, an agent acting beyond its approval, a vault or sub-account action by someone who is not its master or agent.
- **Key handling.** The MCP key file (created with mode 0600), keys or tokens written to logs, recordings or replies.
- **The admin API** (`/shadowbook/*`). Apart from `annotate`, it answers loopback callers only unless `admin_token` is set, and then requires the token. A way past either is in scope.
- **The MCP HTTP transport** (`shadowbook mcp --http`). Bearer token off loopback, Origin checks against DNS rebinding, session handling, and the operator's risk limits (`--max-order-notional`, `--coins`, `--max-leverage`, ...) that an agent should not be able to get around. With many agents on one endpoint, one agent acting as another is in scope: off loopback, a client name counts only with that client's own token from the clients file (`shadowbook mcp-clients add`), and a name in the clients file counts only with its token on any bind. The clients file keeps SHA-256 hashes of the tokens; tokens are compared in constant time and never logged or echoed in an error. Running with `--allow-unauthenticated-client-names` gives that protection up on purpose, and is out of scope.
- Anything that lets a request read or change files outside Shadowbook's data directory, or crash a server that other people's bots share.

## Out of scope

- Hyperliquid itself. Report those to Hyperliquid.
- Paper money: finding a way to give your own paper account more fake USDC is a fidelity bug, not a vulnerability. Open a [Differs from mainnet](https://github.com/DevSingh05/Shadowbook/issues/new?template=differs_from_mainnet.yml) issue.
- Other local processes reaching the admin API or `shadowbook mcp --http` on loopback with no token set, or naming themselves as another client there. Loopback without a token trusts the machine; set `admin_token`, or give each agent its own token with `shadowbook mcp-clients add`, on a shared machine.
- Denial of service by load against a server you point at it yourself.
