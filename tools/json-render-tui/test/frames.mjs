// Run from tools/json-render-tui. Regenerate deliberately with --update.
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { readFileSync, writeFileSync } from "node:fs";
import assert from "node:assert/strict";
import vm from "node:vm";
import "./market.mjs";

const cases = ["overview", "book", "fills", "accounts", "health", "customize", "help"];
async function frame(tab, keys = "") {
  const { stdout } = await promisify(execFile)(process.execPath, ["--import", "./test/market.mjs", "app.ts", "--headless", tab], {
    env: { ...process.env, TZ: "UTC", LANG: "en_US.UTF-8", SB_USER: "", SB_COINS: "BTC", SB_COIN: "BTC", COLS: "176", ROWS: "44", KEYS: keys },
  });
  assert.match(stdout, /SHADOWBOOK/);
  assert.doesNotMatch(stdout, /Waiting for the Shadowbook server/);
  return stdout.trimEnd() + "\n";
}

await Promise.all(cases.map(async tab => {
  const output = await frame(tab);
  if (tab === "accounts") assert.match(output, /-2\.27/);
  if (tab === "overview") assert.match(output, /▒+┃▒+/);
  const path = new URL(`./${tab}.txt`, import.meta.url);
  if (process.argv.includes("--update")) writeFileSync(path, output);
  else assert.equal(output, readFileSync(path, "utf8"), tab);
}));
for (const [keys, tab] of [["right", "book"], ["right,right,left", "book"]]) {
  const actual = await frame("overview", keys);
  const expected = readFileSync(new URL(`./${tab}.txt`, import.meta.url), "utf8");
  // The spread history counter includes one refresh per keypress.
  assert.equal(actual.replace(/last \d+s/g, "last 3s"), expected);
}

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
console.log("Seven tabs, two keyboard paths and the web dashboard passed.");
