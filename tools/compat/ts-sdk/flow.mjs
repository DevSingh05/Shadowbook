// @nktkas/hyperliquid against Shadowbook: HTTP and websocket transports, trading, subscriptions.
import { ExchangeClient, HttpTransport, InfoClient, SubscriptionClient, WebSocketTransport } from "@nktkas/hyperliquid";
import { generatePrivateKey, privateKeyToAccount } from "viem/accounts";

const base = process.argv[2] ?? "http://localhost:3001";
const wsUrl = base.replace("http", "ws") + "/ws";
let ok = 0; const fail = [];
const step = (name, cond, info) => { if (cond) { ok++; console.log("OK  ", name); } else { fail.push(name); console.log("FAIL", name, JSON.stringify(info)?.slice(0, 400)); } };
const tryStep = async (name, fn) => { try { await fn(); } catch (e) { fail.push(name); console.log("FAIL", name, String(e?.message ?? e).slice(0, 400), e?.cause ? String(e.cause).slice(0,200) : ""); } };

const wallet = privateKeyToAccount(generatePrivateKey());
const user = wallet.address;
const http = new HttpTransport({ isTestnet: true, apiUrl: base });
const info = new InfoClient({ transport: http });
const ex = new ExchangeClient({ transport: http, wallet });
const wsT = new WebSocketTransport({ isTestnet: true, url: wsUrl });
const subs = new SubscriptionClient({ transport: wsT });
const wsInfo = new InfoClient({ transport: wsT });
const wsEx = new ExchangeClient({ transport: wsT, wallet });

