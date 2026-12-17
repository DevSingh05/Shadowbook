//! The MCP endpoint's clients: the operator's clients file (`--http-clients`) and the
//! `shadowbook mcp-clients` view of who has an account.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context;
use rust_decimal::Decimal;
use sb_mcp::RiskLimits;
use sb_mcp::clients::{ClientSpec, Store};
use serde::Deserialize;

/// A clients file:
///
/// ```toml
/// [clients.alice]
/// token = "a long random string"
/// max_order_notional = "500"     # optional: any limit here replaces the endpoint's
/// coins = ["BTC", "ETH"]
/// ```
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientsFile {
    #[serde(default)]
    clients: BTreeMap<String, ClientEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientEntry {
    token: String,
    max_order_notional: Option<Decimal>,
    coins: Option<Vec<String>>,
    max_position_notional: Option<Decimal>,
    max_leverage: Option<u64>,
    max_open_orders: Option<usize>,
    price_band_bps: Option<u64>,
}

/// Reads the clients file; each client's limits are the endpoint's with the file's overrides.
pub fn load(path: &Path, endpoint: &RiskLimits) -> anyhow::Result<Vec<ClientSpec>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            eprintln!(
                "shadowbook mcp: warning: {} holds tokens and is readable by others (chmod 600 it)",
                path.display()
            );
        }
    }
    let file: ClientsFile =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    anyhow::ensure!(
        !file.clients.is_empty(),
        "{}: no [clients.<name>] tables",
        path.display()
    );
    Ok(file
        .clients
        .into_iter()
        .map(|(name, c)| {
            let overridden = c.max_order_notional.is_some()
                || c.coins.is_some()
                || c.max_position_notional.is_some()
                || c.max_leverage.is_some()
                || c.max_open_orders.is_some()
                || c.price_band_bps.is_some();
            let limits = overridden.then(|| RiskLimits {
                max_order_notional: c.max_order_notional.or(endpoint.max_order_notional),
                coins: c.coins.or_else(|| endpoint.coins.clone()),
                max_position_notional: c.max_position_notional.or(endpoint.max_position_notional),
                max_leverage: c.max_leverage.or(endpoint.max_leverage),
                max_open_orders: c.max_open_orders.or(endpoint.max_open_orders),
                price_band_bps: c.price_band_bps.or(endpoint.price_band_bps),
            });
            ClientSpec {
                name,
                token: c.token,
                limits,
            }
        })
        .collect())
}

fn when(ms: Option<u64>) -> String {
    let Some(ms) = ms else {
        return "-".into();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let secs = now.saturating_sub(ms) / 1000;
    match secs {
        0..60 => format!("{secs}s ago"),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86_400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

/// `shadowbook mcp-clients`: every named client, its account, when it was last seen and its
/// account value on the exchange at `url`.
pub async fn list(store: &Store, url: &str, json: bool) -> anyhow::Result<()> {
    let records = store.list().map_err(anyhow::Error::msg)?;
    let mut rows = Vec::new();
    for r in &records {
        let equity = sb_mcp::clients::equity(url, &r.address).await;
        rows.push((r, equity));
    }
    if json {
        let list: Vec<serde_json::Value> = rows
            .iter()
            .map(|(r, eq)| {
                serde_json::json!({"name": r.name, "address": r.address, "created": r.created,
                                   "lastSeen": r.last_seen, "accountValue": eq.as_ref().ok()})
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("no named clients in {}", store.dir().display());
        return Ok(());
    }
    println!(
        "{:<20} {:<42} {:>10} {:>14}",
        "client", "address", "last seen", "account value"
    );
    for (r, eq) in rows {
        let eq = eq.unwrap_or_else(|_| "unreachable".into());
        println!(
            "{:<20} {:<42} {:>10} {:>14}",
            r.name,
            r.address,
            when(r.last_seen),
            eq
        );
    }
    Ok(())
}

/// `shadowbook mcp-clients remove NAME`.
pub fn remove(store: &Store, name: &str) -> anyhow::Result<()> {
    let to = store.remove(name).map_err(anyhow::Error::msg)?;
    println!(
        "removed {name}: its key and journal are in {} (the name starts with a new account next \
         time; a running server forgets it at its next request)",
        to.display()
    );
    Ok(())
}
