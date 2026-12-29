use crate::common::{Env, read_json, storage_root, text};
use serde_json::{Value, json};

// An explicit nonempty list replaces the CLI's settings. Leave the native
// fallback intact for clients that supply no servers.
pub fn merge_user_servers(servers: &mut Vec<Value>, env: &Env) {
    if servers.is_empty() || env.get("ZCODE_NATIVE_USER_MCP").map(String::as_str) != Some("1") {
        return;
    }
    let path = storage_root(env).join("cli/config.json");
    if !path.is_absolute() {
        return;
    }
    let Ok(config) = read_json(path) else { return };
    let mcp = &config["mcp"];
    if mcp["enabled"] == false {
        return;
    }
    let Some(entries) = mcp["servers"].as_object() else {
        return;
    };
    for (name, entry) in entries {
        if name.trim().is_empty() || servers.iter().any(|server| server["name"] == *name) {
            continue;
        }
        if let Some(server) = user_server(name, entry) {
            servers.push(server);
        }
    }
}

fn pairs(value: Option<&Value>) -> Option<Vec<Value>> {
    let Some(value) = value else {
        return Some(Vec::new());
    };
    value
        .as_object()?
        .iter()
        .map(|(name, value)| {
            if name.trim().is_empty() {
                return None;
            }
            Some(json!({"name": name, "value": value.as_str()?}))
        })
        .collect()
}

fn user_server(name: &str, entry: &Value) -> Option<Value> {
    if ["enabled", "enable"]
        .iter()
        .any(|key| entry.get(*key).is_some_and(|v| v != true))
    {
        return None;
    }
    // Sharing is opt-in in the local profile. Client-supplied bridges can
    // carry session-specific permissions and must stay session-scoped.
    let isolation = if entry["isolation"] == "workspace" {
        "workspace"
    } else {
        "session"
    };
    let mut server = json!({"name":name, "scope":"user", "isolation":isolation});
    let transport = match entry.get("type") {
        Some(value) => value.as_str()?,
        None if entry["command"].is_string() => "stdio",
        None => "http",
    };
    match transport {
        "stdio" => {
            if text(&entry["command"]).trim().is_empty() {
                return None;
            }
            server["command"] = entry["command"].clone();
            let args = entry.get("args").cloned().unwrap_or_else(|| json!([]));
            if !args.as_array()?.iter().all(Value::is_string) {
                return None;
            }
            server["args"] = args;
            server["env"] = Value::Array(pairs(
                entry.get("env").or_else(|| entry.get("environment")),
            )?);
            if !text(&entry["cwd"]).trim().is_empty() {
                server["cwd"] = entry["cwd"].clone();
            }
        }
        "http" | "remote" | "sse" => {
            let url = url::Url::parse(entry["url"].as_str()?).ok()?;
            if !matches!(url.scheme(), "http" | "https") {
                return None;
            }
            server["type"] = json!(if transport == "sse" { "sse" } else { "http" });
            server["url"] = entry["url"].clone();
            server["headers"] = Value::Array(pairs(
                entry.get("headers").or_else(|| entry.get("http_headers")),
            )?);
            if let Some(oauth) = entry.get("oauth") {
                if !matches!(
                    text(&oauth["type"]),
                    "client_credentials" | "authorization_code"
                ) {
                    return None;
                }
                server["oauth"] = oauth.clone();
            }
        }
        _ => return None,
    }
    if entry["alwaysLoad"].is_boolean() {
        server["alwaysLoad"] = entry["alwaysLoad"].clone();
    }
    if matches!(
        text(&entry["protocolVersion"]),
        "legacy" | "auto" | "2026-07-28"
    ) {
        server["protocolVersion"] = entry["protocolVersion"].clone();
    }
    if entry["timeoutMs"].as_u64().is_some_and(|n| n > 0) {
        server["timeoutMs"] = entry["timeoutMs"].clone();
    }
    Some(server)
}
