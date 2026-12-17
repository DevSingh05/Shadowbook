// Shadowbook terminal dashboard built with @json-render/tui.
//
// Every second it reads a running Shadowbook server and rebuilds a JSON spec that
// json-render draws: big pixel numbers, gradient charts, heat strips, a tinted order
// book ladder, and buttons that call Shadowbook's admin API.
//
//   node app.ts                        # server at http://127.0.0.1:3001
//   SB_URL=http://host:port node app.ts
//   SB_USER=0x... node app.ts          # start on this account
//   node app.ts --headless [tab]       # print one frame without a terminal
//
// Keys: Tab / Shift+Tab move focus, arrows switch tabs and rows, Space or Enter presses, Ctrl+C quits.
import { createTestTui, runTui } from "@json-render/tui";

const API = process.env.SB_URL ?? "http://127.0.0.1:3001";
const COINS = (process.env.SB_COINS ?? "BTC,ETH,SOL").split(",").map((c) => c.trim().toUpperCase()).filter(Boolean);
let COIN = COINS[0]; // the coin on screen; set from the /coin state on every draw
let PXD = 0; // price decimals of that coin, read from its book
const pxf = (v: unknown, extra = 0) => num(v, PXD + extra);

type Json = any;
/** Fetches JSON, retrying failed or empty replies: with chaos on, the server fails some requests on purpose. */
async function call(path: string, init?: RequestInit): Promise<Json> {
  let err: unknown;
  for (let i = 0; i < 5; i++) {
    try {
      const r = await fetch(`${API}${path}`, init);
      const body = r.ok ? await r.json() : null;
      if (body !== null) return body;
      err = new Error(`HTTP ${r.status} from ${path}`);
    } catch (e) {
      err = e;
    }
  }
  throw err;
}
const post = (path: string, body: Json) => call(path, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
const get = (path: string) => call(path);
/** One attempt, no retries: for optional routes. */
const once = (path: string): Promise<Json> => fetch(`${API}${path}`).then((r) => (r.ok ? r.json() : Promise.reject(new Error(`HTTP ${r.status}`))));
let queueRoute = true;
const info = (body: Json) => post("/info", body);
/** Routes this server answered 404 to: an older server. They are not asked again. */
const missing = new Set<string>();
/** A route that may not exist: null when it is missing or keeps failing (chaos), with retries. */
async function optional(name: string, path: string): Promise<Json> {
  if (missing.has(name)) return null;
  try {
    return await call(path);
  } catch (e) {
    if (String(e).includes("HTTP 404")) missing.add(name);
    return null;
  }
}

const num = (v: unknown, d = 2) =>
  v == null || isNaN(Number(v)) ? "–" : Number(v).toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d });
const signed = (v: number, d = 4) => (isNaN(v) ? "–" : `${v >= 0 ? "+" : ""}${num(v, d)}`);
const pct = (v: unknown) => `${num(Number(v ?? 0) * 100, 0)}%`;
const short = (a?: string) => (a ? `${a.slice(0, 8)}…${a.slice(-4)}` : "none");
const clamp = (v: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, v));

// ---------------------------------------------------------------- colour

const P = {
  bg: "#07080c", line: "#171a25", text: "#e9e9ef", mute: "#6f7488", bid: "#2fe6a0", ask: "#ff5577", blue: "#7fa8ff",
  amber: "#ffb53d", mint: "#8fe3c8", pink: "#ff8fb1", violet: "#b48cff", cream: "#fff3df", alert: "#c4553f",
};
let BG = P.bg; // the page background; the Health tab turns it red while chaos is on
const mix = (a: string, b: string, t: number) => {
  const pa = parseInt(a.slice(1), 16), pb = parseInt(b.slice(1), 16);
  const ch = (s: number) => Math.round(((pa >> s) & 255) * (1 - t) + ((pb >> s) & 255) * t);
  return "#" + ((ch(16) << 16) | (ch(8) << 8) | ch(0)).toString(16).padStart(6, "0");
};
const pnlColor = (v: number) => (v > 0 ? P.bid : v < 0 ? P.ask : P.text);

const THEME = {
  primary: { fg: P.blue, bold: true }, success: { fg: P.bid, bold: true }, destructive: { fg: P.ask, bold: true },
  muted: { fg: P.mute }, highlight: { fg: P.bg, bg: P.amber, bold: true }, selected: { fg: P.cream, bold: true },
  code: { fg: P.amber }, link: { fg: P.blue, underline: true }, heading: { fg: P.cream, bold: true },
  border: { fg: "#2a2f42" }, match: { fg: P.bg, bg: P.amber },
};

// ---------------------------------------------------------------- spec builder

type El = { type: string; props: Json; children: string[]; on?: Json };
let E: Record<string, El> = {};
let seq = 0;
const add = (el: El, id?: string) => {
  const key = id ?? `e${seq++}`;
  E[key] = el;
  return key;
};
const t = (content: Json, o: Json = {}, id?: string) =>
  add({ type: "Text", props: { content, wrap: false, fg: P.text, bg: BG, ...o }, children: [] }, id);
const vs = (children: string[], o: Json = {}, id?: string) => add({ type: "Stack", props: { direction: "vertical", gap: 0, ...o }, children }, id);
const hs = (children: string[], o: Json = {}, id?: string) => add({ type: "Stack", props: { direction: "horizontal", gap: 0, ...o }, children }, id);
const gap = (n = 1) => t("", { size: n });
/**
 * A canvas of coloured half-cell pixels. A cell with only one of its two pixels drawn would show
 * the terminal's own background in the other half, so those halves are filled with the page colour.
 */
function canvas(shapes: Json[], rows: number, o: Json = {}) {
  const h = rows * 2, w = Math.max(1, ...shapes.map((sh) => sh.x + sh.width));
  const on = new Uint8Array(w * h);
  for (const sh of shapes)
    for (let y = Math.max(0, sh.y); y < Math.min(h, sh.y + sh.height); y++) on.fill(1, y * w + Math.max(0, sh.x), y * w + Math.min(w, sh.x + sh.width));
  const seal: Json[] = [];
  for (let y = 0; y < h; y++) {
    const other = y ^ 1;
    let start = -1;
    for (let x = 0; x <= w; x++) {
      const need = x < w && !on[y * w + x] && on[other * w + x] === 1;
      if (need && start < 0) start = x;
      if (!need && start >= 0) {
        seal.push({ kind: "rect", x: start, y, width: x - start, height: 1, color: BG });
        start = -1;
      }
    }
  }
  return add({ type: "Canvas", props: { mode: "blocks", shapes: [...seal, ...shapes], size: rows, ...o }, children: [] });
}
/** Paragraphs on the page background: "# " starts a heading, "- " a bullet. Lines wrap to `w`. */
const prose = (lines: string[], w: number) =>
  lines.flatMap((line) => {
    if (line.startsWith("# ")) return [gap(), t(line.slice(2), { bold: true, fg: P.cream, size: 1 })];
    const words = line.split(" "), out: string[] = [];
    let cur = "";
    for (const word of words) {
      if (cur && cur.length + word.length + 1 > w) { out.push(cur); cur = line.startsWith("- ") ? "  " + word : word; }
      else cur = cur ? cur + " " + word : word;
    }
    out.push(cur);
    return out.map((x) => t(x, { fg: mix(P.text, BG, 0.2), size: 1 }));
  });
const button = (id: string, label: string, action: string, params: Json = {}, tone = "primary") =>
  add({ type: "Button", props: { label, tone }, on: { press: { action, params } }, children: [] }, id);
/** A section heading: bold title, muted note. */
const title = (a: string, b = "", color = P.cream) => hs([t(a + "  ", { bold: true, fg: color, size: a.length + 2 }), t(b, { fg: P.mute })], { size: 1 });

// ---------------------------------------------------------------- pixel font

const FONT: Record<string, string[]> = {
  "0": ["111", "101", "101", "101", "111"], "1": ["010", "110", "010", "010", "111"], "2": ["111", "001", "111", "100", "111"],
  "3": ["111", "001", "111", "001", "111"], "4": ["101", "101", "111", "001", "001"], "5": ["111", "100", "111", "001", "111"],
  "6": ["111", "100", "111", "101", "111"], "7": ["111", "001", "001", "001", "001"], "8": ["111", "101", "111", "101", "111"],
  "9": ["111", "101", "111", "001", "111"], ",": ["0", "0", "0", "0", "1", "1"], ".": ["0", "0", "0", "0", "1"],
  "-": ["000", "000", "111", "000", "000"], "+": ["000", "010", "111", "010", "000"], "%": ["101", "001", "010", "100", "101"],
  " ": ["0", "0", "0", "0", "0"], "–": ["000", "000", "111", "000", "000"],
};
const bigWidth = (s: string, sx: number) => [...s].reduce((w, c) => w + (FONT[c]?.[0].length ?? 1) * sx + 1, 0);
/** Text as rows of block characters: every font pixel is `sx` cells wide and `sy` half-cells tall. */
function bigRows(s: string, sx: number, sy = 1): string[] {
  const out: string[] = [];
  const px = (g: string[], row: number, c: number) => g[Math.floor(row / sy)]?.[c] === "1";
  for (let r = 0; r < 3 * sy; r++) {
    let line = "";
    for (const c of s) {
      const g = FONT[c] ?? FONT[" "];
      for (let x = 0; x < g[0].length; x++) {
        const top = px(g, 2 * r, x), bot = px(g, 2 * r + 1, x);
        line += (top && bot ? "█" : top ? "▀" : bot ? "▄" : " ").repeat(sx);
      }
      line += " ";
    }
    out.push(line);
  }
  return out;
}
const big = (s: string, color: string, sx: number, sy = 1) => vs(bigRows(s, sx, sy).map((l) => t(l, { fg: color, size: 1 })), { size: 3 * sy });

// ---------------------------------------------------------------- charts

const resample = (v: number[], w: number) =>
  v.length < 2 ? Array(w).fill(v[0] ?? 0) : Array.from({ length: w }, (_, x) => v[Math.round((x * (v.length - 1)) / Math.max(1, w - 1))]);

