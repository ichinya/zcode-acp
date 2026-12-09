use crate::common::text;
use serde_json::{Value, json};

fn tool_kind(name: &str) -> &'static str {
    match name.to_ascii_lowercase().as_str() {
        "bash" | "powershell" => "execute",
        "read" => "read",
        "edit" | "write" | "multiedit" => "edit",
        "glob" | "grep" | "websearch" => "search",
        "webfetch" => "fetch",
        _ => "other",
    }
}

// ZCode supplies the actual changed hunks after a successful Edit or Write.
// Build the two sides from the hunks, without reading the filesystem.
fn diff_content(display: &Value) -> Option<Value> {
    if display["kind"] != "file_diff" {
        return None;
    }
    let path = display["filePath"].as_str()?;
    let hunks = display["structuredPatch"].as_array()?;
    let mut before = Vec::new();
    let mut after = Vec::new();
    for hunk in hunks {
        for line in hunk["lines"].as_array()? {
            let line = line.as_str()?;
            if let Some(value) = line.strip_prefix(' ') {
                before.push(value);
                after.push(value);
            } else if let Some(value) = line.strip_prefix('-') {
                before.push(value);
            } else if let Some(value) = line.strip_prefix('+') {
                after.push(value);
            }
        }
    }
    if before.is_empty() && after.is_empty() {
        return None;
    }
    Some(json!({"type":"diff","path":path,"oldText":before.join("\n"),"newText":after.join("\n")}))
}

pub fn update(p: &Value, first: bool) -> Value {
    let result = p.get("result").filter(|v| !v.is_null());
    let status = match text(&p["kind"]) {
        "result" if result.is_some_and(|r| r["success"] == false) => "failed",
        "result" => "completed",
        "error" => "failed",
        "scheduled" | "tool_call" => "pending",
        _ => "in_progress",
    };
    let mut update = json!({"sessionUpdate":if first {"tool_call"} else {"tool_call_update"},
        "toolCallId":p["toolCallId"],"status":status});
    if first || p["toolName"].is_string() {
        let name = p["toolName"].as_str().unwrap_or("ZCode tool");
        update["title"] = json!(name);
        update["kind"] = json!(tool_kind(name));
    }
    if let Some(input) = p.get("input").filter(|v| !v.is_null()) {
        update["rawInput"] = input.clone();
        if let Some(path) = ["file_path", "filePath", "path"]
            .iter()
            .find_map(|k| input[k].as_str())
        {
            update["locations"] = json!([{"path":path}]);
        }
    }
    if let Some(output) = result.or_else(|| p.get("error")) {
        update["rawOutput"] = output.clone();
        let mut content = Vec::new();
        if status == "completed"
            && let Some(diff) = diff_content(&output["display"])
        {
            content.push(diff);
        }
        if let Some(body) = output["content"]
            .as_str()
            .or_else(|| output["message"].as_str())
            .or_else(|| output.as_str())
        {
            content.push(json!({"type":"content","content":{"type":"text","text":body}}));
        }
        if !content.is_empty() {
            update["content"] = json!(content);
        }
    }
    update
}
