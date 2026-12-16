//! HIP-4 outcome (prediction) markets for `list_outcomes`: `outcomeMeta` entries turned into a
//! plain-English question, the coins of both sides, and the implied probability from the mids.
//!
//! Outcome `o` has two sides; side `s` has encoding `enc = 10 × o + s`, trades as coin `#enc`
//! (order asset `100000000 + enc`, whole shares, USDC quote) and is held as token `+enc`.
//! Side 0 is Yes (or the first named side), side 1 is No.
//!
//! The descriptions are `key:value` lists joined by `|`. The formats seen on mainnet
//! (2026-12-16) are handled one by one; anything else falls back to the raw name and
//! description, so a new template still shows up, just less readably.

use std::collections::HashMap;

use rust_decimal::prelude::*;
use serde_json::{Value, json};

/// Asset id offset of outcome sides (asset-ids docs).
pub const OUTCOME_ASSET_OFFSET: u64 = 100_000_000;

/// The `key:value` fields of a description, keys and values trimmed. A part without `:` is
/// kept under its own text with an empty value.
pub fn fields(description: &str) -> HashMap<String, String> {
    description
        .split('|')
        .filter(|p| !p.trim().is_empty())
        .map(|p| match p.split_once(':') {
            Some((k, v)) => (k.trim().to_string(), v.trim().to_string()),
            None => (p.trim().to_string(), String::new()),
        })
        .collect()
}

/// `20260504-0600` as `2026-05-04 06:00 UTC`; anything else unchanged.
pub fn when(stamp: &str) -> String {
    let b = stamp.as_bytes();
    if b.len() == 13
        && b[8] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit())
    {
        format!(
            "{}-{}-{} {}:{} UTC",
            &stamp[0..4],
            &stamp[4..6],
            &stamp[6..8],
            &stamp[9..11],
            &stamp[11..13]
        )
    } else {
        stamp.to_string()
    }
}

/// One outcome in words.
#[derive(Debug, Clone, PartialEq)]
pub struct Described {
    /// The template or class, e.g. `priceBinary`, `sportsContestWinner`; `unknown` otherwise.
    pub kind: String,
    /// The question side 0 answers Yes to.
    pub question: String,
    /// Labels of side 0 and side 1.
    pub sides: [String; 2],
    /// The asset a price outcome is about (`BTC`, `xyz:CL`, `BTC/USD`).
    pub underlying: Option<String>,
    /// When it settles (or the event starts), as `YYYYMMDD-HHMM`, for sorting and display.
    pub expiry: Option<String>,
    /// A scalar outcome's `(low, high)` range.
    pub range: Option<(Decimal, Decimal)>,
    /// The question (group of outcomes) it belongs to: id and title.
    pub group: Option<(u64, String)>,
    /// What the reader should know that the question cannot say.
    pub note: Option<String>,
}

/// The title of a question (a group of outcomes where exactly one settles Yes).
pub fn question_title(q: &Value) -> String {
    let name = q["name"].as_str().unwrap_or_default();
    let desc = q["description"].as_str().unwrap_or_default();
    let f = fields(desc);
    let get = |k: &str| f.get(k).map(String::as_str).unwrap_or_default();
    match (name, get("class")) {
        ("template:sportsTournamentWinner", _) => {
            format!("Who wins the {} {}?", get("competition"), get("season"))
        }
        ("template:sportsContestResult", _) => format!(
            "{} vs {} ({}, {}, starts {}): result in {}",
            get("participantA"),
            get("participantB"),
            get("competition"),
            get("stage"),
            when(get("scheduledStart")),
            get("countedPlay"),
        ),
        ("template:policyRateDecision", _) => format!(
            "{} {} decision on {}",
            get("institution"),
            get("decisionLabel"),
            get("policyMeasure"),
        ),
        (_, "priceBucket") => format!(
            "Which bucket will {} settle in at {} (thresholds {})?",
            get("underlying"),
            when(get("expiry")),
            get("priceThresholds").replace(',', ", "),
        ),
        _ if desc.is_empty() => name.to_string(),
        _ => format!("{name}: {desc}"),
    }
}