/** A filled area chart made of text rows, brightest at the top. */
function area(values: number[], width: number, rows: number, color: string) {
  const v = resample(values, width);
  const lo = Math.min(...v), hi = Math.max(...v);
  const h = v.map((x) => Math.round((hi === lo ? 0.5 : 0.12 + 0.88 * ((x - lo) / (hi - lo))) * rows * 8));
  return vs(
    Array.from({ length: rows }, (_, r) => {
      const base = (rows - 1 - r) * 8;
      return t(h.map((x) => " ▁▂▃▄▅▆▇█"[clamp(x - base, 0, 8)]).join(""), { fg: mix(color, BG, 0.1 + 0.62 * (r / Math.max(1, rows - 1))), size: 1 });
    }),
    { size: rows },
  );
}

/** Canvas shapes for a gradient-filled area under `ys` (pixel rows from the top), with a bright line on top. */
function areaShapes(ys: number[], h: number, color: string) {
  const shapes: Json[] = [];
  for (let y = 0; y < h; y++) {
    const c = mix(color, BG, 0.5 + 0.45 * (y / h));
    let start = -1;
    for (let x = 0; x <= ys.length; x++) {
      const inside = x < ys.length && ys[x] < y;
      if (inside && start < 0) start = x;
      if (!inside && start >= 0) {
        shapes.push({ kind: "rect", x: start, y, width: x - start, height: 1, color: c });
        start = -1;
      }
    }
  }
  for (let x = 0; x < ys.length; ) {
    const prev = x ? ys[x - 1] : ys[x];
    const top = Math.min(ys[x], prev), height = 1 + Math.abs(ys[x] - prev);
    let n = 1;
    while (height === 1 && x + n < ys.length && ys[x + n] === ys[x]) n++;
    shapes.push({ kind: "rect", x, y: top, width: n, height, color: mix(color, "#ffffff", 0.35) });
    x += n;
  }
  return shapes;
}

// ---------------------------------------------------------------- data

type Series = Record<string, number[]>;
const hist = { t: {} as Series, mid: {} as Series, spread: {} as Series, eq: {} as Series, pnl: {} as Series };
const hm = () => hist.mid[COIN] ?? [];
const hsp = () => hist.spread[COIN] ?? [];
const ht = () => hist.t[COIN] ?? [];
const span = () => Math.round(((ht().at(-1) ?? 0) - (ht()[0] ?? 0)) / 1000);
const push = (a: number[], v: number, max = 600) => {
  a.push(v);
  if (a.length > max) a.shift();
};

async function snapshot(user: string | undefined) {
  const health = await get("/shadowbook/health");
  // A replayed recording only holds some coins; asking the server for the others is slow and fails.
  const held: string[] | null = health.feed?.mode === "replay" ? (health.feed.coins ?? []).map((c: Json) => c.coin ?? c) : null;
  const want = COINS.filter((c) => !held || held.includes(c));
  const [accounts, chaos, recs, boardReply, ...raw] = await Promise.all([
    get("/shadowbook/accounts"),
    get("/shadowbook/chaos").catch(() => null),
    get("/shadowbook/recordings").catch(() => null),
    // Every window and every sort key comes in each row, so one request serves all orderings.
    optional("leaderboard", "/shadowbook/leaderboard"),
    // Every coin is polled, not only the one on screen, so its charts have history when you switch to it.
    ...want.map((coin) => info({ type: "l2Book", coin }).catch(() => null)),
  ]);
  const accts: Json[] = Array.isArray(accounts) ? accounts : [];
  if (!user || !accts.some((a) => a.address === user)) user = accts.length ? accts[accts.length - 1].address : undefined;

  const books: Record<string, { bids: Json[]; asks: Json[]; mid: number }> = {};
  want.forEach((coin, i) => {
    const [bids, asks] = raw[i]?.levels ?? [];
    if (!bids?.length || !asks?.length) return;
    const mid = (Number(bids[0].px) + Number(asks[0].px)) / 2;
    books[coin] = { bids, asks, mid };
    // A recording may be weeks old and running at any speed. Fills carry
    // exchange time, so the chart must use the engine's clock too.
    const at = Number(health.engine?.timeMs) || Number(raw[i]?.time) || Date.now();
    const times = hist.t[coin] ||= [];
    if (times.length && at < times[times.length - 1]) {
      times.length = 0;
      hist.mid[coin] = [];
      hist.spread[coin] = [];
    }
    if (times.at(-1) === at && hist.mid[coin]?.at(-1) === mid) return;
    push(times, at);
    push((hist.mid[coin] ||= []), mid);
    push((hist.spread[coin] ||= []), Number(asks[0].px) - Number(bids[0].px));
  });
  if (!Object.keys(books).length) throw new Error("no order book for any of " + COINS.join(", "));

  let st: Json = null, allOrders: Json[] = [], allFills: Json[] = [], queues: Json = null, portfolio: Json = null, rules: Json = null;
  if (user) {
    [st, allOrders, allFills, queues, portfolio, rules] = await Promise.all([
      info({ type: "clearinghouseState", user }),
      info({ type: "frontendOpenOrders", user }),
      info({ type: "userFills", user }),
      // Each order's estimated place in the queue. Older servers do not have this route.
      queueRoute ? once(`/shadowbook/accounts/${user}/queue`).catch(() => ((queueRoute = false), null)) : null,
      info({ type: "portfolio", user }).catch(() => null),
      optional("rules", `/shadowbook/accounts/${user}/rules`),
    ]);
    const byOid = new Map<number, Json>((Array.isArray(queues) ? queues : []).map((q: Json) => [q.oid, q.queue]));
    if (Array.isArray(allOrders)) for (const o of allOrders) o.queue = byOid.get(o.oid) ?? null;
    if (!Array.isArray(allOrders)) allOrders = [];
    if (!Array.isArray(allFills)) allFills = [];
    const value = Number(accts.find((a) => a.address === user)?.pnl);
    if (Number.isFinite(value)) push((hist.pnl[user] ||= []), value);
    if (st?.marginSummary) push((hist.eq[user] ||= []), Number(st.marginSummary.accountValue));
  }
  // bids, asks, mid, orders and fills are the selected coin's; `focus` fills them in before each draw.
  const board: Json[] | null = Array.isArray(boardReply?.leaderboardRows) ? boardReply.leaderboardRows : null;
  return { health, accts, books, user, st, allOrders, allFills, chaos, recs, board, portfolio, rules, bids: [] as Json[], asks: [] as Json[], mid: 0, orders: [] as Json[], fills: [] as Json[] };
}
type Snap = Awaited<ReturnType<typeof snapshot>>;

/** Points the snapshot (and COIN, PXD) at one coin; falls back to a coin that has a book. */
function focus(s: Snap, coin: string) {
  COIN = s.books[coin] ? coin : Object.keys(s.books)[0];
  Object.assign(s, s.books[COIN]);
  s.orders = s.allOrders.filter((o: Json) => o.coin === COIN);
  s.fills = s.allFills.filter((f: Json) => f.coin === COIN);
  PXD = Math.max(...s.bids.concat(s.asks).slice(0, 40).map((l: Json) => (String(l.px).split(".")[1] ?? "").replace(/0+$/, "").length), 0);
}
/** The coin switcher: its own row of tabs, bound to /coin. */
const coinTabs = (s: Snap) =>
  add({ type: "Tabs", props: { items: Object.keys(s.books).map((c) => ({ value: c, label: ` ${c} ` })), value: { $bindState: "/coin" }, size: 1 }, children: [] }, "coin_tabs");

function stats(fills: Json[]) {
  let maker = 0, taker = 0, feesPaid = 0, realized = 0, wins = 0, closes = 0, volume = 0;
  for (const f of fills) {
    f.crossed ? taker++ : maker++;
    feesPaid += Number(f.fee);
    volume += Number(f.px) * Number(f.sz);
    const c = Number(f.closedPnl);
    if (f.dir?.startsWith("Close") || c !== 0) {
      closes++;
      realized += c;
      if (c > 0) wins++;
    }
  }
  return { maker, taker, feesPaid, realized, wins, closes, volume };
}
const accountOf = (s: Snap) => s.accts.find((a) => a.address === s.user);
const pnlOf = (s: Snap) => Number(accountOf(s)?.pnl);
const pnlCurve = (s: Snap) => (s.user && hist.pnl[s.user]) || [0];
const pos = (s: Snap) => s.st?.assetPositions?.find((x: Json) => x.position.coin === COIN)?.position;
const equityOf = (s: Snap) => (s.st ? Number(s.st.marginSummary.accountValue) : NaN);

// ---------------------------------------------------------------- pieces

/** A stat tile: label, big pixel number, gradient chart. */
function tile(label: string, unit: string, value: string, color: string, series: number[], w: number, sub = "") {
  const inner = w - 2;
  const sx = bigWidth(value, 2) <= inner ? 2 : 1;
  return vs(
    [
      hs([t(label + " ", { bold: true, size: label.length + 1 }), t(unit, { fg: P.mute })], { size: 1 }),
      big(value, color, sx),
      t(sub, { fg: P.mute, size: 1 }),
      area(series, inner, 3, color),
    ],
    { size: w },
  );
}

/** One row of text over a tinted bar `k` cells wide, coloured `fgA` up to `split` and `fgB` after. */
function barRow(str: string, split: number, fgA: string, fgB: string, k: number, tint: string, bold = false) {
  const cuts = [...new Set([0, split, clamp(k, 0, str.length), str.length])].sort((a, b) => a - b);
  const parts: string[] = [];
  for (let i = 0; i + 1 < cuts.length; i++) {
    const [a, b] = [cuts[i], cuts[i + 1]];
    parts.push(t(str.slice(a, b), { fg: a < split ? fgA : fgB, bg: a < k ? tint : BG, bold: bold || a < split, size: b - a }));
  }
  return hs(parts, { size: 1 });
}

function ladder(s: Snap, depth: number, w: number) {
  const mine = new Set(s.orders.filter((o: Json) => !o.isTrigger).map((o: Json) => Number(o.limitPx)));
  const a = s.asks.slice(0, depth), b = s.bids.slice(0, depth);
  const cum = (ls: Json[]) => { let c = 0; return ls.map((l) => (c += Number(l.sz))); };
  const ca = cum(a), cb = cum(b);
  const max = Math.max(ca[ca.length - 1] ?? 1, cb[cb.length - 1] ?? 1);
  const row = (l: Json, c: number, color: string) => {
    const own = mine.has(Number(l.px));
    const str = ` ${own ? "▶" : " "} ${pxf(l.px).padStart(7)} ${Number(l.sz).toFixed(5).padStart(11)} ${c.toFixed(3).padStart(10)}`.padEnd(w);
    return barRow(str, 11, own ? P.amber : color, own ? P.amber : mix(P.text, BG, 0.15), Math.round((c / max) * w), mix(BG, color, own ? 0.38 : 0.2));
  };
  const spread = Number(s.asks[0].px) - Number(s.bids[0].px);
  return [
    t(`   ${"price".padStart(7)} ${"size".padStart(11)} ${"total".padStart(10)}`, { fg: P.mute, size: 1 }),
    ...a.map((l: Json, i: number) => row(l, ca[i], P.ask)).reverse(),
    t(`   ${pxf(s.mid, 1).padStart(8)}   spread ${pxf(spread)}`.padEnd(w), { fg: P.cream, bg: P.line, bold: true, size: 1 }),
    ...b.map((l: Json, i: number) => row(l, cb[i], P.bid)),
  ];
}

