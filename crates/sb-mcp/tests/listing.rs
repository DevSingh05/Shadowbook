//! The registry listings agree with the server: the MCP bundle manifest names every tool, and
//! `server.json`, the README's `mcp-name:` line and the crate version match. The files live at
//! the repository root, so the test passes quietly outside the repository (a packaged crate).

use std::path::PathBuf;

use serde_json::Value;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> Option<String> {
    std::fs::read_to_string(root().join(rel)).ok()
}

#[test]
fn the_bundle_manifest_lists_every_tool() {
    let Some(text) = read("packaging/mcpb/manifest.json") else {
        return;
    };
    let manifest: Value = serde_json::from_str(&text).expect("manifest is JSON");
    let mut listed: Vec<&str> = manifest["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|t| t["name"].as_str().expect("name"))
        .collect();
    let tools = sb_mcp::tool_list();
    let mut served: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    listed.sort_unstable();
    served.sort_unstable();
    assert_eq!(listed, served, "packaging/mcpb/manifest.json tools");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn server_json_matches_the_readme_and_the_version() {
    let (Some(server), Some(readme)) = (read("server.json"), read("README.md")) else {
        return;
    };
    let server: Value = serde_json::from_str(&server).expect("server.json is JSON");
    let name = server["name"].as_str().expect("name");
    // crates.io drops HTML comments, so the line must be visible text.
    let line = format!("`mcp-name: {name}`");
    assert!(
        readme
            .lines()
            .any(|l| l.contains(&line) && !l.contains("<!--")),
        "README needs a visible {line}"
    );
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(server["version"], version);
    for p in server["packages"].as_array().expect("packages") {
        if p["registryType"] == "cargo" {
            assert_eq!(p["identifier"], "shadowbook");
            assert_eq!(p["version"], version);
        }
    }
    assert!(server["description"].as_str().unwrap().len() <= 100);
}