/// Side labels from `sideSpecs`: `template:` dropped and `{field}` filled from the description.
fn side_labels(o: &Value, f: &HashMap<String, String>) -> [String; 2] {
    let label = |i: usize, default: &str| -> String {
        let raw = o["sideSpecs"][i]["name"].as_str().unwrap_or(default);
        let mut s = raw.strip_prefix("template:").unwrap_or(raw).to_string();
        for (k, v) in f {
            s = s.replace(&format!("{{{k}}}"), v);
        }
        s
    };
    [label(0, "Yes"), label(1, "No")]
}

/// Describes one `outcomeMeta` outcome; `question` is the question it belongs to, if any.
pub fn describe(o: &Value, question: Option<&Value>) -> Described {
    let name = o["name"].as_str().unwrap_or_default();
    let desc = o["description"].as_str().unwrap_or_default();
    let f = fields(desc);
    let get = |k: &str| f.get(k).map(String::as_str).unwrap_or_default();
    let qf = question
        .map(|q| fields(q["description"].as_str().unwrap_or_default()))
        .unwrap_or_default();
    let qget = |k: &str| qf.get(k).map(String::as_str).unwrap_or_default();
    let qname = question
        .and_then(|q| q["name"].as_str())
        .unwrap_or_default();
    let group = question.and_then(|q| q["question"].as_u64().map(|id| (id, question_title(q))));
    let mut d = Described {
        kind: name.strip_prefix("template:").unwrap_or(name).to_string(),
        question: String::new(),
        sides: side_labels(o, &f),
        underlying: None,
        expiry: None,
        range: None,
        group,
        note: None,
    };
    let opt = |s: &str| (!s.is_empty()).then(|| s.to_string());
    let contest = |verb: &str| {
        format!(
            "{verb} ({}, {}, starts {}; counts {})?",
            qget("competition"),
            qget("stage"),
            when(qget("scheduledStart")),
            qget("countedPlay"),
        )
    };
    match (name, get("class")) {
        // `class:priceBinary|underlying:BTC|expiry:20260504-0600|targetPrice:78213|period:1d`.
        // Contract specs: YES iff the mark interpolated at expiry is >= targetPrice.
        (_, "priceBinary") => {
            d.kind = "priceBinary".into();
            d.question = format!(
                "Will {} be at or above {} at {}?",
                get("underlying"),
                get("targetPrice"),
                when(get("expiry"))
            );
            d.underlying = opt(get("underlying"));
            d.expiry = opt(get("expiry"));
            d.note = Some(format!(
                "settles on the {} perp mark price interpolated at expiry; recurring every {}",
                get("underlying"),
                get("period")
            ));
        }
        // `perp:BTC|priceDescription:the Hyperliquid BTC perp trade|seconds:90|threshold:850|time:...`
        ("template:binaryPrice", _) => {
            d.question = format!(
                "Will {} be above {} at {}?",
                get("perp"),
                get("threshold"),
                when(get("time"))
            );
            d.underlying = opt(get("perp"));
            d.expiry = opt(get("time"));
            d.note = opt(get("priceDescription")).map(|p| format!("price source: {p}"));
        }
        // `feed:<url>|instrument:BTC/USD|priceDescription:...|shortName:BTC|threshold:...|time:...`
        ("template:binaryPriceExternal", _) => {
            d.question = format!(
                "Will {} be above {} at {}?",
                get("instrument"),
                get("threshold"),
                when(get("time"))
            );
            d.underlying = opt(get("instrument"));
            d.expiry = opt(get("time"));
            d.note = Some(format!(
                "price source: {} ({})",
                get("priceDescription"),
                get("feed")
            ));
        }
        // `perp:HYPE|priceDescription:HYPE-USDC perp mark|seconds:3|target:80|time:20270101-0000`
        ("template:priceTouch", _) => {
            d.question = format!(
                "Will {} touch {} before {}?",
                get("perp"),
                get("target"),
                when(get("time"))
            );
            d.underlying = opt(get("perp"));
            d.expiry = opt(get("time"));
            d.note = opt(get("priceDescription")).map(|p| format!("price source: {p}"));
        }
        // `high:54000|low:52000|perp:BTC|priceDescription:...|seconds:90|time:...`, sides Long/Short.
        ("template:scalarPrice", _) => {
            d.question = format!(
                "Where in {} to {} will {} be at {}? (scalar: Long gains as it settles nearer {}, \
                 Short nearer {})",
                get("low"),
                get("high"),
                get("perp"),
                when(get("time")),
                get("high"),
                get("low"),
            );
            d.underlying = opt(get("perp"));
            d.expiry = opt(get("time"));
            if let (Ok(lo), Ok(hi)) = (get("low").parse(), get("high").parse()) {
                d.range = Some((lo, hi));
            }
            d.note = opt(get("priceDescription")).map(|p| format!("price source: {p}"));
        }
        // `competition:NBA|...|participantA:...|participantB:...|scheduledStart:...|shortNameA:...`
        ("template:sportsContestWinner", _) => {
            d.question = format!(
                "Will {} beat {} ({}, {}, starts {}; counts {})?",
                get("participantA"),
                get("participantB"),
                get("competition"),
                get("stage"),
                when(get("scheduledStart")),
                get("countedPlay"),
            );
            d.expiry = opt(get("scheduledStart"));
        }
        // `participant:Buffalo Bills`, in a sportsTournamentWinner question.
        ("template:sportsTournamentParticipant", _)
            if qname == "template:sportsTournamentWinner" =>
        {
            d.question = format!(
                "Will {} win the {} {}?",
                get("participant"),
                qget("competition"),
                qget("season")
            );
            d.expiry = opt(qget("resolutionDeadline"));
        }
        // `participant:Brighton`, in a sportsContestResult question.
        ("template:sportsContestParticipant2", _) if qname == "template:sportsContestResult" => {
            d.question = contest(&format!(
                "Will {} win {} vs {}",
                get("participant"),
                qget("participantA"),
                qget("participantB")
            ));
            d.expiry = opt(qget("scheduledStart"));
        }
        ("template:sportsContestDraw2", _) if qname == "template:sportsContestResult" => {
            d.question = contest(&format!(
                "Will {} vs {} end in a draw",
                qget("participantA"),
                qget("participantB")
            ));
            d.expiry = opt(qget("scheduledStart"));
        }
        (
            "template:policyRateIncrease"
            | "template:policyRateDecrease"
            | "template:policyRateNoChange",
            _,
        ) if qname == "template:policyRateDecision" => {
            let verb = match name {
                "template:policyRateIncrease" => "raise",
                "template:policyRateDecrease" => "cut",
                _ => "leave unchanged",
            };
            d.question = format!(
                "Will the {} {} {} at its {} decision ({})?",
                qget("institution"),
                verb,
                qget("policyMeasure"),
                qget("decisionLabel"),
                when(qget("scheduledDecision")),
            );
            d.expiry = opt(qget("scheduledDecision"));
        }
        // `index:1` in a `class:priceBucket|...|priceThresholds:P1,P2` question: the buckets
        // are < P1, [P1, P2) and >= P2 (contract specs).
        ("Recurring Named Outcome", _) if qget("class") == "priceBucket" => {
            let t: Vec<&str> = qget("priceThresholds").split(',').map(str::trim).collect();
            let u = qget("underlying");
            let at = when(qget("expiry"));
            let i: Option<usize> = get("index").parse().ok();
            d.kind = "priceBucket".into();
            d.underlying = opt(u);
            d.expiry = opt(qget("expiry"));
            d.question = match i {
                Some(0) if !t.is_empty() => format!("Will {u} settle below {} at {at}?", t[0]),
                Some(i) if i == t.len() => {
                    format!("Will {u} settle at or above {} at {at}?", t[i - 1])
                }
                Some(i) if i < t.len() => format!(
                    "Will {u} settle at or above {} and below {} at {at}?",
                    t[i - 1],
                    t[i]
                ),
                _ => format!(
                    "Bucket {} of: {}",
                    get("index"),
                    question_title(question.unwrap_or(&Value::Null))
                ),
            };
            d.note = Some(
                "bucket order by index is inferred (index 0 lowest); the docs define the \
                 buckets but not their order"
                    .into(),
            );
        }
        // `other`: the outcome that wins when no named one does.
        _ if question.is_some()
            && question.and_then(|q| q["fallbackOutcome"].as_u64()) == o["outcome"].as_u64() =>
        {
            d.kind = "fallback".into();
            d.question = format!(
                "Will none of the named outcomes win? ({})",
                d.group.as_ref().map_or("", |g| g.1.as_str())
            );
            d.expiry = opt(qget("resolutionDeadline"))
                .or_else(|| opt(qget("expiry")))
                .or_else(|| opt(qget("scheduledStart")))
                .or_else(|| opt(qget("decisionDeadline")));
        }
        _ => {
            d.kind = "unknown".into();
            d.question = if desc.is_empty() {
                name.to_string()
            } else {
                format!("{name}: {desc}")
            };
            if let Some(g) = &d.group {
                d.question = format!("{} (part of: {})", d.question, g.1);
            }
            d.expiry = opt(get("time")).or_else(|| opt(get("expiry")));
        }
    }
    d
}