/** Liquidity heat: one block per price level, brighter where more size rests. Bids left, asks right. */
function heatShapes(s: Snap, w: number) {
  const n = Math.min(20, s.bids.length, s.asks.length);
  const max = Math.max(...s.bids.slice(0, n).concat(s.asks.slice(0, n)).map((l: Json) => Number(l.sz)), 1e-9);
  const mine = new Set(s.orders.filter((o: Json) => !o.isTrigger).map((o: Json) => Number(o.limitPx)));
  const shapes: Json[] = [];
  const put = (l: Json, i: number, color: string) => {
    const k = Math.sqrt(Number(l.sz) / max);
    const x0 = Math.floor((i * w) / (2 * n)), x1 = Math.floor(((i + 1) * w) / (2 * n));
    shapes.push({ kind: "rect", x: x0, y: 0, width: x1 - x0, height: 4, color: mix(BG, color, 0.1 + 0.9 * k) });
    if (mine.has(Number(l.px))) shapes.push({ kind: "rect", x: x0, y: 0, width: x1 - x0, height: 1, color: P.amber });
  };
  s.bids.slice(0, n).forEach((l: Json, i: number) => put(l, n - 1 - i, P.bid));
  s.asks.slice(0, n).forEach((l: Json, i: number) => put(l, n + i, P.ask));
  return shapes;
}

/** The latest fills as blocks, newest on the right: amber waited in the queue, blue took liquidity. */
function fillStripShapes(s: Snap, w: number) {
  const k = Math.floor(w / 3);
  return s.fills.slice(0, k).map((f: Json, i: number) => ({
    kind: "rect", x: w - 3 * (i + 1), y: f.side === "B" ? 0 : 2, width: 2, height: 2, color: f.liquidation ? P.ask : f.crossed ? P.blue : P.amber,
  }));
}

/** Price as a gradient area with this account's fills and working orders drawn on it. */
function priceShapes(s: Snap, w: number, rows: number, color = P.blue) {
  const h = rows * 2, t1 = ht().at(-1) ?? Date.now(), t0 = ht()[0] ?? t1 - 1000;
  const v = resample(hm().length ? hm() : [s.mid], w);
  const near = s.orders.filter((o: Json) => !o.isTrigger).map((o: Json) => Number(o.limitPx)).filter((p: number) => Math.abs(p - s.mid) / s.mid < 0.0012);
  let lo = Math.min(...v, ...near), hi = Math.max(...v, ...near);
  const pad = Math.max((hi - lo) * 0.12, 2 * 10 ** -PXD);
  lo -= pad; hi += pad;
  const Y = (p: number) => Math.round(((hi - p) / (hi - lo)) * (h - 1));
  const X = (ms: number) => Math.round(((ms - t0) / Math.max(1, t1 - t0)) * (w - 1));
  const shapes = areaShapes(v.map(Y), h, color);
  for (const o of s.orders) {
    const y = Y(Number(o.isTrigger ? o.triggerPx : o.limitPx));
    if (y > 0 && y < h - 1) shapes.push({ kind: "rect", x: 0, y, width: w, height: 1, color: mix(o.isTrigger ? P.violet : P.amber, BG, 0.35) });
  }
  for (const f of s.fills.filter((f: Json) => f.time >= t0 && f.time <= t1).slice(0, 40)) {
    const x = X(f.time), y = clamp(Y(Number(f.px)), 1, h - 2);
    shapes.push({ kind: "rect", x: clamp(x - 1, 0, w - 3), y: y & ~1, width: 3, height: 2, color: f.side === "B" ? P.bid : P.ask });
  }
  return { shapes, lo, hi };
}

const METRICS: { value: string; label: string; get: (s: Snap) => string }[] = [
  { value: "equity", label: "Equity", get: (s) => num(equityOf(s), 4) },
  { value: "pnl", label: "PnL since start", get: (s) => signed(pnlOf(s)) },
  { value: "size", label: "Position size", get: (s) => (pos(s) ? `${pos(s).szi} ${COIN}` : "flat") },
  { value: "entry", label: "Entry price", get: (s) => (pos(s) ? pxf(pos(s).entryPx, 1) : "–") },
  { value: "unrealized", label: "Unrealized PnL", get: (s) => (pos(s) ? signed(Number(pos(s).unrealizedPnl)) : "–") },
  { value: "realized", label: "Realized PnL", get: (s) => signed(stats(s.fills).realized) },
  { value: "roe", label: "Return on equity", get: (s) => (pos(s) ? `${signed(Number(pos(s).returnOnEquity) * 100, 2)}%` : "–") },
  { value: "leverage", label: "Leverage", get: (s) => (pos(s) ? `${pos(s).leverage.value}x ${pos(s).leverage.type}` : "–") },
  { value: "liq", label: "Liquidation price", get: (s) => (pos(s)?.liquidationPx ? pxf(pos(s).liquidationPx) : "–") },
  { value: "liqdist", label: "Distance to liquidation", get: (s) => (pos(s)?.liquidationPx ? `${num((Math.abs(s.mid - Number(pos(s).liquidationPx)) / s.mid) * 100, 1)}%` : "–") },
  { value: "margin", label: "Margin used", get: (s) => num(s.st?.marginSummary?.totalMarginUsed, 2) },
  { value: "withdrawable", label: "Withdrawable", get: (s) => num(s.st?.withdrawable, 2) },
  { value: "funding", label: "Funding paid (position)", get: (s) => (pos(s) ? num(pos(s).cumFunding?.sinceOpen, 6) : "–") },
  { value: "fees", label: "Fees paid", get: (s) => num(stats(s.fills).feesPaid, 4) },
  { value: "volume", label: "Volume traded", get: (s) => `${num(stats(s.fills).volume, 0)} USDC` },
  { value: "winrate", label: "Win rate (closes)", get: (s) => { const x = stats(s.fills); return x.closes ? `${Math.round((x.wins / x.closes) * 100)}% of ${x.closes}` : "–"; } },
  { value: "maker", label: "Maker share of fills", get: (s) => { const x = stats(s.fills); return s.fills.length ? `${Math.round((x.maker / s.fills.length) * 100)}%` : "–"; } },
  { value: "orders", label: "Open orders", get: (s) => String(s.orders.length) },
];
const DEFAULT_METRICS = ["size", "entry", "unrealized", "leverage", "liq", "withdrawable"];

/** "ahead 3.02 of 5.97" with a bar: how much of the size at this price is in front of the order. */
function queueCells(o: Json, w: number) {
  const q = o.queue;
  if (o.isTrigger) return [t("waits for its trigger price", { fg: P.mute })];
  if (!q || q.ahead == null) return [t(queueRoute ? "queue unknown (price not in view)" : "queue: needs a newer server", { fg: P.mute })];
  const ahead = Number(q.ahead), level = Math.max(Number(q.level_sz ?? 0), ahead, Number(q.ahead_hi ?? 0), 1e-12);
  const frac = clamp(ahead / level, 0, 1), k = Math.round(frac * w);
  const color = frac < 0.25 ? P.bid : frac < 0.7 ? P.amber : P.ask;
  const label = Number(q.level_sz ?? 0) === 0 && ahead === 0
    ? " alone at this price · FRONT"
    : ` ahead~ ${ahead.toFixed(ahead < 10 ? 3 : 1)} of ${level.toFixed(level < 10 ? 3 : 1)} ${COIN}` + (ahead === 0 ? " · FRONT" : "");
  const lo = Math.floor(clamp(Number(q.ahead_lo ?? 0) / level, 0, 1) * w);
  const hi = q.ahead_hi == null ? w : Math.ceil(clamp(Number(q.ahead_hi) / level, 0, 1) * w);
  const bar = Array.from({ length: w }, (_, i) =>
    i === Math.min(k, w - 1) ? "┃" : i < lo ? "█" : i < hi ? "▒" : "░").join("");
  return [t(bar, { fg: color, size: w }), t(label + (q.ahead_hi == null ? " · upper unknown" : ""), { fg: color })];
}

const kv = (label: string, value: string, w: number) =>
  hs([t(label, { fg: P.mute, size: w - 20 }), t(value.padStart(20), { fg: value.startsWith("+") ? P.bid : value.startsWith("-") ? P.ask : P.text, bold: true })], { size: 1 });

// ---------------------------------------------------------------- tabs

/** Whether any fault injection is switched on. */
const chaosActive = (ch: Json) =>
  (ch?.httpErrorRate ?? 0) > 0 || (ch?.lostReplyRate ?? 0) > 0 || (ch?.wsDropSecs ?? 0) > 0 || (ch?.wsErrorFrameRate ?? 0) > 0;

function header(s: Snap, W: number) {
  const feed = s.health.feed ?? {};
  const live = feed.connected || feed.state === "idle" || feed.mode === "replay";
  const chaosOn = chaosActive(s.chaos?.settings);
  const acct = `account ${short(s.user)}`;
  const replay = feed.mode === "replay";
  const badge = replay ? " ▶ REPLAY " : feed.state === "idle" ? " ○ IDLE " : live ? " ● LIVE " : " ○ RECONNECTING ";
  const soft = BG === P.alert ? mix(P.cream, P.alert, 0.3) : P.mute;
  return hs(
    [
      t("◆ SHADOWBOOK", { bold: true, fg: P.cream, size: 13 }),
      t(` / ${COIN}-PERP · paper exchange on ${replay ? "a recording (offline)" : "the live mainnet book"}`, { fg: soft, size: 54 }),
      t(badge, { bold: true, fg: P.bg, bg: replay ? P.blue : live ? P.bid : P.ask, size: badge.length }),
      ...(chaosOn ? [t(" CHAOS ON ", { bold: true, fg: P.cream, bg: P.alert, size: 10 })] : []),
      t(replay ? (s.health.feedEnded ? "  recording finished · book frozen at its end" : "  playing a recording") : `  ${num(feed.events, 0)} events · ${feed.gaps ?? 0} gaps`, { fg: soft, size: Math.max(1, W - 13 - 54 - badge.length - (chaosOn ? 10 : 0) - acct.length) }),
      t(acct, { fg: soft, size: acct.length }),
    ],
    { size: 1 },
    "header",
  );
}

