// Run from tools/json-render-tui. Regenerate deliberately with --update.
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { readFileSync, writeFileSync } from "node:fs";
import assert from "node:assert/strict";
import vm from "node:vm";
import "./market.mjs";

const cases = ["overview", "book", "fills", "accounts", "leaderboard", "detail", "health", "customize", "help"];
async function frame(tab, keys = "", env = {}) {
  const { stdout } = await promisify(execFile)(process.execPath, ["--import", "./test/market.mjs", "app.ts", "--headless", tab], {
    env: {
      ...process.env, TZ: "UTC", LANG: "en_US.UTF-8", SB_USER: "", SB_COINS: "BTC", SB_COIN: "BTC", COLS: "176", ROWS: "44", KEYS: keys,
      SB_WINDOW: "allTime", SB_SORT: "pnl", FIXTURE_BOTS: "0", FIXTURE_LOCKED: "0", FIXTURE_OLD: "0", ...env,
    },
  });
  assert.match(stdout, /SHADOWBOOK/);
  assert.doesNotMatch(stdout, /Waiting for the Shadowbook server/);
  return stdout.trimEnd() + "\n";
}
/** The ranked rows of a Leaderboard frame, as display names or short addresses. */
const ranks = (output) => [...output.matchAll(/^ +(\d+) [ ●] (\S+)/gm)].map((m) => `${m[1]} ${m[2]}`);

await Promise.all(cases.map(async tab => {
  const output = await frame(tab);
  if (tab === "accounts") assert.match(output, /-2\.27/);
  if (tab === "overview") assert.match(output, /▒+┃▒+/);
  if (tab === "leaderboard") assert.deepEqual(ranks(output), ["1 momentum-bot", "2 mm-agent-7", "3 0xabababababababababababab", "4 llm-swing"]);
  if (tab === "detail") {
    assert.match(output, /IN CHALLENGE/);
    assert.match(output, /ETH +0\.5 +2510\.4 +\+7\.30/); // a position on a coin the other tabs are not showing
    assert.match(output, /ETH +sell +0\.5 +2450\.0 +Stop Market/);
    assert.match(output, /Rank of 4 by PnL/);
  }
  if (tab === "health") assert.match(output, /http errors 0% \(0 sent\)/);
  const path = new URL(`./${tab}.txt`, import.meta.url);
  if (process.argv.includes("--update")) writeFileSync(path, output);
  else assert.equal(output, readFileSync(path, "utf8"), tab);
}));
for (const [keys, tab] of [["right", "book"], ["right,right,left", "book"]]) {
  const actual = await frame("overview", keys);
  const expected = readFileSync(new URL(`./${tab}.txt`, import.meta.url), "utf8");
  assert.equal(actual, expected);
}

// The leaderboard re-ranks without a request: every row carries every window and sort key.
const [byVolume, byDay, monthByKeys, month, roiByKeys, roi] = await Promise.all([
  frame("leaderboard", "", { SB_SORT: "vlm" }),
  frame("leaderboard", "", { SB_WINDOW: "day" }),
  frame("leaderboard", "tab,left"),
  frame("leaderboard", "", { SB_WINDOW: "month" }),
  frame("leaderboard", "tab,tab,right"),
  frame("leaderboard", "", { SB_SORT: "roi" }),
]);
assert.deepEqual(ranks(byVolume).map((r) => r.split(" ")[1]), ["mm-agent-7", "momentum-bot", "llm-swing", "0xabababababababababababab"]);
assert.deepEqual(ranks(byDay).map((r) => r.split(" ")[1]), ["mm-agent-7", "0xabababababababababababab", "momentum-bot", "llm-swing"]);
assert.match(byDay, /Total PnL this day/);
assert.equal(monthByKeys, month);
assert.equal(roiByKeys, roi);

// Many bots: the table scrolls, the chart beside it shows the best and the worst, and picking a
// row moves the whole dashboard to that account.
const [crowd, picked, locked, old] = await Promise.all([
  frame("leaderboard", "", { FIXTURE_BOTS: "60" }),
  frame("leaderboard", "tab,tab,tab,up,up,enter", { FIXTURE_BOTS: "60" }),
  frame("detail", "", { FIXTURE_LOCKED: "1" }),
  frame("leaderboard", "", { FIXTURE_OLD: "1" }),
]);
assert.match(crowd, /Accounts on this server/);
assert.match(crowd, /best 11 and worst 11 of 64/);
assert.match(crowd, /llm-swing +█+│/); // the worst, with its loss bar left of zero
const account = picked.split("\n")[0].match(/account (0x\S+)/)[1];
assert.notEqual(account, "0xababab…abab");
assert.match(picked, new RegExp(`^ +\\d+ ● \\S+ ${account.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}`, "m"));
assert.match(locked, /LOCKED · reduce-only/);
assert.match(locked, /max daily loss 500\.0 breached/);
assert.match(locked, /602\.27 of 500\.00/);
assert.match(old, /this server has no \/shadowbook\/leaderboard/);
assert.deepEqual(ranks(old).map((r) => r.split(" ")[1].slice(0, 4)), ["0x11", "0x22", "0xab", "0x33"]); // by session PnL

// Exercise the actual embedded web client with the same replies and a tiny DOM.
const nodes = new Map();
const graphics = new Proxy({}, { get: () => () => {} });
const document = { getElementById(id) {
  if (!nodes.has(id)) nodes.set(id, { style: {}, dataset: { h: "100" }, clientWidth: 400, getContext: () => graphics });
  return nodes.get(id);
} };
const html = readFileSync(new URL("../../demo/dashboard/index.html", import.meta.url), "utf8");
const script = html.split("<script>")[1].split("</script>")[0];
const context = { fetch, document, URLSearchParams, location: { search: "?user=0x" + "ab".repeat(20) },
  console, devicePixelRatio: 1, setInterval() {}, addEventListener() {} };
await vm.runInNewContext(script.replace("tick(); setInterval", "const initialTick = tick(); setInterval") + "\ninitialTick", context);
assert.equal(nodes.get("pnl").textContent, "-2.2700 USDC");
assert.match(nodes.get("olist").innerHTML, /0\.2500 – 0\.8000/);
console.log("Nine tabs, keyboard paths, leaderboard orderings, many bots, a locked challenge, an older server and the web dashboard passed.");
