use crate::{common::text, rpc::Peer};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

// User decisions must never go through session/request_permission: a client
// may auto-allow tool permissions in full access or remember a previous grant.
pub(crate) async fn ask(client: Option<&Peer>, p: &Value, cancel: &CancellationToken) -> Value {
    let Some(client) = client else {
        return json!({"action":"cancel","reason":"This ACP client does not support interactive forms (elicitation/create)."});
    };
    let Some(params) = form(p) else {
        return json!({"action":"cancel","reason":"Unsupported ZCode user input form."});
    };
    if cancel.is_cancelled() {
        return json!({"action":"cancel"});
    }
    match client
        .request(
            "elicitation/create",
            params,
            Duration::from_secs(600),
            Some(cancel),
        )
        .await
    {
        Ok(reply) if !cancel.is_cancelled() => {
            resolve(p, &reply).unwrap_or_else(|| json!({"action":"cancel"}))
        }
        _ => json!({"action":"cancel"}),
    }
}

fn form(p: &Value) -> Option<Value> {
    let mut fields = json!({});
    let mut required = vec![];
    let message = match text(&p["toolName"]) {
        "ExitPlanMode" if p["schema"]["interaction"] == "plan_approval" => {
            let plan = text(&p["input"]["plan"]).trim();
            let prompt = text(&p["prompt"]).trim();
            let detail = if plan.is_empty() { prompt } else { plan };
            fields["answer"] = json!({
                "type":"string","title":"Exit plan mode and start implementation?",
                "oneOf":[{"const":"approve","title":"Approve"},{"const":"decline","title":"Decline"},
                         {"const":"other","title":"Request changes"}]
            });
            fields["answer_other"] = json!({"type":"string","title":"Requested changes"});
            required.push("answer".to_owned());
            format!("Review this implementation plan.\n\n{detail}")
        }
        "AskUserQuestion" if p["schema"]["interaction"].is_null() => {
            let questions = p["questions"].as_array()?;
            if questions.is_empty() {
                return None;
            }
            for (index, q) in questions.iter().enumerate() {
                let key = format!("answer_{index}");
                let title = q["question"].as_str()?.trim();
                if title.is_empty() {
                    return None;
                }
                let mut field = json!({"type":"string","title":title});
                let mut choices = Vec::new();
                for opt in q["options"].as_array()? {
                    let label = opt["label"].as_str()?;
                    let value = opt["value"].as_str().unwrap_or(label);
                    if value.trim().is_empty() || label.trim().is_empty() {
                        return None;
                    }
                    let mut choice = json!({"const":value,"title":label});
                    let description = [text(&opt["description"]), text(&opt["preview"])]
                        .into_iter()
                        .filter(|s| !s.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    if !description.is_empty() {
                        choice["description"] = json!(description);
                    }
                    choices.push(choice);
                }
                if !choices.is_empty() {
                    // BB folds an optional companion field into the choice's free-text input.
                    if !choices.iter().any(|c| c["const"] == "other") {
                        choices.push(json!({"const":"other","title":"Other"}));
                        fields[format!("{key}_other")] = json!({"type":"string","title":"Other"});
                    }
                    if q["multiSelect"] == true {
                        field["type"] = json!("array");
                        field["items"] = json!({"anyOf":choices});
                    } else {
                        field["oneOf"] = json!(choices);
                    }
                }
                fields[&key] = field;
                required.push(key);
            }
            text(&p["prompt"]).to_owned()
        }
        _ => return None,
    };
    Some(
        json!({"sessionId":p["sessionId"],"mode":"form","message":message,
        "requestedSchema":{"type":"object","properties":fields,"required":required}}),
    )
}

fn resolve(p: &Value, reply: &Value) -> Option<Value> {
    match text(&reply["action"]) {
        "decline" => return Some(json!({"action":"decline"})),
        "accept" => (),
        _ => return None,
    }
    let content = &reply["content"];
    if p["toolName"] == "ExitPlanMode" {
        return match text(&content["answer"]) {
            "approve" => {
                if let Some(feedback) = content.get("answer_other")
                    && !feedback.as_str()?.trim().is_empty()
                {
                    return None;
                }
                Some(json!({"action":"accept","content":{"answer":"approve"}}))
            }
            "decline" => Some(json!({"action":"decline"})),
            "other" => {
                let feedback = content["answer_other"].as_str()?.trim();
                // ZCode trims feedback and interprets the literal "approve" as consent.
                if feedback.is_empty() || feedback == "approve" {
                    return None;
                }
                Some(json!({"action":"accept","content":{"answer":feedback}}))
            }
            _ => None,
        };
    }

    let mut answers = json!({});
    for (index, q) in p["questions"].as_array()?.iter().enumerate() {
        let key = format!("answer_{index}");
        let options = q["options"].as_array()?;
        let answer = &content[&key];
        let selected = if q["multiSelect"] == true && !options.is_empty() {
            answer.as_array()?.as_slice()
        } else {
            std::slice::from_ref(answer)
        };
        let mut values = vec![];
        for item in selected {
            let value = item.as_str()?;
            if value.trim().is_empty() {
                return None;
            }
            if options.is_empty()
                || options
                    .iter()
                    .any(|o| o["value"].as_str().unwrap_or(text(&o["label"])) == value)
            {
                values.push(value);
            } else if value != "other" {
                return None;
            }
        }
        if !options.is_empty()
            && let Some(other) = content[format!("{key}_other")]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            values.push(other);
        }
        let question = q["question"].as_str()?;
        if values.is_empty() || answers.get(question).is_some() {
            return None;
        }
        answers[question] = json!(values.join(", "));
    }
    Some(json!({"action":"accept","content":{"answers":answers}}))
}