/** Fills per 10 seconds over the session, for the Fills tile. */
function fillRate(fills: Json[]) {
  if (!fills.length) return [0, 0];
  // Replayed fills may be months old. Bucket the last observed interval,
  // never allocate one bin per ten seconds since the recording was made.
  const newest = fills[0].time;
  const t0 = Math.max(fills[fills.length - 1].time, newest - 600_000);
  const n = Math.max(2, Math.ceil((newest - t0) / 10000));
  const out = Array(n).fill(0);
  for (const f of fills) if (f.time >= t0) out[clamp(Math.floor((f.time - t0) / 10000), 0, n - 1)]++;
  return out;
}

function overview(s: Snap, metrics: string[], W: number, H: number) {
  const eq = equityOf(s), st = stats(s.fills), all = stats(s.allFills), p = pos(s);
  const pnl = pnlOf(s);
  const tw = Math.floor((W - 6) / 4);
  const tiles = hs(
    [
      tile(`${COIN} mid`, "USD", s.mid >= 10000 ? num(s.mid, 0) : pxf(s.mid), P.blue, hm(), tw, `spread ${pxf(hsp()[hsp().length - 1])} · last ${span()}s`),
      tile("Equity", "paper USDC", num(eq, 2), P.mint, (s.user && hist.eq[s.user]) || [eq], tw, `net deposits ${signed(Number(accountOf(s)?.netDeposits), 2)}`),
      tile("Session PnL", "perps · USDC", signed(pnl, 2), pnl >= 0 ? P.bid : P.ask, pnlCurve(s), tw, `realized ${signed(all.realized, 2)} · fees ${num(all.feesPaid, 2)}`),
      tile(`${COIN} fills`, `of ${s.allFills.length} on all coins`, String(s.fills.length), P.amber, fillRate(s.fills), tw, `${st.maker} from the queue · ${st.taker} book walks`),
    ],
    { size: 9, gap: 2 },
  );

  const half = Math.floor((W - 2) / 2);
  const strips = hs(
    [
      vs([title("Book liquidity", "bids ◀ mid ▶ asks · brighter = more size · amber = your order"), canvas(heatShapes(s, half), 2)], { size: half }),
      vs([title(`Your ${COIN} fills`, "newest right · top row buys, bottom sells"), canvas(fillStripShapes(s, W - half - 2), 2)], { size: W - half - 2 }),
    ],
    { size: 3, gap: 2 },
  );
  const legend = hs(
    [
      t("■ queue (maker) ", { fg: P.amber, size: 16 }), t("■ book walk (taker) ", { fg: P.blue, size: 20 }), t("● buy ", { fg: P.bid, size: 6 }),
      t("● sell ", { fg: P.ask, size: 7 }), t("─ your limit ", { fg: P.amber, size: 13 }), t("─ stop / take-profit", { fg: P.violet }),
    ],
    { size: 1 },
  );

  const mainH = H - 14;
  const LW = 34;
  const cw = W - LW - 2;
  const bottomH = Math.max(metrics.length, Math.min(s.orders.length, 6), 2) + 1;
  const chartRows = Math.max(4, mainH - 3 - bottomH);
  const chart = priceShapes(s, cw, chartRows);
  const mw = Math.min(48, Math.floor(cw / 2));
  const chosen = METRICS.filter((m) => metrics.includes(m.value));
  const left = vs(
    [
      title("Price and your orders", `${COIN} · high ${pxf(chart.hi)} · low ${pxf(chart.lo)} · last ${span()}s`),
      canvas(chart.shapes, chartRows),
      legend,
      gap(),
      hs(
        [
          vs([title(`Your metrics · ${COIN}`, "pick in Customize"), ...(chosen.length ? chosen.map((m) => kv(m.label, m.get(s), mw)) : [t("nothing picked", { fg: P.mute, size: 1 })])], { size: mw }),
          vs([
            title(`Open orders · ${s.orders.length}`, `${p ? `position ${p.szi} ${COIN}` : "flat"} · ┃ ahead estimate · ▒ possible range`),
            ...s.orders.slice(0, 6).map((o: Json) =>
              hs(
                [
                  t(String(o.orderType).padEnd(12), { fg: o.isTrigger ? P.violet : P.amber, size: 12 }),
                  t((o.side === "B" ? "buy" : "sell").padEnd(6), { fg: o.side === "B" ? P.bid : P.ask, bold: true, size: 6 }),
                  t(`${pxf(o.isTrigger ? o.triggerPx : o.limitPx).padStart(8)}  ${String(o.sz).padEnd(9)}`, { size: 20 }),
                  ...queueCells(o, Math.min(16, Math.max(6, cw - mw - 75))),
                ],
                { size: 1 },
              ),
            ),
          ], { size: cw - mw - 4 }),
        ],
        { gap: 4, size: bottomH },
      ),
    ],
    { size: cw },
  );
  const depth = clamp(Math.floor((mainH - 3) / 2), 4, 20);
  const right = vs([title(`${COIN} order book`, s.health.feed?.mode === "replay" ? "recorded" : "live mainnet"), ...ladder(s, depth, LW)], { size: LW });
  return vs([coinTabs(s), tiles, strips, gap(), hs([left, right], { gap: 2, size: mainH })], {}, "overview");
}

function bookTab(s: Snap, W: number, H: number) {
  const LW = 44, cw = W - LW - 2;
  const depth = clamp(Math.floor((H - 6) / 2), 4, 20);
  const n = Math.min(20, s.bids.length, s.asks.length);
  const bidSz = s.bids.slice(0, n).reduce((x: number, l: Json) => x + Number(l.sz), 0);
  const askSz = s.asks.slice(0, n).reduce((x: number, l: Json) => x + Number(l.sz), 0);
  const imb = bidSz / (bidSz + askSz || 1);

  // Depth chart: cumulative size by price, bids left of mid and asks right.
  const rows = clamp(H - 22, 6, 18), h = rows * 2, halfW = Math.floor(cw / 2);
  const cum = (ls: Json[]) => { let c = 0; return ls.slice(0, n).map((l) => (c += Number(l.sz))); };
  const cb = cum(s.bids), ca = cum(s.asks), max = Math.max(cb[n - 1], ca[n - 1]);
  const ys = (c: number[], flip: boolean) =>
    Array.from({ length: halfW }, (_, x) => {
      const i = clamp(Math.floor(((flip ? halfW - 1 - x : x) / halfW) * n), 0, n - 1);
      return h - 1 - Math.round((c[i] / max) * (h - 2));
    });
  const shapes = [...areaShapes(ys(cb, true), h, P.bid), ...areaShapes(ys(ca, false), h, P.ask).map((sh) => ({ ...sh, x: sh.x + halfW }))];

  const k = Math.round(imb * cw);
  return vs(
    [
      coinTabs(s),
      hs(
        [
          vs([title(`${COIN} order book`, `${n} levels · ▶ yours`), ...ladder(s, depth, LW)], { size: LW }),
          vs([
            title("Depth", "cumulative size by price · bids left, asks right"),
            canvas(shapes, rows),
            gap(),
            title("Imbalance", `${Math.round(imb * 100)}% of visible size is bids · ${num(bidSz, 2)} vs ${num(askSz, 2)} ${COIN}`),
            hs([t("█".repeat(k), { fg: P.bid, size: k }), t("█".repeat(cw - k), { fg: P.ask })], { size: 1 }),
            gap(),
            title("Spread", `now ${pxf(hsp()[hsp().length - 1])} · last ${span()}s`),
            area(hsp(), cw, 3, P.amber),
            gap(),
            ...prose(
              [
                "Shadowbook builds this book itself from Hyperliquid's l2 diff channel and bbo, then checks it against full snapshots.",
                "▶ rows are this account's paper orders. They are not in the real book, so they never move the market. Their queue position is estimated from trades and size changes.",
              ],
              cw,
            ),
          ], { size: cw }),
        ],
        { gap: 2, size: H - 1 },
      ),
    ],
    {},
    "book",
  );
}

function fillsTab(s: Snap, W: number, H: number) {
  const st = stats(s.fills);
  const total = s.fills.length || 1;
  const k = Math.round((st.maker / total) * W);
  const rows = clamp(Math.floor((H - 12) / 2), 5, 14);
  const chart = priceShapes(s, W, rows, P.violet);
  const cols = (c: string[]) => `${c[0].padEnd(13)}${c[1].padEnd(15)}${c[2].padStart(10)}${c[3].padStart(10)}${c[4].padStart(11)}   `;
  const list = s.fills.slice(0, Math.max(3, H - rows - 10)).map((f: Json) => {
    const buy = f.side === "B", pnl = Number(f.closedPnl);
    const a = cols([new Date(f.time).toISOString().slice(11, 19), f.dir, pxf(f.px), String(f.sz), num(Number(f.px) * Number(f.sz), 2)]);
    return hs(
      [
        t(a.slice(0, 13), { fg: P.mute, size: 13 }),
        t(a.slice(13, 28), { fg: buy ? P.bid : P.ask, bold: true, size: 15 }),
        t(a.slice(28), { size: a.length - 28 }),
        t((f.liquidation ? "LIQUIDATION" : f.crossed ? "■ book walk" : "■ queue").padEnd(14), { fg: f.liquidation ? P.ask : f.crossed ? P.blue : P.amber, size: 14 }),
        t(Number(f.fee).toFixed(4).padStart(9), { fg: P.mute, size: 9 }),
        t(signed(pnl).padStart(12), { fg: pnlColor(pnl), bold: pnl !== 0, size: 12 }),
        t(`   #${f.oid}`, { fg: P.mute }),
      ],
      { size: 1 },
    );
  });
  return vs(
    [
      coinTabs(s),
      title(`How your ${COIN} fills happened`, `${st.maker} waited in the queue (maker) · ${st.taker} walked the book (taker)`),
      hs([t("█".repeat(k), { fg: P.amber, size: k }), t("█".repeat(Math.max(0, W - k)), { fg: P.blue })], { size: 1 }),
      gap(),
      title("Trade tape", `fills on the price path · fees ${num(st.feesPaid, 4)} · realized ${signed(st.realized)}`),
      canvas(chart.shapes, rows),
      gap(),
      t(cols(["time UTC", "direction", "price", "size", "notional"]) + "liquidity".padEnd(14) + "fee".padStart(9) + "closed PnL".padStart(12) + "   order", { fg: P.mute, size: 1 }),
      ...list,
    ],
    {},
    "fills",
  );
}

