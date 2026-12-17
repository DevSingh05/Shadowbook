//! `shadowbook mcp-clients`: the MCP endpoint's clients. `add` and `rotate` write the clients
//! file (`--http-clients`) and print a token once; nothing here prints a token again.

use sb_mcp::clients::{ClientsFile, Store};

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
/// Clients in the file that have not traded yet are listed too, without an address. Whether a
/// client has a token is shown; the token is not.
pub async fn list(store: &Store, file: &ClientsFile, url: &str, json: bool) -> anyhow::Result<()> {
    let records = store.list().map_err(anyhow::Error::msg)?;
    let tokened = file.names().map_err(anyhow::Error::msg)?;
    let mut names: Vec<&str> = records.iter().map(|r| r.name.as_str()).collect();
    for n in &tokened {
        if !names.contains(&n.as_str()) {
            names.push(n);
        }
    }
    names.sort_unstable();
    let mut rows = Vec::new();
    for name in names {
        let r = records.iter().find(|r| r.name == name);
        let equity = match r {
            Some(r) => Some(sb_mcp::clients::equity(url, &r.address).await),
            None => None,
        };
        rows.push((name, r, tokened.iter().any(|t| t == name), equity));
    }
    if json {
        let list: Vec<serde_json::Value> = rows
            .iter()
            .map(|(name, r, token, eq)| {
                serde_json::json!({"name": name, "address": r.map(|r| &r.address),
                                   "created": r.map(|r| r.created),
                                   "lastSeen": r.and_then(|r| r.last_seen),
                                   "token": token,
                                   "accountValue": eq.as_ref().and_then(|e| e.as_ref().ok())})
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!(
            "no named clients in {} or {}",
            store.dir().display(),
            file.path().display()
        );
        return Ok(());
    }
    println!(
        "{:<20} {:<6} {:<42} {:>10} {:>14}",
        "client", "token", "address", "last seen", "account value"
    );
    for (name, r, token, eq) in rows {
        let eq = match eq {
            None => "-".into(),
            Some(Ok(v)) => v,
            Some(Err(_)) => "unreachable".into(),
        };
        println!(
            "{:<20} {:<6} {:<42} {:>10} {:>14}",
            name,
            if token { "yes" } else { "no" },
            r.map_or("-", |r| r.address.as_str()),
            when(r.and_then(|r| r.last_seen)),
            eq
        );
    }
    Ok(())
}

fn print_token(name: &str, file: &ClientsFile, token: &str) {
    println!("client:  {name}");
    println!("token:   {token}");
    println!("header:  Authorization: Bearer {token}");
    println!();
    println!(
        "This is the only time the token is shown: {} keeps just its SHA-256. A running \
         `shadowbook mcp --http-clients {}` picks the change up at its next request.",
        file.path().display(),
        file.path().display()
    );
}

/// `shadowbook mcp-clients add NAME`.
pub fn add(file: &ClientsFile, name: &str) -> anyhow::Result<()> {
    let token = file.add(name).map_err(anyhow::Error::msg)?;
    print_token(name, file, &token);
    Ok(())
}

/// `shadowbook mcp-clients rotate NAME`: a new token; the old one stops working.
pub fn rotate(file: &ClientsFile, name: &str) -> anyhow::Result<()> {
    let token = file.rotate(name).map_err(anyhow::Error::msg)?;
    print_token(name, file, &token);
    Ok(())
}

/// `shadowbook mcp-clients remove NAME`: takes its token out of the clients file and moves its
/// key and journal aside.
pub fn remove(store: &Store, file: &ClientsFile, name: &str) -> anyhow::Result<()> {
    let dropped = file.drop_client(name).map_err(anyhow::Error::msg)?;
    if dropped {
        println!("removed {name}'s token from {}", file.path().display());
    }
    if !store.exists(name) {
        anyhow::ensure!(dropped, "no client named {name}");
        return Ok(());
    }
    let to = store.remove(name).map_err(anyhow::Error::msg)?;
    println!(
        "removed {name}: its key and journal are in {} (the name starts with a new account next \
         time; a running server forgets it at its next request)",
        to.display()
    );
    Ok(())
}
