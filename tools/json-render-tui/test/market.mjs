// Same clock, prices and funded account for every frame. No network requests.
import { readFileSync } from "node:fs";

const book = JSON.parse(readFileSync(new URL("../../../fixtures/info/l2Book.response.json", import.meta.url)));
const address = "0x" + "ab".repeat(20);
const accountValue = "89997.73";
const account = { address, accountValue, netDeposits: "80000", pnl: "-2.27", positions: 0, openOrders: 1, fills: 1 };
const order = { oid: 42, coin: "BTC", orderType: "Limit", side: "B", sz: "0.01", limitPx: book.levels[0][0].px };
const queue = { ahead: "0.5", level_sz: "1.10865", ahead_lo: "0.25", ahead_hi: "0.8" };
const fill = { ...order, oid: 41, time: book.time, px: order.limitPx, dir: "Close Short", fee: "0.27", closedPnl: "-2", crossed: true };
const replies = {
  health: { feed: { mode: "replay", coins: ["BTC"] }, feedEnded: true, engine: { accounts: 1, timeMs: book.time } },
  accounts: [account], recordings: { sessions: [] }, chaos: {}, queue: [{ oid: order.oid, queue }],
  l2Book: book, userFills: [fill], frontendOpenOrders: [order],
  clearinghouseState: { marginSummary: { accountValue, totalMarginUsed: "0" }, assetPositions: [], withdrawable: accountValue },
};
Date.now = () => book.time + 1000;
globalThis.fetch = async (url, init) => {
  const key = init?.body ? JSON.parse(init.body).type : url.split("/").at(-1);
  if (!(key in replies)) throw Error("unexpected request " + key);
  return Response.json(replies[key]);
};