function accountsTab(s: Snap, W: number) {
  const eq = equityOf(s), tw = Math.floor((W - 4) / 3);
  return vs(
    [
      gap(),
      hs(
        [
          tile("Selected account", short(s.user), num(eq, 2), P.mint, (s.user && hist.eq[s.user]) || [eq], tw, "equity in paper USDC"),
          tile("PnL", "since start", signed(pnlOf(s), 2), pnlOf(s) >= 0 ? P.bid : P.ask, pnlCurve(s), tw, `${s.allFills.length} ${s.allFills.length === 1 ? "fill" : "fills"} on all coins`),
          tile("Accounts", "on this server", String(s.accts.length), P.blue, s.accts.map((a: Json) => Number(a.accountValue)), tw, "any signer gets one automatically"),
        ],
        { size: 9, gap: 2 },
      ),
      title("Paper accounts", "↑ ↓ then Enter picks one · the whole dashboard follows it"),
      add(
        {
          type: "Table",
          props: {
            columns: [
              { label: "Address", width: 46 }, { label: "Equity", width: 12, align: "right" }, { label: "PnL", width: 10, align: "right" },
              { label: "Positions", width: 10, align: "right" }, { label: "Orders", width: 8, align: "right" }, { label: "Fills", width: 7, align: "right" },
            ],
            rows: s.accts.map((a: Json) => ({
              value: a.address,
              cells: [(a.address === s.user ? "● " : "  ") + a.address, num(a.accountValue, 2), signed(Number(a.pnl), 2), String(a.positions), String(a.openOrders), String(a.fills)],
            })),
            value: { $bindState: "/selected" },
            size: Math.max(4, s.accts.length + 2),
          },
          children: [],
        },
        "ac_table",
      ),
      hs([button("ac_fund1", "Fund +1,000 USDC", "fund", { amount: "1000" }), button("ac_fund10", "Fund +10,000 USDC", "fund", { amount: "10000" })], { size: 3, gap: 2 }),
      t({ $template: "${/msg}" }, { fg: P.amber, size: 1 }),
    ],
    {},
    "accounts",
  );
}

// ---------------------------------------------------------------- many accounts

const WINDOWS = [
  { value: "day", label: " Day " }, { value: "week", label: " Week " }, { value: "month", label: " Month " }, { value: "allTime", label: " All time " },
];
const SORTS = [
  { value: "pnl", label: " PnL " }, { value: "roi", label: " ROI " }, { value: "vlm", label: " Volume " }, { value: "accountValue", label: " Value " },
];
const windowName = (w: string) => (w === "allTime" ? "all time" : `this ${w}`);
type Ranked = { address: string; name: string | null; value: number; pnl: number; roi: number; vlm: number };

/**
 * The leaderboard in `window`, ranked by `sort` as the server ranks it (highest first, ties by
 * address). Each row carries every window, so changing either redraws without a request. A
 * server without the route gets a ranking by session PnL from /shadowbook/accounts.
 */
function ranking(s: Snap, window: string, sort: string): Ranked[] {
  const rows: Ranked[] = s.board
    ? s.board.map((r: Json) => {
        const p = (r.windowPerformances ?? []).find((w: Json) => w[0] === window)?.[1] ?? {};
        return { address: r.ethAddress, name: r.displayName ?? null, value: Number(r.accountValue), pnl: Number(p.pnl), roi: Number(p.roi), vlm: Number(p.vlm) };
      })
    : s.accts.map((a: Json) => ({ address: a.address, name: null, value: Number(a.accountValue), pnl: Number(a.pnl), roi: NaN, vlm: NaN }));
  const key = (r: Ranked) => {
    const v = sortKey(r, sort);
    return Number.isFinite(v) ? v : -Infinity;
  };
  return rows.sort((a, b) => key(b) - key(a) || (a.address < b.address ? -1 : a.address > b.address ? 1 : 0));
}
const sortKey = (r: Ranked, sort: string) => (sort === "accountValue" ? r.value : sort === "roi" ? r.roi : sort === "vlm" ? r.vlm : r.pnl);
const nameOf = (r: Ranked | undefined, w = 22) => (r?.name ? r.name.slice(0, w) : short(r?.address));
const roiText = (roi: number) => (Number.isFinite(roi) ? `${signed(roi * 100, Math.abs(roi) < 0.001 && roi !== 0 ? 4 : 2)}%` : "–");

/** A row of tabs that sits in a horizontal stack: its width is that of its labels. */
const pickTabs = (id: string, items: { value: string; label: string }[], path: string) =>
  add({ type: "Tabs", props: { items, value: { $bindState: path }, size: items.reduce((w, x) => w + x.label.length + 2, 2) }, children: [] }, id);
const windowPicker = (id: string, extra: string[] = []) =>
  hs([t("Window ", { fg: P.mute, size: 7 }), pickTabs(id, WINDOWS, "/lbWindow"), ...extra], { size: 1 });

/** Bars either side of zero, one per account: green right for profit, red left for loss. */
function divergingRows(rows: Ranked[], w: number) {
  const lw = 16, half = Math.floor((w - lw - 1) / 2);
  const max = Math.max(...rows.map((r) => Math.abs(r.pnl) || 0), 1e-9);
  return rows.map((r) => {
    const k = Number.isFinite(r.pnl) ? Math.round((Math.abs(r.pnl) / max) * half) : 0;
    const neg = r.pnl < 0;
    return hs(
      [
        t(nameOf(r, lw - 1).padEnd(lw), { fg: P.mute, size: lw }),
        t((neg ? "█".repeat(k) : "").padStart(half), { fg: P.ask, size: half }),
        t("│", { fg: P.line, size: 1 }),
        t(!neg ? "█".repeat(k) : "", { fg: P.bid, size: half }),
      ],
      { size: 1 },
    );
  });
}

function leaderboardTab(s: Snap, W: number, H: number, window: string, sort: string) {
  const rows = ranking(s, window, sort);
  const n = rows.length;
  const finite = (xs: number[]) => xs.filter(Number.isFinite);
  const pnls = finite(rows.map((r) => r.pnl));
  const total = pnls.reduce((a, b) => a + b, 0), vol = finite(rows.map((r) => r.vlm)).reduce((a, b) => a + b, 0);
  const up = pnls.filter((x) => x > 0).length, down = pnls.filter((x) => x < 0).length;
  const lead = rows[0];
  const leadValue = !lead ? "–" : sort === "accountValue" ? num(lead.value, 0) : sort === "roi" ? roiText(lead.roi) : sort === "vlm" ? num(lead.vlm, 0) : signed(lead.pnl, 2);
  const sortLabel = SORTS.find((x) => x.value === sort)?.label.trim() ?? sort;
  const tw = Math.floor((W - 6) / 4);
  const byPnl = [...pnls].sort((a, b) => b - a);
  const tiles = hs(
    [
      tile("Accounts", "on this server", String(n), P.blue, finite(rows.map((r) => r.value)).sort((a, b) => b - a), tw, `${up} up · ${down} down · ${n - up - down} flat ${windowName(window)}`),
      tile("Total PnL", windowName(window), signed(total, 2), pnlColor(total), byPnl.length ? byPnl : [0], tw, "chart: accounts, best to worst"),
      tile("Volume", `${windowName(window)} · USDC`, num(vol, 0), P.amber, finite(rows.map((r) => r.vlm)).sort((a, b) => b - a), tw, n ? `${num(vol / n, 0)} per account` : ""),
      tile("Leader", `by ${sortLabel}`, leadValue, P.cream, finite(rows.map((r) => sortKey(r, sort))), tw, lead ? `${nameOf(lead, 30)} · ${short(lead.address)}` : "no accounts yet"),
    ],
    { size: 9, gap: 2 },
  );
  const TW = 92, RW = W - TW - 2;
  const listH = Math.max(4, H - 16);
  // Every row when they all fit, beside the table; otherwise the best and the worst.
  const room = listH - 2, all = rows.length <= room;
  const half = Math.floor((room - 1) / 2);
  const shown = all ? rows : [...rows.slice(0, half), ...rows.slice(-half)];
  const table = add(
    {
      type: "Table",
      props: {
        columns: [
          { label: "#", width: 4, align: "right" }, { label: "Account", width: 30 }, { label: "Value", width: 13, align: "right" },
          { label: "PnL", width: 13, align: "right" }, { label: "ROI", width: 10, align: "right" }, { label: "Volume", width: 14, align: "right" },
        ],
        rows: rows.map((r, i) => ({
          value: r.address,
          cells: [String(i + 1), (r.address === s.user ? "● " : "  ") + (r.name ? `${r.name.slice(0, 14)} ${short(r.address)}` : r.address.slice(0, 26)), num(r.value, 2), signed(r.pnl, 2), roiText(r.roi), num(r.vlm, 0)],
        })),
        value: { $bindState: "/selected" },
        size: Math.min(listH, rows.length + 2),
      },
      children: [],
    },
    "lb_table",
  );
  const note = s.board ? "↑ ↓ then Enter picks one · Account detail shows it" : "this server has no /shadowbook/leaderboard: session PnL from /shadowbook/accounts";
  return vs(
    [
      windowPicker("lb_window", [t("   Sort by ", { fg: P.mute, size: 11 }), pickTabs("lb_sort", SORTS, "/lbSort")]),
      tiles,
      gap(),
      hs(
        [
          vs([title(`Leaderboard · ${windowName(window)}`, `by ${sortLabel} · ${note}`), table], { size: TW }),
          vs(
            [
              title(`PnL ${windowName(window)}`, `loss ◀ 0 ▶ profit · ${all ? "every account" : `best ${half} and worst ${half} of ${rows.length}`}`),
              t("", { size: 1 }),
              ...(all ? divergingRows(shown, RW) : [...divergingRows(shown.slice(0, half), RW), t("  ⋮", { fg: P.mute, size: 1 }), ...divergingRows(shown.slice(half), RW)]),
            ],
            { size: RW },
          ),
        ],
        { gap: 2, size: listH + 1 },
      ),
    ],
    {},
    "leaderboard",
  );
}