let mid, btc;
await tryStep("meta + allMids", async () => {
  const meta = await info.meta(); btc = meta.universe.findIndex(a => a.name === "BTC");
  mid = Number((await info.allMids())["BTC"]);
  step("meta + allMids", btc >= 0 && mid > 0, { btc, mid });
});
const px = f => String(Math.round(mid * f));
const seen = new Set();
await tryStep("subscriptions", async () => {
  await subs.l2Book({ coin: "BTC" }, () => seen.add("l2Book"));
  await subs.trades({ coin: "BTC" }, () => seen.add("trades"));
  await subs.orderUpdates({ user }, () => seen.add("orderUpdates"));
  await subs.userFills({ user }, () => seen.add("userFills"));
  await subs.openOrders({ user }, () => seen.add("openOrders"));
  await subs.clearinghouseState({ user }, () => seen.add("clearinghouseState"));
  await subs.webData3({ user }, () => seen.add("webData3"));
  step("subscriptions confirmed", true);
});
await tryStep("clearinghouseState", async () => {
  const st = await info.clearinghouseState({ user });
  step("clearinghouseState funded", Number(st.marginSummary.accountValue) > 0, st.marginSummary);
});
let oid;
await tryStep("order GTC", async () => {
  const r = await ex.order({ orders: [{ a: btc, b: true, p: px(0.95), s: "0.001", r: false, t: { limit: { tif: "Gtc" } } }], grouping: "na" });
  oid = r.response.data.statuses[0].resting?.oid;
  step("order GTC rests", oid !== undefined, r);
});
await tryStep("modify", async () => {
  const r = await ex.modify({ oid, order: { a: btc, b: true, p: px(0.94), s: "0.002", r: false, t: { limit: { tif: "Gtc" } } } });
  step("modify", r.status === "ok", r);
  const open = await info.openOrders({ user });
  oid = open[0]?.oid;
  step("modify took effect", open.length === 1 && open[0].sz === "0.002", open);
});
await tryStep("frontendOpenOrders", async () => {
  const open = await info.frontendOpenOrders({ user });
  step("frontendOpenOrders", open.length === 1, open);
});
await tryStep("cancel", async () => {
  const r = await ex.cancel({ cancels: [{ a: btc, o: oid }] });
  step("cancel", r.response.data.statuses[0] === "success", r);
});
const cloid = "0x" + [...crypto.getRandomValues(new Uint8Array(16))].map(b => b.toString(16).padStart(2, "0")).join("");
await tryStep("cloid", async () => {
  await ex.order({ orders: [{ a: btc, b: true, p: px(0.95), s: "0.001", r: false, t: { limit: { tif: "Gtc" } }, c: cloid }], grouping: "na" });
  const st = await info.orderStatus({ user, oid: cloid });
  step("orderStatus by cloid", st.status === "order", st);
  const r = await ex.cancelByCloid({ cancels: [{ asset: btc, cloid }] });
  step("cancelByCloid", r.response.data.statuses[0] === "success", r);
});
await tryStep("scheduleCancel", async () => {
  const r = await ex.scheduleCancel({ time: Date.now() + 60_000 });
  step("scheduleCancel", r.status === "ok", r);
  await ex.scheduleCancel({});
});
await tryStep("updateLeverage", async () => {
  const r = await ex.updateLeverage({ asset: btc, isCross: true, leverage: 5 });
  step("updateLeverage", r.status === "ok", r);
});
await tryStep("IOC over websocket post", async () => {
  const r = await wsEx.order({ orders: [{ a: btc, b: true, p: px(1.05), s: "0.001", r: false, t: { limit: { tif: "Ioc" } } }], grouping: "na" });
  step("IOC buy over websocket post fills", r.response.data.statuses[0].filled !== undefined, r);
});
await tryStep("info over websocket post", async () => {
  const st = await wsInfo.clearinghouseState({ user });
  step("clearinghouseState over websocket post", st.assetPositions.length === 1, st.assetPositions);
});
await tryStep("close", async () => {
  const r = await ex.order({ orders: [{ a: btc, b: false, p: px(0.95), s: "0", r: true, t: { limit: { tif: "Ioc" } } }], grouping: "na" });
  step("reduce-only IOC size 0 closes", r.response.data.statuses[0].filled !== undefined, r);
});
await tryStep("fills + history", async () => {
  const fills = await info.userFills({ user });
  // One fill per book level an order takes: the IOC buy can walk two levels, so count orders.
  const oids = new Set(fills.map(f => f.oid));
  const bought = fills.filter(f => f.side === "B").reduce((a, f) => a + Number(f.sz), 0);
  step("userFills", oids.size === 2 && Math.abs(bought - 0.001) < 1e-9, fills.map(f => [f.oid, f.px, f.sz]));
  const hist = await info.historicalOrders({ user });
  step("historicalOrders", hist.length >= 4, hist.length);
  const rl = await info.userRateLimit({ user });
  step("userRateLimit", rl.nRequestsUsed > 0, rl);
  const fees = await info.userFees({ user });
  step("userFees", fees.userAddRate !== undefined, Object.keys(fees));
  const portfolio = await info.portfolio({ user });
  step("portfolio", Array.isArray(portfolio), portfolio);
});
await tryStep("usdClassTransfer", async () => {
  const r = await ex.usdClassTransfer({ amount: "1", toPerp: false });
  step("usdClassTransfer (user-signed)", r.status === "ok", r);
  const spot = await info.spotClearinghouseState({ user });
  step("spot balance after transfer", spot.balances.some(b => b.coin === "USDC" && Number(b.total) >= 1), spot);
});
await tryStep("approveAgent", async () => {
  const agent = privateKeyToAccount(generatePrivateKey());
  const r = await ex.approveAgent({ agentAddress: agent.address, agentName: "bot" });
  step("approveAgent", r.status === "ok", r);
  const agentEx = new ExchangeClient({ transport: http, wallet: agent });
  const o = await agentEx.order({ orders: [{ a: btc, b: true, p: px(0.95), s: "0.001", r: false, t: { limit: { tif: "Gtc" } } }], grouping: "na" });
  step("agent order lands on master", (await info.openOrders({ user })).length === 1, o);
  await ex.cancel({ cancels: [{ a: btc, o: o.response.data.statuses[0].resting.oid }] });
});
await new Promise(r => setTimeout(r, 2000));
for (const ch of ["l2Book", "trades", "orderUpdates", "userFills", "openOrders", "clearinghouseState", "webData3"]) step(`ws ${ch} event parsed`, seen.has(ch), [...seen]);
console.log(`\n${ok}/${ok + fail.length} steps OK`);
wsT.close();
process.exit(fail.length ? 1 : 0);