/// Filters for `list_outcomes`.
#[derive(Debug, Default, Clone)]
pub struct Filter {
    /// Case-insensitive text that must appear in the question, names or description.
    pub query: Option<String>,
    /// Only price outcomes on this asset (`BTC` also matches `xyz:BTC`'s suffix; case ignored).
    pub underlying: Option<String>,
    /// At most this many rows.
    pub limit: usize,
}

/// The `list_outcomes` rows: every USDC outcome of `meta` matching `filter`, soonest expiry
/// first, with each side's mid from `mids` (`allMids`).
pub fn rows(meta: &Value, mids: &Value, filter: &Filter) -> (usize, Vec<Value>) {
    let questions: Vec<&Value> = meta["questions"].as_array().into_iter().flatten().collect();
    let question_of = |id: u64| {
        questions.iter().copied().find(|q| {
            q["fallbackOutcome"].as_u64() == Some(id)
                || q["namedOutcomes"]
                    .as_array()
                    .is_some_and(|n| n.iter().any(|x| x.as_u64() == Some(id)))
        })
    };
    let query = filter.query.as_ref().map(|q| q.to_lowercase());
    let underlying = filter.underlying.as_ref().map(|u| u.to_lowercase());
    let mut out: Vec<(Option<String>, u64, Value)> = Vec::new();
    for o in meta["outcomes"].as_array().into_iter().flatten() {
        let Some(id) = o["outcome"].as_u64() else {
            continue;
        };
        if o["quoteToken"].as_str().is_some_and(|q| q != "USDC") {
            continue;
        }
        let q = question_of(id);
        let d = describe(o, q);
        if let Some(want) = &underlying {
            let Some(u) = d.underlying.as_ref().map(|u| u.to_lowercase()) else {
                continue;
            };
            let base = u.rsplit(':').next().unwrap_or(&u);
            let base = base.split('/').next().unwrap_or(base);
            if &u != want && base != want {
                continue;
            }
        }
        if let Some(want) = &query {
            let hay = format!(
                "{} {} {} {} {} {}",
                d.question,
                d.sides.join(" "),
                o["name"].as_str().unwrap_or_default(),
                o["description"].as_str().unwrap_or_default(),
                o["venue"].as_str().unwrap_or_default(),
                d.group.as_ref().map_or("", |g| g.1.as_str()),
            )
            .to_lowercase();
            if !hay.contains(want.as_str()) {
                continue;
            }
        }
        let mid = |side: u64| -> Option<Decimal> {
            mids[format!("#{}", id * 10 + side)]
                .as_str()
                .and_then(|m| m.parse().ok())
        };
        let sides: Vec<Value> = (0..2u64)
            .map(|s| {
                let enc = id * 10 + s;
                json!({
                    "side": s,
                    "name": d.sides[s as usize],
                    "coin": format!("#{enc}"),
                    "token": format!("+{enc}"),
                    "asset": OUTCOME_ASSET_OFFSET + enc,
                    "mid": mid(s).map(|m| m.normalize().to_string()),
                })
            })
            .collect();
        let mut row = json!({
            "outcome": id,
            "question": d.question,
            "kind": d.kind,
            "sides": sides,
        });
        if let Some(m) = mid(0) {
            match d.range {
                // A scalar side-0 price p implies a settle near low + p × (high − low), if the
                // payout is linear in the range.
                Some((lo, hi)) => {
                    row["impliedSettle"] =
                        json!((lo + m * (hi - lo)).round_dp(2).normalize().to_string());
                }
                None => {
                    row["impliedProbability"] = json!(format!(
                        "{}%",
                        (m * Decimal::ONE_HUNDRED).round_dp(1).normalize()
                    ));
                }
            }
        }
        if let Some(e) = &d.expiry {
            row["expires"] = json!(when(e));
        }
        if let Some(u) = &d.underlying {
            row["underlying"] = json!(u);
        }
        if let Some((id, title)) = &d.group {
            row["group"] = json!({"question": id, "title": title});
        }
        if let Some(v) = o["venue"].as_str() {
            row["venue"] = json!(v);
        }
        if let Some(n) = &d.note {
            row["note"] = json!(n);
        }
        if d.kind == "unknown" {
            row["raw"] = json!({"name": o["name"], "description": o["description"]});
        }
        out.push((d.expiry.clone(), id, row));
    }
    // Soonest first; undated last.
    out.sort_by(|a, b| match (&a.0, &b.0) {
        (Some(x), Some(y)) => x.cmp(y).then(a.1.cmp(&b.1)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.1.cmp(&b.1),
    });
    let total = out.len();
    (
        total,
        out.into_iter()
            .take(filter.limit)
            .map(|(_, _, r)| r)
            .collect(),
    )
}

/// The encoding of an outcome coin `#enc`.
pub fn outcome_enc(coin: &str) -> Option<u64> {
    let digits = coin.strip_prefix('#')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// An outcome price as the books quote it: at most 5 significant figures and 5 decimals.
pub fn outcome_price(px: Decimal) -> Decimal {
    let px = px.round_sf(5).unwrap_or(px).round_dp(5);
    px.normalize()
}

/// The limit price of an outcome market order (mid moved by the slippage): rounded like
/// [`outcome_price`] and kept inside (0, 1).
pub fn outcome_market_price(px: Decimal) -> Decimal {
    outcome_price(px)
        .clamp(Decimal::new(1, 5), Decimal::new(99_999, 5))
        .normalize()
}

/// Checks a price for an outcome side: strictly between 0 and 1, at most 5 significant figures
/// and 5 decimals.
pub fn check_outcome_price(name: &str, text: &str) -> Result<(), String> {
    let px: Decimal = text
        .parse()
        .map_err(|_| format!("\"{name}\" must be a decimal"))?;
    if px <= Decimal::ZERO || px >= Decimal::ONE {
        return Err(format!(
            "\"{name}\" {text}: outcome prices are probabilities, above 0 and below 1"
        ));
    }
    let ok = outcome_price(px);
    if ok != px.normalize() {
        return Err(format!(
            "\"{name}\" {text}: outcome prices have at most 5 significant figures and 5 \
             decimals; nearest is {ok}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from `{"type":"outcomeMeta"}` on mainnet, 2026-12-16 (one of each format).
    fn meta() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/outcomeMeta.json")).unwrap()
    }

    fn by_id(m: &Value, id: u64) -> (Value, Option<Value>) {
        let o = m["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["outcome"] == id)
            .unwrap()
            .clone();
        let q = m["questions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|q| {
                q["fallbackOutcome"] == id
                    || q["namedOutcomes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|x| *x == id)
            })
            .cloned();
        (o, q)
    }

    fn q(id: u64) -> Described {
        let m = meta();
        let (o, q) = by_id(&m, id);
        describe(&o, q.as_ref())
    }

    #[test]
    fn fields_and_times_parse() {
        let f = fields("competition:NBA |season:2026/27|perp:xyz:CL|bare");
        assert_eq!(f["competition"], "NBA");
        assert_eq!(f["perp"], "xyz:CL");
        assert_eq!(f["bare"], "");
        assert_eq!(when("20260504-0600"), "2026-05-04 06:00 UTC");
        assert_eq!(when("soon"), "soon");
        assert!(fields("").is_empty());
    }

    #[test]
    fn recurring_price_binary() {
        let d = q(74061);
        assert_eq!(
            d.question,
            "Will BTC be at or above 44736 at 2026-12-17 06:00 UTC?"
        );
        assert_eq!(d.sides, ["Yes".to_string(), "No".to_string()]);
        assert_eq!(d.underlying.as_deref(), Some("BTC"));
        assert_eq!(d.kind, "priceBinary");
        // The example from the task, in the same format.
        let o = json!({"outcome": 1, "name": "Recurring",
            "description": "class:priceBinary|underlying:BTC|expiry:20260504-0600|targetPrice:78213|period:1d",
            "sideSpecs": [{"name": "Yes"}, {"name": "No"}]});
        assert_eq!(
            describe(&o, None).question,
            "Will BTC be at or above 78213 at 2026-05-04 06:00 UTC?"
        );
    }

    #[test]
    fn templated_prices() {
        let d = q(67577);
        assert_eq!(d.question, "Will ZEC be above 850 at 2026-12-18 08:00 UTC?");
        assert_eq!(d.sides, ["Yes".to_string(), "No".to_string()]);
        assert_eq!(d.kind, "binaryPrice");
        let d = q(53915);
        assert_eq!(
            d.question,
            "Will xyz:CL touch 90 before 2027-01-01 00:00 UTC?"
        );
        assert_eq!(d.underlying.as_deref(), Some("xyz:CL"));
        let d = q(74645);
        assert_eq!(
            d.question,
            "Will BTC/USD be above 42720.68 at 2026-12-16 17:00 UTC?"
        );
        assert!(d.note.unwrap().contains("data.chain.link"));
        let d = q(67562);
        assert_eq!(d.sides, ["Long".to_string(), "Short".to_string()]);
        assert_eq!(d.range, Some((Decimal::from(52000), Decimal::from(54000))));
        assert!(
            d.question
                .starts_with("Where in 52000 to 54000 will BTC be at 2026-12-18 08:00 UTC?")
        );
    }

    #[test]
    fn sports() {
        let d = q(70373);
        assert_eq!(d.sides, ["NOP".to_string(), "NYK".to_string()]);
        assert!(
            d.question
                .starts_with("Will New Orleans Pelicans beat New York Knicks (NBA, Regular Season, starts 2026-12-17 01:00 UTC"),
            "{}",
            d.question
        );
        let d = q(1488);
        assert_eq!(
            d.question,
            "Will Buffalo Bills win the USA National Football League (NFL) 2027?"
        );
        assert_eq!(d.group.as_ref().unwrap().0, 200);
        let d = q(71583);
        assert!(
            d.question.starts_with("Will Brighton win Brighton vs Ipswich Town (English Premier League, Matchday 16, starts 2026-12-20 14:00 UTC"),
            "{}",
            d.question
        );
        let d = q(71584);
        assert!(
            d.question
                .starts_with("Will Brighton vs Ipswich Town end in a draw"),
            "{}",
            d.question
        );
        let d = q(71582);
        assert_eq!(d.kind, "fallback");
        assert!(
            d.question.contains("Brighton vs Ipswich Town"),
            "{}",
            d.question
        );
    }

    #[test]
    fn rates_and_buckets() {
        let d = q(66063);
        assert_eq!(
            d.question,
            "Will the Federal Open Market Committee raise the upper bound of the target range \
             for the federal funds rate at its January 2027 decision (2027-01-27 19:00 UTC)?"
        );
        assert!(q(66061).question.contains("leave unchanged"));
        assert!(q(66062).question.contains(" cut "));
        assert_eq!(
            q(74066).question,
            "Will BTC settle below 43841 at 2026-12-17 06:00 UTC?"
        );
        assert_eq!(
            q(74067).question,
            "Will BTC settle at or above 43841 and below 45631 at 2026-12-17 06:00 UTC?"
        );
        assert_eq!(
            q(74068).question,
            "Will BTC settle at or above 45631 at 2026-12-17 06:00 UTC?"
        );
        assert_eq!(q(74065).kind, "fallback");
    }

    #[test]
    fn unknown_formats_fall_back_to_name_and_description() {
        let o = json!({"outcome": 9, "name": "Will it snow in Lisbon?", "description": "",
                       "sideSpecs": [{"name": "Yes"}, {"name": "No"}]});
        let d = describe(&o, None);
        assert_eq!(d.question, "Will it snow in Lisbon?");
        assert_eq!(d.kind, "unknown");
        let o = json!({"outcome": 9, "name": "template:newThing", "description": "a:1|b:2"});
        let d = describe(&o, None);
        assert_eq!(d.question, "template:newThing: a:1|b:2");
        assert_eq!(d.sides, ["Yes".to_string(), "No".to_string()]);
    }

    #[test]
    fn rows_filter_sort_and_price() {
        let m = meta();
        let mids = json!({"#740610": "0.06825", "#740611": "0.93175", "#675620": "0.5"});
        let all = |f: Filter| rows(&m, &mids, &f);
        let (n, r) = all(Filter {
            underlying: Some("btc".into()),
            limit: 100,
            ..Default::default()
        });
        assert!(n >= 4, "{r:?}");
        assert!(r.iter().all(|r| {
            r["underlying"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("btc")
        }));
        let row = r.iter().find(|r| r["outcome"] == 74061).unwrap();
        assert_eq!(row["impliedProbability"], "6.8%");
        assert_eq!(row["sides"][0]["coin"], "#740610");
        assert_eq!(row["sides"][1]["token"], "+740611");
        assert_eq!(row["sides"][0]["asset"], 100_740_610u64);
        assert_eq!(row["expires"], "2026-12-17 06:00 UTC");
        let scalar = r.iter().find(|r| r["outcome"] == 67562).unwrap();
        assert_eq!(scalar["impliedSettle"], "53000");
        // Sorted by expiry.
        let exp: Vec<&str> = r.iter().filter_map(|r| r["expires"].as_str()).collect();
        assert!(exp.windows(2).all(|w| w[0] <= w[1]), "{exp:?}");
        let (_, r) = all(Filter {
            query: Some("knicks".into()),
            limit: 5,
            ..Default::default()
        });
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["outcome"], 70373);
        let (n, r) = all(Filter {
            limit: 2,
            ..Default::default()
        });
        assert_eq!(r.len(), 2);
        assert_eq!(n, m["outcomes"].as_array().unwrap().len());
    }

    #[test]
    fn outcome_coins_and_prices() {
        assert_eq!(outcome_enc("#740610"), Some(740_610));
        assert_eq!(outcome_enc("#"), None);
        assert_eq!(outcome_enc("#12a"), None);
        assert_eq!(outcome_enc("BTC"), None);
        let p = |s: &str| outcome_price(s.parse().unwrap()).to_string();
        assert_eq!(p("0.932954"), "0.93295");
        assert_eq!(p("0.0933449"), "0.09334");
        assert_eq!(p("0.0034712"), "0.00347");
        assert!(check_outcome_price("price", "0.43289").is_ok());
        assert!(check_outcome_price("price", "0.00025").is_ok());
        assert!(
            check_outcome_price("price", "0.093295")
                .unwrap_err()
                .contains("nearest is 0.0933")
        );
        assert!(check_outcome_price("price", "1").is_err());
        assert!(check_outcome_price("price", "0").is_err());
        let m = |s: &str| outcome_market_price(s.parse().unwrap()).to_string();
        // The No side of the BTC daily (mid 0.93175) bought with 5% slippage.
        assert_eq!(m("0.9783375"), "0.97834");
        assert_eq!(m("1.0291"), "0.99999");
        assert_eq!(m("0.0000002"), "0.00001");
    }
}