/** One portfolio window's series, by time: `[t, value]` pairs as numbers. */
function portfolioSeries(s: Snap, window: string, key: "accountValueHistory" | "pnlHistory"): [number, number][] {
  const w = (Array.isArray(s.portfolio) ? s.portfolio : []).find((p: Json) => p[0] === window)?.[1];
  return (w?.[key] ?? []).map((p: Json) => [Number(p[0]), Number(p[1])] as [number, number]).filter((p: number[]) => p.every(Number.isFinite));
}
/** A step curve over time: each column holds the last sample at or before its time. */
function stepValues(points: [number, number][], w: number) {
  if (!points.length) return [];
  const t0 = points[0][0], t1 = points[points.length - 1][0];
  let i = 0;
  return Array.from({ length: w }, (_, x) => {
    const at = t0 + ((t1 - t0) * x) / Math.max(1, w - 1);
    while (i + 1 < points.length && points[i + 1][0] <= at) i++;
    return points[i][1];
  });
}
function curveShapes(values: number[], rows: number, color: string) {
  const h = rows * 2;
  let lo = Math.min(...values), hi = Math.max(...values);
  const pad = Math.max((hi - lo) * 0.12, Math.abs(hi) * 1e-6, 0.01);
  lo -= pad; hi += pad;
  return { shapes: areaShapes(values.map((v) => Math.round(((hi - v) / (hi - lo)) * (h - 1))), h, color), lo, hi };
}
const when = (ms: number) => (Number.isFinite(ms) && ms > 0 ? new Date(ms).toISOString().slice(0, 16).replace("T", " ") : "–");

/** A gauge for one challenge rule: how much of the limit is used. */
function ruleRow(label: string, used: number, limit: number, w: number, good = false) {
  const frac = clamp(used / limit, 0, 1);
  const bw = Math.max(4, w - 39), k = Math.round(frac * bw);
  const color = good ? (frac >= 1 ? P.bid : P.mint) : frac < 0.5 ? P.bid : frac < 0.85 ? P.amber : P.ask;
  return hs(
    [
      t(label.padEnd(16), { fg: P.mute, size: 16 }),
      t("█".repeat(k), { fg: color, size: k }),
      t("░".repeat(bw - k), { fg: mix(P.line, P.text, 0.3), size: bw - k }),
      t(` ${num(Math.max(0, used), 2)} of ${num(limit, 2)}`.padStart(22), { fg: color, bold: true }),
    ],
    { size: 1 },
  );
}

function challengePanel(s: Snap, w: number) {
  const r = s.rules?.rules, st = s.rules?.status;
  if (missing.has("rules")) return [title("Challenge rules", "needs a newer server")];
  if (!r || !st) {
    return [
      title("Challenge rules", "none"),
      ...prose([`No max daily loss, max drawdown or profit target on this account. POST /shadowbook/accounts/${short(s.user)}/rules {"maxDailyLoss": "500"} starts one.`], w),
    ];
  }
  const badge = st.locked ? " LOCKED · reduce-only " : st.targetReached ? " TARGET REACHED " : " IN CHALLENGE ";
  const color = st.locked ? P.ask : st.targetReached ? P.bid : P.blue;
  const lines = [
    hs([t("Challenge rules  ", { bold: true, fg: P.cream, size: 17 }), t(badge, { bold: true, fg: P.bg, bg: color, size: badge.length })], { size: 1 }),
    ...(r.maxDailyLoss ? [ruleRow("max daily loss", Number(st.dailyLoss), Number(r.maxDailyLoss), w)] : []),
    ...(r.maxDrawdown ? [ruleRow("max drawdown", Number(st.drawdown), Number(r.maxDrawdown), w)] : []),
    ...(r.profitTarget ? [ruleRow("profit target", Number(st.pnl), Number(r.profitTarget), w, true)] : []),
    t(`equity ${num(st.equity, 2)} · start ${num(st.startEquity, 2)} · peak ${num(st.peakEquity, 2)}`, { fg: P.mute, size: 1 }),
    t(`day start ${num(st.dayStartEquity, 2)} · pnl ${signed(Number(st.pnl), 2)}`, { fg: P.mute, size: 1 }),
    t(`since ${when(Number(st.setAt))}${st.targetReachedAt ? ` · target reached ${when(Number(st.targetReachedAt))}` : ""}`, { fg: P.mute, size: 1 }),
  ];
  if (st.breach) lines.push(...prose([String(st.breach.message ?? `breached ${st.breach.rule}`)], w).map((id) => ((E[id].props.fg = P.ask), id)));
  return lines;
}

function accountTab(s: Snap, W: number, H: number, window: string, sort: string) {
  const rows = ranking(s, window, sort);
  const rank = rows.findIndex((r) => r.address === s.user);
  const me = rows[rank];
  const values = portfolioSeries(s, window, "accountValueHistory"), pnls = portfolioSeries(s, window, "pnlHistory");
  const wpnl = pnls.at(-1)?.[1] ?? NaN;
  const vlm = Number((Array.isArray(s.portfolio) ? s.portfolio : []).find((p: Json) => p[0] === window)?.[1]?.vlm);
  const tw = Math.floor((W - 6) / 4);
  const tiles = hs(
    [
      tile("Equity", "paper USDC", num(equityOf(s), 2), P.mint, values.map((p) => p[1]), tw, `withdrawable ${num(s.st?.withdrawable, 2)} · margin ${num(s.st?.marginSummary?.totalMarginUsed, 2)}`),
      tile("PnL", windowName(window), signed(wpnl, 2), pnlColor(wpnl), pnls.map((p) => p[1]), tw, `roi ${roiText(me?.roi ?? NaN)} · deposits are not profit`),
      tile("Volume", `${windowName(window)} · USDC`, num(vlm, 0), P.amber, fillRate(s.allFills), tw, `${s.allFills.length} ${s.allFills.length === 1 ? "fill" : "fills"} · chart: fills per 10s`),
      tile("Rank", `of ${rows.length} by ${SORTS.find((x) => x.value === sort)?.label.trim()}`, rank < 0 ? "–" : String(rank + 1), P.blue, rows.map((r) => sortKey(r, sort)).filter(Number.isFinite), tw, me?.name ? `name ${me.name}` : "no display name"),
    ],
    { size: 9, gap: 2 },
  );

  const CW = Math.min(64, Math.floor(W * 0.4)), GW = W - CW - 2;
  const eqRows = 5;
  const eqVals = stepValues(values, GW), pnVals = stepValues(pnls, GW);
  const eq = eqVals.length ? curveShapes(eqVals, eqRows, P.mint) : null;
  const span0 = values[0]?.[0], span1 = values.at(-1)?.[0];
  const charts = vs(
    [
      title("Equity", eq ? `${windowName(window)} · ${when(span0)} to ${when(span1)} UTC · high ${num(eq.hi, 2)} · low ${num(eq.lo, 2)}` : "no portfolio history"),
      eq ? canvas(eq.shapes, eqRows) : t("", { size: eqRows }),
      title("PnL", `${values.length} ${values.length === 1 ? "sample" : "samples"} · one every 15 minutes of exchange time, and now`),
      area(pnVals.length ? pnVals : [0], GW, 2, Number.isFinite(wpnl) && wpnl < 0 ? P.ask : P.bid),
    ],
    { size: GW },
  );
  const top = hs([charts, vs(challengePanel(s, CW), { size: CW })], { gap: 2, size: eqRows + 4 });

  const listN = Math.max(3, H - 9 - 9 - eqRows - 6);
  const third = Math.floor((W - 4) / 3);
  const positions: Json[] = (s.st?.assetPositions ?? []).map((x: Json) => x.position);
  const posList = vs(
    [
      title(`Positions · ${positions.length}`, "all coins"),
      t(`${"coin".padEnd(7)}${"size".padStart(9)}${"entry".padStart(10)}${"uPnL".padStart(10)}${"liq".padStart(9)}  lev`, { fg: P.mute, size: 1 }),
      ...(positions.length ? positions.slice(0, listN).map((p) => {
        const u = Number(p.unrealizedPnl);
        return hs([
          t(String(p.coin).slice(0, 6).padEnd(7), { bold: true, size: 7 }),
          t(String(p.szi).padStart(9), { fg: Number(p.szi) >= 0 ? P.bid : P.ask, size: 9 }),
          t(String(p.entryPx ?? "–").padStart(10), { size: 10 }),
          t(signed(u, 2).padStart(10), { fg: pnlColor(u), bold: true, size: 10 }),
          t(String(p.liquidationPx ?? "–").padStart(9), { fg: P.mute, size: 9 }),
          t(`  ${p.leverage?.value ?? "–"}x`, { fg: P.mute }),
        ], { size: 1 });
      }) : [t("flat on every coin", { fg: P.mute, size: 1 })]),
    ],
    { size: third },
  );
  const orderList = vs(
    [
      title(`Open orders · ${s.allOrders.length}`, "all coins"),
      t(`${"coin".padEnd(10)}${"side".padEnd(6)}${"size".padStart(10)}${"price".padStart(12)}  type`, { fg: P.mute, size: 1 }),
      ...(s.allOrders.length ? s.allOrders.slice(0, listN).map((o: Json) => hs([
        t(String(o.coin).slice(0, 9).padEnd(10), { bold: true, size: 10 }),
        t((o.side === "B" ? "buy" : "sell").padEnd(6), { fg: o.side === "B" ? P.bid : P.ask, bold: true, size: 6 }),
        t(String(o.sz).padStart(10), { size: 10 }),
        t(String(o.isTrigger ? o.triggerPx : o.limitPx).padStart(12), { size: 12 }),
        t(`  ${o.orderType}`, { fg: o.isTrigger ? P.violet : P.amber }),
      ], { size: 1 })) : [t("no resting orders", { fg: P.mute, size: 1 })]),
    ],
    { size: third },
  );
  const fillList = vs(
    [
      title("Recent fills", `${s.allFills.length} on all coins · newest first`),
      t(`${"time".padEnd(9)}${"coin".padEnd(8)}${"direction".padEnd(13)}${"size".padStart(9)}${"closed PnL".padStart(12)}`, { fg: P.mute, size: 1 }),
      ...(s.allFills.length ? s.allFills.slice(0, listN).map((f: Json) => {
        const c = Number(f.closedPnl);
        return hs([
          t(new Date(f.time).toISOString().slice(11, 19).padEnd(9), { fg: P.mute, size: 9 }),
          t(String(f.coin).slice(0, 7).padEnd(8), { bold: true, size: 8 }),
          t(String(f.dir).slice(0, 12).padEnd(13), { fg: f.side === "B" ? P.bid : P.ask, size: 13 }),
          t(String(f.sz).padStart(9), { size: 9 }),
          t(signed(c, 2).padStart(12), { fg: pnlColor(c), bold: c !== 0, size: 12 }),
        ], { size: 1 });
      }) : [t("no fills yet", { fg: P.mute, size: 1 })]),
    ],
    { size: W - 2 * third - 4 },
  );

  const agents = accountOf(s)?.agents?.length ?? 0;
  const who = (me?.name ? `${me.name} · ${s.user}` : s.user ?? "no account") + (agents ? ` · ${agents} agent wallet${agents === 1 ? "" : "s"}` : "");
  return vs(
    [
      windowPicker("ad_window", [t(`   ${who}`, { fg: P.cream, bold: true })]),
      tiles,
      gap(),
      top,
      gap(),
      hs([posList, orderList, fillList], { gap: 2, size: listN + 2 }),
    ],
    {},
    "detail",
  );
}

