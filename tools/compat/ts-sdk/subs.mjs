import { SubscriptionClient, WebSocketTransport } from "@nktkas/hyperliquid";
const base = process.argv[2] ?? "http://localhost:3001";
const user = process.argv[3] ?? "0x" + "11".repeat(20);
const t = new WebSocketTransport({ isTestnet: true, url: base.replace("https", "wss").replace("http", "ws") + "/ws", timeout: 5000 });
const s = new SubscriptionClient({ transport: t });
const got = {};
const cases = {
  allMids: [{}], l2Book: [{ coin: "BTC" }], trades: [{ coin: "BTC" }], bbo: [{ coin: "BTC" }],
  candle: [{ coin: "BTC", interval: "1m" }], activeAssetCtx: [{ coin: "BTC" }], activeSpotAssetCtx: [{ coin: "@107" }],
  activeAssetData: [{ coin: "BTC", user }], assetCtxs: [{}], spotAssetCtxs: [{}], allDexsAssetCtxs: [{}], fastAssetCtxs: [{}],
  clearinghouseState: [{ user }], allDexsClearinghouseState: [{ user }], spotState: [{ user }], openOrders: [{ user }],
  orderUpdates: [{ user }], userEvents: [{ user }], userFills: [{ user }], userFundings: [{ user }],
  userNonFundingLedgerUpdates: [{ user }], userHistoricalOrders: [{ user }], userTwapHistory: [{ user }],
  userTwapSliceFills: [{ user }], twapStates: [{ user }], notification: [{ user }], webData3: [{ user }],
  outcomeMetaUpdates: [{}],
};
for (const [name, [params]] of Object.entries(cases)) {
  try {
    const cb = (d) => { got[name] = (got[name] ?? 0) + 1; };
    const noParams = ["spotAssetCtxs", "allDexsAssetCtxs", "fastAssetCtxs", "outcomeMetaUpdates"];
    if (noParams.includes(name)) await s[name](cb);
    else await s[name](params, cb);
    got[name] ??= 0;
  } catch (e) { got[name] = "REJECTED: " + String(e?.message ?? e).slice(0, 160); }
}
await new Promise(r => setTimeout(r, 6000));
for (const [k, v] of Object.entries(got)) console.log(k.padEnd(30), v);
t.close(); process.exit(0);
