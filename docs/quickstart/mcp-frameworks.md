# Shadowbook's MCP server in agent frameworks

`shadowbook mcp` lets an LLM agent paper-trade on a running `shadowbook serve` ([MCP quickstart](mcp.md)). Any framework can connect to it in one of two ways:

| Transport | Start it | Use it when |
|---|---|---|
| stdio | The framework runs `shadowbook mcp` itself | The agent runs on the same machine |
| Streamable HTTP | `shadowbook mcp --http 127.0.0.1:3010`, then connect to `http://127.0.0.1:3010/mcp` | The framework connects by URL, runs in another process or container, or several agents share one server |

Over HTTP, give each agent a name and it gets its own paper account and state on one endpoint. Add the name to the `headers` map that every snippet below already has:

```json
"headers": { "Shadowbook-Client": "alice" }
```

A bare name like this works on a loopback endpoint. On any other address, give each agent its own token instead (`shadowbook mcp-clients add alice`, then `--http-clients`) and send `Authorization: Bearer <its token>`; the token names the agent, and a bare name there is refused with 403. An agent that sends neither is the endpoint's default client and trades the `--key-file` account, as before. The details, and the operator's setup for N agents, are in [the MCP quickstart](mcp.md#many-agents-on-one-endpoint).

The HTTP server binds loopback unless told otherwise. It refuses any other address unless you set a bearer token:

```sh
export SHADOWBOOK_MCP_TOKEN=$(openssl rand -hex 32)
shadowbook mcp --http 0.0.0.0:3010          # every request then needs Authorization: Bearer $SHADOWBOOK_MCP_TOKEN
```

The examples below use the stdio command `shadowbook mcp`, a server URL of `http://127.0.0.1:3010/mcp`, and the server name `shadowbook`. Risk limits such as `--max-order-notional 500 --coins BTC,ETH` go after `mcp` in the arguments, or on the `--http` command line. The agent cannot change them.

## Claude Code

```sh
claude mcp add shadowbook -- shadowbook mcp
# or, to a running HTTP server:
claude mcp add --transport http shadowbook http://127.0.0.1:3010/mcp \
  --header "Authorization: Bearer $SHADOWBOOK_MCP_TOKEN"
```

## Claude Agent SDK

Install with `pip install claude-agent-sdk` (Python) or `npm install @anthropic-ai/claude-agent-sdk` (TypeScript). The SDK names MCP tools `mcp__<server>__<tool>`, and they need permission: the wildcard allows every Shadowbook tool and nothing else.

```python
import asyncio
from claude_agent_sdk import query, ClaudeAgentOptions, ResultMessage


async def main():
    options = ClaudeAgentOptions(
        mcp_servers={
            "shadowbook": {"command": "shadowbook", "args": ["mcp", "--max-order-notional", "500"]},
            # over HTTP instead:
            # "shadowbook": {"type": "http", "url": "http://127.0.0.1:3010/mcp",
            #                "headers": {"Authorization": f"Bearer {os.environ['SHADOWBOOK_MCP_TOKEN']}"}},
        },
        allowed_tools=["mcp__shadowbook__*"],
    )
    async for message in query(prompt="Buy $100 of ETH with a 2% stop", options=options):
        if isinstance(message, ResultMessage) and message.subtype == "success":
            print(message.result)


asyncio.run(main())
```

```typescript
import { query } from "@anthropic-ai/claude-agent-sdk";

for await (const message of query({
  prompt: "Buy $100 of ETH with a 2% stop",
  options: {
    mcpServers: {
      shadowbook: { command: "shadowbook", args: ["mcp", "--max-order-notional", "500"] },
      // over HTTP: shadowbook: { type: "http", url: "http://127.0.0.1:3010/mcp" },
    },
    allowedTools: ["mcp__shadowbook__*"],
  },
})) {
  if (message.type === "result" && message.subtype === "success") console.log(message.result);
}
```

## OpenAI Agents SDK

Install with `pip install openai-agents`.

```python
import asyncio
from agents import Agent, Runner
from agents.mcp import MCPServerStdio, MCPServerStreamableHttp


async def main():
    async with MCPServerStdio(
        name="shadowbook",
        params={"command": "shadowbook", "args": ["mcp", "--max-order-notional", "500"]},
        cache_tools_list=True,  # the tool list does not change while the server runs
    ) as shadowbook:
    # over HTTP instead:
    # async with MCPServerStreamableHttp(
    #     name="shadowbook",
    #     params={"url": "http://127.0.0.1:3010/mcp",
    #             "headers": {"Authorization": f"Bearer {os.environ['SHADOWBOOK_MCP_TOKEN']}"}},
    #     cache_tools_list=True,
    # ) as shadowbook:
        agent = Agent(
            name="trader",
            instructions="You paper-trade on Shadowbook. Write down why before every order.",
            mcp_servers=[shadowbook],
        )
        result = await Runner.run(agent, "Buy $100 of ETH with a 2% stop")
        print(result.final_output)


asyncio.run(main())
```

If two Shadowbook servers (for example two accounts) are attached to one agent, their tool names collide. Set `mcp_config={"include_server_in_tool_names": True}` on the `Agent` to prefix each tool with its server name.

## LangChain and LangGraph

LangChain now has MCP support built in, under `langchain.mcp` (beta, `pip install "langchain[mcp]"`, LangChain 1.4 or newer):

```python
from langchain.agents import create_agent
from langchain.mcp import MCPAdapter

CONFIG = {
    "mcpServers": {
        "shadowbook": {"command": "shadowbook", "args": ["mcp", "--max-order-notional", "500"]},
        # over HTTP instead: "shadowbook": {"url": "http://127.0.0.1:3010/mcp"},
    }
}


async def trader():
    async with MCPAdapter(CONFIG) as adapter:
        tools = await adapter.list_tools()
        agent = create_agent("claude-sonnet-5", tools)
        return await agent.ainvoke(
            {"messages": [{"role": "user", "content": "Buy $100 of ETH with a 2% stop"}]}
        )
```

`create_agent` builds a LangGraph agent, so this is also the LangGraph path.

The standalone `langchain-mcp-adapters` package was archived in favour of `langchain.mcp`. Existing code that uses it still connects:

```python
from langchain_mcp_adapters.client import MultiServerMCPClient

client = MultiServerMCPClient({
    "shadowbook": {"transport": "stdio", "command": "shadowbook", "args": ["mcp"]},
    # or: {"transport": "http", "url": "http://127.0.0.1:3010/mcp",
    #      "headers": {"Authorization": f"Bearer {os.environ['SHADOWBOOK_MCP_TOKEN']}"}},
})
tools = await client.get_tools()
```

## Cursor

Put this in `.cursor/mcp.json` in the project, or in `~/.cursor/mcp.json` for every project:

```json
{
  "mcpServers": {
    "shadowbook": {
      "command": "shadowbook",
      "args": ["mcp", "--max-order-notional", "500"]
    },
    "shadowbook-http": {
      "url": "http://127.0.0.1:3010/mcp",
      "headers": { "Authorization": "Bearer ${env:SHADOWBOOK_MCP_TOKEN}" }
    }
  }
}
```

## VS Code (Copilot agent mode)

Put this in `.vscode/mcp.json`. The key is `servers`, and VS Code prompts for the token once and stores it:

```json
{
  "inputs": [
    { "type": "promptString", "id": "shadowbook-token", "description": "Shadowbook MCP token", "password": true }
  ],
  "servers": {
    "shadowbook": {
      "type": "stdio",
      "command": "shadowbook",
      "args": ["mcp", "--max-order-notional", "500"]
    },
    "shadowbook-http": {
      "type": "http",
      "url": "http://127.0.0.1:3010/mcp",
      "headers": { "Authorization": "Bearer ${input:shadowbook-token}" }
    }
  }
}
```

VS Code's newer Copilot configurations can also read a workspace-root `.mcp.json` with a top-level `mcpServers` key. That key holds the same entries; leave out `inputs`, which `.mcp.json` does not support.

## Pushed updates

Over either transport the server supports `resources/subscribe` on `shadowbook://orders`, `fills`, `account` and `journal`. It sends `notifications/resources/updated` when a fill lands or an order changes state. Over HTTP these arrive on the session's GET stream (Server-Sent Events). How a framework surfaces notifications varies; the [MCP quickstart](mcp.md#pushed-updates-instead-of-polling) has the details.

## How this page was checked (2026-12-17)

Each snippet was compared with the framework's current official documentation. The MCP part of each was then run offline, against `shadowbook serve` on the bundled BTC recording, using packages already on the machine.

| Framework | Docs | Run |
|---|---|---|
| Claude Code CLI | [code.claude.com/docs/en/mcp](https://code.claude.com/docs/en/mcp) | Not run here |
| Claude Agent SDK | [code.claude.com/docs/en/agent-sdk/mcp](https://code.claude.com/docs/en/agent-sdk/mcp) | `claude-agent-sdk` 0.2.182 accepts the options for both transports. The `query()` call was not run, because it starts a model turn on a Claude account |
| OpenAI Agents SDK | [openai.github.io/openai-agents-python/mcp](https://openai.github.io/openai-agents-python/mcp/) | `openai-agents` 0.24.0 over stdio and Streamable HTTP, with the bearer header: 54 tools listed, `get_market` called, and an `Agent` with the server sees 54 tools. With `"headers": {"Shadowbook-Client": ...}`, `alice` and `bob` on one endpoint got two accounts, and `alice` reconnecting got hers back. `Runner.run` needs an OpenAI key and was not run |
| LangChain `langchain.mcp` | [docs.langchain.com/oss/python/langchain/mcp](https://docs.langchain.com/oss/python/langchain/mcp) | Not run: it needs `fastmcp` (the `langchain[mcp]` extra), which is not installed here |
| `langchain-mcp-adapters` | [README](https://github.com/langchain-ai/langchain-mcp-adapters) | 0.3.2, with MCP SDK 1.30: tools loaded over stdio and Streamable HTTP, and the `get_market` tool invoked |
| Cursor | Cursor MCP docs (cursor.com/docs/context/mcp, which now redirects to [docs.grok.com/build/agents-window/mcp](https://docs.grok.com/build/agents-window/mcp)) | Config only |
| VS Code | [MCP configuration reference](https://code.visualstudio.com/docs/agents/reference/mcp-configuration) | Config only |
| MCP Python SDK | [modelcontextprotocol/python-sdk](https://github.com/modelcontextprotocol/python-sdk) | 2.3.0 over stdio and Streamable HTTP, in all three of its connect modes: the `initialize` handshake (`mode="legacy"`), `auto` (probes `server/discover`), and `mode="2026-07-28"`. Auto stays on 2026-07-28 here. In each mode tools and prompts were listed and the account resource read, and a missing resource gave -32002 on the handshake and -32602 on 2026-07-28. An order filled. On 2026-07-28, `Client.listen()` received the acknowledgment and the fills update. 1.30.0 (handshake only) still connects, subscribes and gets the update on both transports. With a clients file, two per-client tokens (in an `httpx2.AsyncClient`'s headers) gave two accounts, each the same in all three modes; alice's token claiming `bob`, and no token at all, were refused |