function healthTab(s: Snap, W: number, alert: boolean) {
  const f = s.health.feed ?? {}, e = s.health.engine ?? {};
  const ch = s.chaos?.settings ?? {}, inj = s.chaos?.injected ?? {};
  const sessions: Json[] = s.recs?.sessions ?? [];
  const ink = alert ? P.cream : P.text, soft = alert ? mix(P.cream, P.alert, 0.35) : P.mute, good = alert ? P.cream : P.bid;
  // The headline fault: the first one switched on.
  const [rate, line1, line2] =
    ch.httpErrorRate > 0 ? [Math.round(ch.httpErrorRate * 100), "of HTTP requests answered with a", "mainnet-style error, to test the bot"]
    : ch.lostReplyRate > 0 ? [Math.round(ch.lostReplyRate * 100), "of orders and cancels carried out but", "answered with an error: did it go through?"]
    : ch.wsErrorFrameRate > 0 ? [Math.round(ch.wsErrorFrameRate * 100), "of websocket posts get a stray error", "frame first, with no request id"]
    : [0, "of HTTP requests answered with a", "mainnet-style error, to test the bot"];
  const live = f.connected || f.state === "idle" || f.mode === "replay";
  const hero = alert ? (rate ? `${rate}%` : "0") : String(f.gaps ?? 0);
  const tw = Math.floor((W - 6) / 4);
  const small = (label: string, value: string) =>
    vs([t(label, { fg: soft, size: 1 }), big(value, ink, bigWidth(value, 2) <= tw - 2 ? 2 : 1)], { size: tw });
  return vs(
    [
      gap(),
      hs(
        [
          t(alert ? (live ? "Chaos is on" : "Feed disconnected") : f.mode === "replay" ? "Recorded market" : "All systems live", { bold: true, fg: ink, size: 30 }),
          t(alert ? (live ? "the exchange is failing requests on purpose" : "the upstream feed is down") : f.mode === "replay" ? (s.health.feedEnded ? "replay complete · book frozen" : "playing recorded events") : "feed connected · no faults injected", { fg: soft }),
        ],
        { size: 1 },
      ),
      gap(),
      hs(
        [
          vs([big(hero, good, 4, 2)], { size: bigWidth(hero, 4) }),
          vs([
            gap(),
            t(alert ? (rate || !ch.wsDropSecs ? line1 : `websockets dropped every ~${ch.wsDropSecs}s`) : "gaps in the market data feed", { fg: ink, size: 1 }),
            t(alert ? (rate || !ch.wsDropSecs ? line2 : "without a close frame") : `after ${num(f.events, 0)} events`, { fg: soft, size: 1 }),
          ], { size: 60 }),
        ],
        { size: 6, gap: 2 },
      ),
      gap(),
      hs(
        [
          small("EVENTS", num(f.events, 0)), small("UPTIME s", String(s.health.uptimeSecs ?? 0)),
          small("FAULTS INJECTED", String((inj.httpErrors ?? 0) + (inj.lostReplies ?? 0))), small("WEBSOCKET DROPS", String(inj.wsDrops ?? 0)),
        ],
        { size: 4, gap: 2 },
      ),
      gap(),
      hs(
        [
          button("hl_drop", "Drop all bot websockets", "dropWs", {}, "destructive"),
          button("hl_err", "Fail 10% of requests", "chaos", { httpErrorRate: 0.1 }, "destructive"),
          button("hl_off", "Chaos off", "chaos", { httpErrorRate: 0 }, "success"),
        ],
        { size: 3, gap: 2 },
      ),
      t({ $template: "${/msg}" }, { fg: alert ? P.cream : P.amber, size: 1 }),
      gap(),
      title("Market data", "latest local book for each market"),
      ...Object.entries(s.books).map(([coin, book]) => {
        const status = (f.coins ?? []).find((c: Json) => c.coin === coin);
        const state = f.mode === "replay" ? "recorded" : status?.fresh ? "fresh" : "stale";
        const age = status?.ageMs == null ? "" : `    updated ${num(status.ageMs / 1000, 1)}s ago`;
        return t(`${coin.padEnd(10)}${state.padEnd(12)}bid ${book.bids[0].px}    ask ${book.asks[0].px}    ${book.bids.length} × ${book.asks.length} levels${age}`, { fg: state === "stale" ? P.amber : ink, size: 1 });
      }),
      gap(),
      title("Fault injection", chaosActive(ch) ? "on · POST /shadowbook/chaos {} turns all of it off" : "all off"),
      t(
        `http errors ${pct(ch.httpErrorRate)} (${inj.httpErrors ?? 0} sent) · lost replies ${pct(ch.lostReplyRate)} (${inj.lostReplies ?? 0}) · ` +
          `websocket drops ${ch.wsDropSecs ? `every ~${ch.wsDropSecs}s` : "off"} (${inj.wsDrops ?? 0}) · stray ws error frames ${pct(ch.wsErrorFrameRate)} (${inj.wsErrorFrames ?? 0})`,
        { fg: chaosActive(ch) ? ink : soft, size: 1 },
      ),
      gap(),
      title("Server", "connections and workload"),
      t(`feed ${f.mode ?? "–"} · connects ${f.connects ?? 0} · disconnects ${f.disconnects ?? 0} · resubscribes ${f.resubscribes ?? 0} · last error ${f.lastError ?? "none"}`, { fg: soft, size: 1 }),
      ...(Array.isArray(f.connections)
        ? [t(
            f.connections.map((c: Json) => `${c.role} ${c.connected ? "up" : "DOWN"} (${c.connects ?? 0} connects, ${c.connectFailures ?? 0} failed)`).join(" · ") +
              ` · gaps suppressed by the standby ${f.suppressedGaps ?? 0} · duplicates dropped ${num(f.duplicatesDropped, 0)}`,
            { fg: f.connections.some((c: Json) => !c.connected) ? P.amber : soft, size: 1 },
          )]
        : []),
      t(`engine accounts ${e.accounts ?? 0} · queued commands ${e.pendingCommands ?? 0}`, { fg: soft, size: 1 }),
      t(`flight recorder: ${sessions.length} session(s), recording ${s.recs?.current ?? "–"} · replays end byte-for-byte identical`, { fg: soft, size: 1 }),
      gap(),
      t("Real exchanges fail: requests error, replies get lost, websockets drop. These buttons make the paper exchange fail the same", { fg: ink, size: 1 }),
      t("ways, so a bot's error handling is tested before real money is at stake.", { fg: ink, size: 1 }),
    ],
    {},
    "health",
  );
}

function customizeTab(W: number) {
  return hs(
    [
      vs(
        [
          gap(),
          title("Metrics on Overview", "Space toggles"),
          add({ type: "CheckboxGroup", props: { items: METRICS.map(({ value, label }) => ({ value, label })), value: { $bindState: "/metrics" } }, children: [] }, "cu_pick"),
        ],
        { size: 46 },
      ),
      vs([
        gap(),
        ...prose(
          [
            "# Customize",
            "Tick the numbers you care about. The Your metrics panel on Overview shows exactly those, for whichever account is selected in Accounts.",
            "",
            "The choice lives in the dashboard's json-render state (/metrics), so it survives every refresh.",
            "",
            "The whole screen is a JSON spec, so an admin view is just a different spec over the same data: layouts could be saved per user, or generated by an AI from a request like \"show me risk for every account\".",
          ],
          Math.max(20, W - 53),
        ),
      ], { size: Math.max(20, W - 49) }),
    ],
    { gap: 3 },
    "customize",
  );
}

function helpTab(W: number) {
  return vs(
    [
      gap(),
      ...prose(
        [
          "# Shadowbook in one line",
          "A paper exchange that speaks Hyperliquid's API: a bot changes one URL and trades fake money against the real, live order book.",
          "# The pieces",
          "- Feed reads Hyperliquid's public websocket (book diffs, best bid/ask, trades, prices). Read-only.",
          "- Engine is a deterministic state machine: market events and orders in, fills and account changes out. No clock, no randomness.",
          "- Server answers /info, /exchange and /ws exactly like Hyperliquid, and recovers who signed each order from its signature.",
          "- Flight Recorder logs everything; a session replays to an identical final state.",
          "# How a fill happens",
          "- Book walk (taker): a market or crossing order eats the mirrored book level by level, paying taker fees.",
          "- On Overview, each open order shows ahead~: the engine's estimate of the size in front of it at its price. Green means near the front.",
          "- Queue (maker): a resting order waits behind the size already at its price. The queue shrinks with trades at that price and, by a calibrated share, with cancels. Trades through the price fill it outright.",
          "# Many bots on one server",
          "- Leaderboard ranks every account by PnL, ROI, volume or value over a day, week, month or all time. Pick a row and the whole dashboard moves to that account.",
          "- Account detail shows that account on every coin: equity and PnL curves, positions, orders, fills, and its challenge rules with how much of each limit is used.",
          "# Keys",
          "Tab / Shift+Tab move focus · ← → switch tabs · ↑ ↓ move rows · Space or Enter presses · Ctrl+C quits.",
          "To change coin: press Tab once to reach the BTC / ETH / SOL row, then ← →.",
        ],
        Math.min(W, 130),
      ),
    ],
    {},
    "help",
  );
}

