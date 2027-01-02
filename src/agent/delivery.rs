use super::Turn;
use crate::common::text;
use serde_json::Value;
use std::collections::VecDeque;

// Only a client prompt owns a completion channel and interactive permissions.
// The continuous subscription can also produce turns without a client prompt.
#[derive(Default)]
pub(super) struct Delivery {
    closed: bool,
    seq: u64,
    background: Option<Background>,
    recent: VecDeque<String>,
    // Some until the prompt reply is on the wire. BB otherwise attributes
    // unsolicited text to the still-open client turn.
    pending: Option<Vec<String>>,
}
struct Background {
    id: String,
    input: Option<String>,
    text: String,
}
pub(super) enum Route {
    Closed,
    Ignore,
    Client,
    Publish(String),
}

impl Delivery {
    fn remember(&mut self, id: &str) {
        if self.recent.len() >= 64 {
            self.recent.pop_front();
        }
        self.recent.push_back(id.to_owned());
    }

    pub(super) fn subscribe(&mut self, seq: u64) {
        self.seq = self.seq.max(seq);
    }

    pub(super) fn begin_prompt(&mut self) -> bool {
        if self.closed || self.pending.is_some() {
            return false;
        }
        self.pending = Some(vec![]);
        true
    }

    pub(super) fn finish_prompt(&mut self) -> Vec<String> {
        self.pending.take().unwrap_or_default()
    }

    pub(super) fn background_active(&self) -> bool {
        self.background.is_some()
    }

    pub(super) fn cancel(&mut self, active: Option<&Turn>) {
        self.discard_background();
        if let Some(active) = active
            && let Some(id) = active.turn_id.lock().unwrap().as_deref()
        {
            self.remember(id);
        }
    }

    fn discard_background(&mut self) {
        if let Some(bg) = self.background.take() {
            self.remember(&bg.id);
        }
    }

    // Never replay the prompt, tool payloads or reasoning from a native
    // notification. Publish one assistant message only after success, so
    // pauses between tool calls cannot split a background turn in BB.
    fn background_event(&mut self, kind: &str, p: &Value, input: Option<&str>) -> Route {
        let bg = self.background.as_mut().unwrap();
        if input.is_some() && bg.input.is_some() && input != bg.input.as_deref() {
            return Route::Ignore;
        }
        match kind {
            "model.streaming" if p["kind"] == "text_delta" => {
                let delta = text(&p["delta"]);
                if bg.text.len() + delta.len() <= crate::rpc::MAX_FRAME {
                    bg.text.push_str(delta);
                } else {
                    self.discard_background();
                }
            }
            "turn.failed" | "turn.completed" => {
                let bg = self.background.take().unwrap();
                self.remember(&bg.id);
                if kind == "turn.completed" && matches!(text(&p["resultType"]), "" | "success") {
                    let answer = if bg.text.trim().is_empty() {
                        text(&p["response"]).to_owned()
                    } else {
                        bg.text
                    };
                    if !answer.trim().is_empty() {
                        if let Some(queue) = &mut self.pending {
                            let bytes: usize = queue.iter().map(String::len).sum();
                            if queue.len() < 64 && bytes + answer.len() <= crate::rpc::MAX_FRAME {
                                queue.push(answer);
                            }
                        } else {
                            return Route::Publish(answer);
                        }
                    }
                }
            }
            _ => {}
        }
        Route::Ignore
    }

    pub(super) fn route(&mut self, e: &Value, active: Option<&Turn>, cancelling: bool) -> Route {
        if let Some(seq) = e["seq"].as_u64() {
            if seq <= self.seq {
                return Route::Ignore;
            }
            self.seq = seq;
        }
        if self.closed {
            return Route::Ignore;
        }
        if e["type"] == "session.closed" {
            self.closed = true;
            self.discard_background();
            return Route::Closed;
        }
        if cancelling {
            return Route::Ignore;
        }
        let p = &e["payload"];
        let kind = text(&e["type"]);
        let id = e["turnId"].as_str().filter(|id| !id.is_empty());
        let input = p["inputId"].as_str();
        if id.is_some_and(|id| self.recent.iter().any(|old| old == id)) {
            return Route::Ignore;
        }
        let explicit = p["inputSource"] == "background_task";
        let matches_bg = self.background.as_ref().is_some_and(|bg| {
            id.map_or_else(
                || input.is_some() && input == bg.input.as_deref(),
                |id| id == bg.id,
            )
        });
        if matches_bg {
            return self.background_event(kind, p, input);
        }
        let internal = p["executionKind"] == "controlOnly"
            || (!explicit && p["inputVisibility"] == "model-only");
        if kind == "turn.started" && (active.is_none() || explicit || (internal && input.is_none()))
        {
            if let Some(id) = id {
                if internal {
                    self.remember(id);
                } else {
                    self.discard_background();
                    self.background = Some(Background {
                        id: id.to_owned(),
                        input: input.map(str::to_owned),
                        text: String::new(),
                    });
                }
            }
            return Route::Ignore;
        }
        let Some(active) = active else {
            return Route::Ignore;
        };
        // Check the input BEFORE binding a turn. In particular, a foreign
        // start followed by turnId-only frames cannot claim the next prompt.
        if explicit || p.get("inputId").is_some_and(|v| v != &active.input) {
            return Route::Ignore;
        }
        let mut bound = active.turn_id.lock().unwrap();
        if let Some(id) = id {
            if let Some(known) = bound.as_deref() {
                if known != id {
                    return Route::Ignore;
                }
            } else if kind == "turn.started" || input == Some(&active.input) {
                *bound = Some(id.to_owned());
            } else {
                return Route::Ignore;
            }
        } else if input.is_none() && self.background.is_some() {
            return Route::Ignore;
        }
        if matches!(kind, "turn.completed" | "turn.failed")
            && let Some(id) = bound.as_deref()
        {
            self.remember(id);
        }
        Route::Client
    }
}
