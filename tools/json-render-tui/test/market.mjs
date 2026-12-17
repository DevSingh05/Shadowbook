// Same clock, prices and funded account for every frame. No network requests.
import { readFileSync } from "node:fs";

const book = JSON.parse(readFileSync(new URL("../../../fixtures/info/l2Book.response.json", import.meta.url)));
const address = "0x" + "ab".repeat(20);
const accountValue = "89997.73";
const account = { address, accountValue, netDeposits: "80000", pnl: "-2.27", positions: 1, openOrders: 2, fills: 1, agents: ["0x" + "cd".repeat(20)] };
const order = { oid: 42, coin: "BTC", orderType: "Limit", side: "B", sz: "0.01", limitPx: book.levels[0][0].px };
// A stop on another coin: the per-coin tabs leave it out, Account detail lists it.
const stop = { oid: 43, coin: "ETH", orderType: "Stop Market", side: "A", sz: "0.5", limitPx: "2400.0", triggerPx: "2450.0", isTrigger: true };
const queue = { ahead: "0.5", level_sz: "1.10865", ahead_lo: "0.25", ahead_hi: "0.8" };
const fill = { ...order, oid: 41, time: book.time, px: order.limitPx, dir: "Close Short", fee: "0.27", closedPnl: "-2", crossed: true };
const ethPosition = {
  coin: "ETH", szi: "0.5", entryPx: "2510.4", positionValue: "1262.5", unrealizedPnl: "7.30", returnOnEquity: "0.058",
  liquidationPx: "1702.2", leverage: { type: "cross", value: 10 }, cumFunding: { sinceOpen: "0.0" },
};

// Other bots on the same server, for the leaderboard. Each window ranks them differently.
const perfs = (rows) => ["day", "week", "month", "allTime"].map((w, i) => [w, { pnl: rows[i][0], roi: rows[i][1], vlm: rows[i][2] }]);
const bot = (n, name, value, rows, positions = 1) => ({
  row: { ethAddress: "0x" + String(n).repeat(40), accountValue: value, windowPerformances: perfs(rows), prize: 0, displayName: name },
  account: { address: "0x" + String(n).repeat(40), accountValue: value, netDeposits: "100000", pnl: rows[3][0], positions, openOrders: 2, fills: 40 },
});
const bots = [
  bot(1, "momentum-bot", "103250.5", [["-120.0", "-0.0011", "84000.0"], ["950.25", "0.0093", "410000.0"], ["3250.5", "0.0325", "1250000.0"], ["3250.5", "0.0325", "1250000.0"]]),
  bot(2, "mm-agent-7", "100890.12", [["310.4", "0.0031", "2900000.0"], ["700.0", "0.007", "9100000.0"], ["890.12", "0.0089", "12400000.0"], ["890.12", "0.0089", "12400000.0"]]),
  bot(3, "llm-swing", "96100.0", [["-850.0", "-0.0088", "15000.0"], ["-2100.0", "-0.0214", "60000.0"], ["-3900.0", "-0.039", "180000.0"], ["-3900.0", "-0.039", "180000.0"]], 0),
];
// FIXTURE_BOTS=n: n more bots, for a server running many.
for (let i = 0; i < Number(process.env.FIXTURE_BOTS ?? 0); i++) {
  const pnl = ((i * 7919) % 2000) - 1000 + i / 100, addr = "0x" + ("c" + i.toString(16).padStart(3, "0")).padEnd(40, "0");
  bots.push({
    row: { ethAddress: addr, accountValue: (100000 + pnl).toFixed(2), prize: 0, displayName: `bot-${i}`,
      windowPerformances: perfs(Array(4).fill([pnl.toFixed(2), (pnl / 100000).toFixed(6), String(1000 * i)])) },
    account: { address: addr, accountValue: (100000 + pnl).toFixed(2), netDeposits: "100000", pnl: pnl.toFixed(2), positions: 0, openOrders: 0, fills: i },
  });
}
const mine = { ethAddress: address, accountValue, windowPerformances: perfs(Array(4).fill(["-2.27", "-0.0000252218", "591.22"])), prize: 0, displayName: null };

// Equity sampled every 15 minutes for six hours, then the current value.
const start = book.time - 6 * 3_600_000;
const curve = Array.from({ length: 25 }, (_, i) => [start + i * 900_000, 90000 + 40 * Math.sin(i / 3)]);
curve.push([book.time, Number(accountValue)]);
const history = {
  accountValueHistory: curve.map(([t, v]) => [t, v.toFixed(2)]),
  pnlHistory: curve.map(([t, v]) => [t, (v - 90000).toFixed(2)]),
  vlm: "591.22",
};
const portfolio = ["day", "week", "month", "allTime", "perpDay", "perpWeek", "perpMonth", "perpAllTime"].map((p) => [p, history]);

// FIXTURE_LOCKED=1: the account broke its max daily loss.
const locked = process.env.FIXTURE_LOCKED === "1";
const rules = {
  address,
  rules: { maxDailyLoss: "500.0", maxDrawdown: "1000.0", profitTarget: "800.0" },
  status: {
    setAt: start, equity: accountValue, startEquity: "90000.0", dayStartEquity: locked ? "90600.0" : "90000.0", peakEquity: "90040.0",
    pnl: "-2.27", dailyLoss: locked ? "602.27" : "2.27", drawdown: "42.27", locked, targetReached: false, targetReachedAt: null,
    breach: locked
      ? { rule: "maxDailyLoss", limit: "500.0", loss: "602.27", equity: accountValue, time: book.time, message: "max daily loss 500.0 breached: lost 602.27 since the day started" }
      : null,
  },
};

const replies = {
  health: { feed: { mode: "replay", coins: ["BTC"] }, feedEnded: true, engine: { accounts: 4, timeMs: book.time } },
  accounts: [...bots.map((b) => b.account), account], recordings: { sessions: [] }, chaos: {}, queue: [{ oid: order.oid, queue }],
  leaderboard: { leaderboardRows: [bots[0].row, bots[1].row, mine, ...bots.slice(2).map((b) => b.row)] }, rules, portfolio,
  l2Book: book, userFills: [fill], frontendOpenOrders: [order, stop],
  clearinghouseState: { marginSummary: { accountValue, totalMarginUsed: "126.25" }, assetPositions: [{ type: "oneWay", position: ethPosition }], withdrawable: "89871.48" },
};
Date.now = () => book.time + 1000;
globalThis.fetch = async (url, init) => {
  const key = init?.body ? JSON.parse(init.body).type : url.split("?")[0].split("/").at(-1);
  // FIXTURE_OLD=1: a server from before the leaderboard and challenge rules.
  if (process.env.FIXTURE_OLD === "1" && (key === "leaderboard" || key === "rules")) return new Response("Not Found", { status: 404 });
  if (!(key in replies)) throw Error("unexpected request " + key);
  return Response.json(replies[key]);
};