const TABS = [
  { value: "overview", label: " Overview " },
  { value: "book", label: " Order book " },
  { value: "fills", label: " Fills " },
  { value: "accounts", label: " Accounts " },
  { value: "leaderboard", label: " Leaderboard " },
  { value: "detail", label: " Account detail " },
  { value: "health", label: " Health & chaos " },
  { value: "customize", label: " Customize " },
  { value: "help", label: " Help " },
];

const dims = () => ({
  W: Number(process.env.COLS ?? process.stdout.columns ?? 160) - 2,
  H: Number(process.env.ROWS ?? process.stdout.rows ?? 44) - 2,
});

/** Builds the spec. Only the open tab is built in full; the others are placeholders. */
function build(s: Snap, { tab, metrics, coin, window, sort }: View) {
  E = {};
  seq = 0;
  focus(s, coin);
  const { W, H } = dims();
  const chaosOn = chaosActive(s.chaos?.settings) || !(s.health.feed?.connected || s.health.feed?.state === "idle" || s.health.feed?.mode === "replay");
  BG = tab === "health" && chaosOn ? P.alert : P.bg;
  header(s, W);
  for (const x of TABS) if (x.value !== tab) t("", {}, x.value);
  if (tab === "book") bookTab(s, W, H);
  else if (tab === "fills") fillsTab(s, W, H);
  else if (tab === "accounts") accountsTab(s, W);
  else if (tab === "leaderboard") leaderboardTab(s, W, H, window, sort);
  else if (tab === "detail") accountTab(s, W, H, window, sort);
  else if (tab === "health") healthTab(s, W, chaosOn);
  else if (tab === "customize") customizeTab(W);
  else if (tab === "help") helpTab(W);
  else overview(s, metrics, W, H);
  add({ type: "Tabs", props: { items: TABS, value: { $bindState: "/tab" } }, children: TABS.map((x) => x.value) }, "tabs");
  vs(["header", "tabs"], { padding: [0, 1], bg: BG }, "root");
  return { root: "root", elements: E };
}

function waiting(message: string) {
  E = {};
  seq = 0;
  BG = P.bg;
  vs(
    [gap(), t("◆ SHADOWBOOK", { bold: true, fg: P.cream, size: 1 }), gap(), t(`Waiting for the Shadowbook server at ${API} …`, { fg: P.amber, size: 1 }), t(message, { fg: P.mute })],
    { padding: [0, 2], bg: BG },
    "root",
  );
  return { root: "root", elements: E };
}

// ---------------------------------------------------------------- wiring

type Session = { dispatch: (e: Json) => unknown; getValue: (p: string) => unknown; setValue: (p: string, v: unknown) => void; subscribe: (l: () => void) => () => void };
let current: string | undefined = process.env.SB_USER?.toLowerCase();
let last: Snap | null = null;
let drawn = "";
let drawing = false;
let misses = 0;
let polling: Promise<void> | null = null;
let again = false;

type View = { tab: string; coin: string; metrics: string[]; window: string; sort: string };
const view = (session: Session): View => {
  const picked = session.getValue("/metrics");
  return {
    tab: String(session.getValue("/tab") ?? "overview"), coin: String(session.getValue("/coin") ?? COINS[0]),
    metrics: Array.isArray(picked) ? (picked as string[]) : DEFAULT_METRICS,
    window: String(session.getValue("/lbWindow") ?? "allTime"), sort: String(session.getValue("/lbSort") ?? "pnl"),
  };
};
function draw(session: Session) {
  if (!last || drawing) return;
  drawing = true;
  try {
    const v = view(session);
    drawn = JSON.stringify(v);
    session.dispatch({ type: "spec.set", spec: build(last, v) });
  } finally {
    drawing = false;
  }
}
async function poll(session: Session) {
  try {
    const selected = session.getValue("/selected");
    if (typeof selected === "string" && selected.startsWith("0x")) current = selected;
    last = await snapshot(current);
    current = last.user;
    draw(session);
    misses = 0;
  } catch (e) {
    // Keep showing the last good data through a few failed polls.
    if (++misses < 8 && last) return;
    last = null;
    session.dispatch({ type: "spec.set", spec: waiting(String(e)) });
  }
}
/**
 * Reads the server and redraws. Polls never stack when the server is slow: a call during a poll
 * waits for it, and an `urgent` one (another account was selected) polls again right after.
 */
function refresh(session: Session, urgent = false): Promise<void> {
  if (polling) {
    again ||= urgent;
    return polling;
  }
  polling = (async () => {
    do {
      again = false;
      await poll(session);
    } while (again);
  })().finally(() => (polling = null));
  return polling;
}
/**
 * Redraw at once when the tab, coin, window, sort or picked metrics change, and read the server at
 * once when another account is selected, instead of waiting for the next tick.
 */
const follow = (session: Session) =>
  session.subscribe(() => {
    if (!drawing && last && JSON.stringify(view(session)) !== drawn) draw(session);
    const selected = session.getValue("/selected");
    if (typeof selected === "string" && selected.startsWith("0x") && selected !== current) refresh(session, true);
  });

const actions = {
  fund: async (params: Json, ctx: Json) => {
    if (!current) return ctx.setState("/msg", "No account selected.");
    const r = await post(`/shadowbook/accounts/${current}/fund`, { amount: params.amount }).catch((e) => ({ error: String(e) }));
    ctx.setState("/msg", r?.error ? `Fund failed: ${r.error}` : `Funded ${short(current)} with ${params.amount} paper USDC.`);
  },
  dropWs: async (_: Json, ctx: Json) => {
    const r = await post("/shadowbook/chaos/drop-websockets", {}).catch(() => null);
    ctx.setState("/msg", `Dropped ${r?.dropped ?? 0} websocket connection(s). Clients should reconnect on their own.`);
  },
  chaos: async (params: Json, ctx: Json) => {
    const rate = Number(params.httpErrorRate ?? 0);
    await post("/shadowbook/chaos", { httpErrorRate: rate, lostReplyRate: 0 }).catch(() => null);
    ctx.setState("/msg", rate ? `Now failing ${Math.round(rate * 100)}% of HTTP requests with mainnet-style errors.` : "Chaos off.");
  },
};

const initial = {
  tab: process.argv.slice(2).find((a) => !a.startsWith("--")) ?? "overview", coin: process.env.SB_COIN ?? COINS[0], msg: "", selected: current ?? "", metrics: DEFAULT_METRICS,
  lbWindow: process.env.SB_WINDOW ?? "allTime", lbSort: process.env.SB_SORT ?? "pnl",
};

/** An xterm 256-colour index as #rrggbb. */
function xterm(n: number) {
  const base = ["#000000", "#cd0000", "#00cd00", "#cdcd00", "#0000ee", "#cd00cd", "#00cdcd", "#e5e5e5", "#7f7f7f", "#ff0000", "#00ff00", "#ffff00", "#5c5cff", "#ff00ff", "#00ffff", "#ffffff"];
  if (n < 16) return base[n];
  const hex = (v: number) => v.toString(16).padStart(2, "0");
  if (n >= 232) return "#" + hex(8 + 10 * (n - 232)).repeat(3);
  const c = n - 16, k = (v: number) => (v ? 55 + 40 * v : 0);
  return "#" + hex(k(Math.floor(c / 36))) + hex(k(Math.floor(c / 6) % 6)) + hex(k(c % 6));
}
/**
 * The frame as an HTML page, every cell a fixed box with its colours, for screenshots
 * (`--headless --html`). Block characters are painted as boxes, so they join without gaps.
 */
function html(tui: Json, cols: number, rows: number) {
  const color = (c: Json, fallback: string) => (typeof c === "number" ? xterm(c) : typeof c === "string" && c.startsWith("#") ? c : fallback);
  const esc = (x: string) => x.replace(/&/g, "&amp;").replace(/</g, "&lt;");
  const lower = " ▁▂▃▄▅▆▇█";
  const lines: string[] = [];
  for (let y = 0; y < rows; y++) {
    let line = "";
    for (let x = 0; x < cols; x++) {
      const c = tui.cell(x, y);
      if (c.text === "") continue;
      let fg = color(c.fg, P.text), bg = color(c.bg, P.bg);
      if (c.inverse) [fg, bg] = [bg, fg];
      const k = lower.indexOf(c.text);
      let paint = `background:${bg}`, text = c.text;
      if (k > 0) [paint, text] = [`background:linear-gradient(${bg} ${100 - k * 12.5}%,${fg} 0)`, ""];
      else if (c.text === "▀") [paint, text] = [`background:linear-gradient(${fg} 50%,${bg} 0)`, ""];
      else if (c.text === "░" || c.text === "▒") [paint, text] = [`background:${mix(bg, fg, c.text === "░" ? 0.25 : 0.5)}`, ""];
      line += `<i style="${paint};color:${fg}${c.bold ? ";font-weight:700" : ""}">${esc(text)}</i>`;
    }
    lines.push(`<div>${line}</div>`);
  }
  return `<!DOCTYPE html><meta charset="utf-8"><style>body{margin:0;background:${P.bg};padding:10px;width:${cols * 10}px}` +
    `div{height:20px;white-space:pre}i{display:inline-block;width:10px;height:20px;font:normal 16px/20px Menlo,monospace;text-align:center;vertical-align:top;overflow:hidden}</style>${lines.join("")}`;
}

if (process.argv.includes("--headless")) {
  const cols = Number(process.env.COLS ?? 160), rows = Number(process.env.ROWS ?? 44);
  process.env.COLS = String(cols);
  process.env.ROWS = String(rows);
  const app = createTestTui({ spec: waiting("starting"), state: initial, actions, theme: THEME, columns: cols, rows } as Json);
  follow(app.session as Session);
  for (let i = 0; i < 3; i++) {
    await refresh(app.session as Session);
    await new Promise((r) => setTimeout(r, 1000));
  }
  // KEYS=tab,space,right presses keys, refreshing after each, to check input survives redraws.
  for (const k of (process.env.KEYS ?? "").split(",").filter(Boolean)) {
    app.press(k);
    app.settle();
    await refresh(app.session as Session);
  }
  app.settle();
  console.log(process.argv.includes("--html") ? html(app.tui as Json, cols, rows) : app.screen().join("\n"));
  process.exit(0);
} else {
  const app = runTui({ spec: waiting("starting"), state: initial, actions, theme: THEME } as Json);
  follow(app.session as Session);
  await refresh(app.session as Session);
  const timer = setInterval(() => refresh(app.session as Session), 1000);
  process.stdout.on("resize", () => draw(app.session as Session));
  const outcome = await app.done();
  clearInterval(timer);
  process.exit(outcome.exitCode);
}
