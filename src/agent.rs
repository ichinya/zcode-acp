mod delivery;
use crate::{
    account::Account,
    common::*,
    config::Config,
    models,
    native::Native,
    projects,
    rpc::{Event, Peer},
    state::{State, valid_id},
};
use delivery::{Delivery, Route};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, Notify, oneshot};
use tokio_util::sync::CancellationToken;

pub struct Agent {
    config: Config,
    pub client: Option<Arc<Peer>>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    creating: Mutex<HashSet<String>>,
    form_elicitation: AtomicBool,
    closed: AtomicBool,
}
pub struct Session {
    _remote_lock: Option<std::fs::File>,
    pub id: String,
    cwd: PathBuf,
    pub native: Native,
    pub account: Mutex<Account>,
    snapshot: Mutex<Value>,
    state: Mutex<State>,
    active: Mutex<Option<Arc<Turn>>>,
    delivery: Mutex<Delivery>,
    closing: AtomicBool,
    cancelling: AtomicBool,
    cancel_operations: Mutex<()>,
    operations: Mutex<()>,
}
struct Turn {
    input: String,
    turn_id: StdMutex<Option<String>>,
    input_requests: StdMutex<HashSet<String>>,
    tools: StdMutex<HashSet<String>>,
    emitted: AtomicBool,
    cancelled: AtomicBool,
    cancel: CancellationToken,
    done: StdMutex<Option<oneshot::Sender<Result<Value>>>>,
    sending: AtomicBool,
    sent: Notify,
}
pub(crate) fn mcp_servers(value: &Value) -> Result<Vec<Value>> {
    if !value.is_null() && !value.is_array() {
        return Err(Error::invalid("mcpServers must be an array"));
    }
    // Keep the first definition, consistent with client precedence when
    // adding servers from the local profile. Never combine credentials.
    let mut names = HashSet::new();
    let servers = list(value).iter().filter(|server| {
        server["name"]
            .as_str()
            .is_none_or(|name| names.insert(name))
    });
    Ok(servers.map(|server| {
        let array = |key: &str| server.get(key).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!([]));
        if server["type"] == "http" || server["type"] == "sse" {
            json!({"name":server["name"],"type":server["type"],"url":server["url"],"headers":array("headers"),"isolation":"session"})
        } else {
            json!({"name":server["name"],"command":server["command"],"args":array("args"),"env":array("env"),"isolation":"session"})
        }
    }).collect())
}
fn hidden(v: &Value) -> bool {
    v["ignored"] == true
        || v["inputPresentation"]["transcriptVisibility"] == "hidden"
        || v["visibility"] == "model-only"
        || v["inputVisibility"] == "model-only"
        || v["metadata"]["visibility"] == "model-only"
        || v["metadata"]["inputPresentation"]["transcriptVisibility"] == "hidden"
}

impl Session {
    async fn interactive_turn(&self, p: &Value) -> Option<Arc<Turn>> {
        let delivery = self.delivery.lock().await;
        let active = self.active.lock().await.clone()?;
        let bound = active.turn_id.lock().unwrap().clone();
        if self.closing.load(Ordering::Acquire)
            || active.cancel.is_cancelled()
            || p["sessionId"] != self.id
            || p.get("inputId").is_some_and(|v| v != &active.input)
            || p["inputSource"] == "background_task"
            || match p["turnId"].as_str() {
                Some(id) => bound.as_deref() != Some(id),
                None => {
                    p["inputId"] != active.input
                        && (delivery.background_active() || bound.is_some())
                        && !active
                            .tools
                            .lock()
                            .unwrap()
                            .contains(text(&p["toolCallId"]))
                }
            }
        {
            return None;
        }
        Some(active)
    }
    async fn finish(&self, result: Result<Value>) {
        if let Some(active) = self.active.lock().await.take() {
            active.cancel.cancel();
            if let Some(tx) = active.done.lock().unwrap().take() {
                let _ = tx.send(result);
            }
        }
    }
    async fn accept(&self, mut changed: Value) -> Result<()> {
        if changed.get("settings").is_none() {
            changed = self
                .native
                .request(
                    "session/read",
                    json!({"sessionId":self.id,"messageLimit":1}),
                )
                .await?;
        }
        let mut snapshot = self.snapshot.lock().await;
        let mut available = list(&snapshot["settings"]["model"]["available"]).to_vec();
        for m in list(&changed["settings"]["model"]["available"]) {
            if let Some(old) = available
                .iter_mut()
                .find(|a| models::model_id(&a["ref"]) == models::model_id(&m["ref"]))
            {
                *old = m.clone();
            } else {
                available.push(m.clone());
            }
        }
        changed["settings"]["model"]["available"] = json!(available);
        *snapshot = changed;
        Ok(())
    }
}
impl Agent {
    pub fn new(config: Config, client: Option<Arc<Peer>>) -> Arc<Self> {
        Arc::new(Self {
            config,
            client,
            sessions: Mutex::new(HashMap::new()),
            creating: Mutex::new(HashSet::new()),
            form_elicitation: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        })
    }
    fn restricted(&self) -> bool {
        self.config.permission.as_deref() == Some("accept-edits")
    }
    pub async fn dispatch(
        self: &Arc<Self>,
        peer: &Peer,
        method: &str,
        params: Value,
        id: Option<Value>,
    ) {
        let prompt = if method == "session/prompt" {
            self.sessions
                .lock()
                .await
                .get(text(&params["sessionId"]))
                .cloned()
        } else {
            None
        };
        let result = if let Some(s) = &prompt {
            let mut delivery = s.delivery.lock().await;
            if !delivery.begin_prompt() {
                if let Some(id) = id {
                    let _ = peer
                        .error(id, Error::invalid("A turn is already in progress"))
                        .await;
                }
                return;
            }
            drop(delivery);
            self.prompt(s.clone(), params).await
        } else if method == "session/prompt" {
            Err(Error::invalid("Unknown native session"))
        } else {
            self.handle(method, params).await
        };
        let delivery = match &prompt {
            Some(s) => Some(s.delivery.lock().await),
            None => None,
        };
        if let Some(id) = id {
            let _ = match result {
                Ok(v) => peer.reply(id, v).await,
                Err(e) => peer.error(id, e).await,
            };
        }
        if let (Some(s), Some(mut delivery)) = (&prompt, delivery) {
            for answer in delivery.finish_prompt() {
                self.publish(s, answer).await;
            }
        }
    }
    async fn handle(self: &Arc<Self>, method: &str, p: Value) -> Result<Value> {
        if method == "initialize" {
            self.form_elicitation.store(
                p["clientCapabilities"]["elicitation"]["form"].is_object(),
                Ordering::Release,
            );
            let remote = self.config.command == "serve";
            return Ok(json!({
                "protocolVersion":1,
                "agentInfo":{"name":"zcode-cli-acp","title":"ZCode CLI (ACP)","version":env!("CARGO_PKG_VERSION")},
                "agentCapabilities":{
                    "loadSession":true,"sessionCapabilities":{"list":{}},
                    "promptCapabilities":{"image":false,"audio":false,"embeddedContext":true},
                    "mcpCapabilities":{"http":!remote,"sse":!remote},
                    "_meta":{"zcode":{"modelList":true,"projectList":remote,"projectSelection":remote,"desktopProjects":self.config.network.desktop_projects,"desktopResume":false,
                        "methods":if remote{json!(["model/list","project/list"])}else{json!(["model/list"])}
                    }}
                },"authMethods":[]
            }));
        }
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::new("Agent is closed"));
        }
        match method {
            "session/list" => {
                let config = self.config.clone();
                return tokio::task::spawn_blocking(move || {
                    crate::state::list_sessions(&config, &p)
                })
                .await
                .map_err(|_| Error::new("Session listing failed"))?;
            }
            "project/list" | "_zcode/project/list" if self.config.command == "serve" => {
                return Ok(projects::list_projects(
                    &self.config.current_projects().await?,
                ));
            }
            "model/list" | "_zcode/model/list" => {
                projects::selected(&self.config.current_projects().await?, &p)?;
                return models::discover(&self.config.env).await;
            }
            _ => {}
        }
        if method == "session/new" || method == "session/load" {
            return self.open(p, method == "session/load").await;
        }
        if ![
            "session/cancel",
            "session/close",
            "session/set_mode",
            "session/set_model",
            "session/set_config_option",
        ]
        .contains(&method)
        {
            return Err(Error {
                code: -32601,
                message: format!("Method not found: {method}"),
            });
        }
        let id = text(&p["sessionId"]);
        let s = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| Error::invalid("Unknown native session"))?;
        match method {
            "session/cancel" => {
                self.cancel(&s).await?;
                Ok(json!({}))
            }
            "session/close" => {
                self.end(&s).await?;
                Ok(json!({}))
            }
            _ => self.configure(&s, method, &p).await,
        }
    }
    async fn open(self: &Arc<Self>, mut p: Value, resume: bool) -> Result<Value> {
        if self.config.command == "serve" {
            if !p.is_object() {
                return Err(Error::invalid("Expected session parameters"));
            }
            if resume && text(&p["sessionId"]).starts_with(crate::desktop::PREFIX) {
                return Err(Error::invalid(
                    "Desktop tasks are read-only. Continue in ZCode Desktop or create a new ACP session in the project.",
                ));
            }
            let projects = self.config.current_projects().await?;
            let project = projects::resolve(&projects, &p, resume, &self.config.env)?;
            p["cwd"] = json!(project.cwd);
            p["mcpServers"] = json!([]);
        }
        let cwd = PathBuf::from(
            p["cwd"]
                .as_str()
                .ok_or_else(|| Error::invalid("cwd must be an existing absolute directory"))?,
        );
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(Error::invalid("cwd must be an existing absolute directory"));
        }
        let cwd = absolute(cwd)?;
        let id = if resume {
            text(&p["sessionId"]).to_owned()
        } else {
            format!("bb-native-{}", uuid::Uuid::new_v4())
        };
        if !valid_id(&id) {
            return Err(Error::invalid(
                "Only sessions created by this adapter can be resumed",
            ));
        }
        {
            let mut creating = self.creating.lock().await;
            let sessions = self.sessions.lock().await;
            if self.config.command == "serve" && sessions.len() + creating.len() >= 8 {
                return Err(Error::new(
                    "Close a remote session before opening another (maximum 8 per connection)",
                ));
            }
            if sessions.contains_key(&id) || !creating.insert(id.clone()) {
                return Err(Error::invalid("Session is already open"));
            }
        }
        let result = self.open_inner(&id, cwd, p, resume).await;
        self.creating.lock().await.remove(&id);
        result
    }
    async fn open_inner(
        self: &Arc<Self>,
        id: &str,
        cwd: PathBuf,
        p: Value,
        resume: bool,
    ) -> Result<Value> {
        let state = State::prepare(id, &cwd, resume, &self.config.env).await?;
        let remote_lock = if self.config.command == "serve" {
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(state.directory.join("remote.lock"))?;
            lock.try_lock().map_err(|err| match err {
                std::fs::TryLockError::WouldBlock => {
                    Error::new("This remote session is already in use. Retry after disconnect.")
                }
                std::fs::TryLockError::Error(_) => {
                    Error::new("Cannot lock remote ACP session storage.")
                }
            })?;
            Some(lock)
        } else {
            None
        };
        let (native, mut events) =
            Native::spawn(&cwd, &state.environment(&self.config.env)).await?;
        let account = Account::new(native.env.clone())?;
        let s = Arc::new(Session {
            _remote_lock: remote_lock,
            id: id.into(),
            cwd,
            native,
            account: Mutex::new(account),
            snapshot: Mutex::new(Value::Null),
            state: Mutex::new(state),
            active: Mutex::new(None),
            delivery: Mutex::default(),
            closing: AtomicBool::new(false),
            cancelling: AtomicBool::new(false),
            cancel_operations: Mutex::new(()),
            operations: Mutex::new(()),
        });
        let weak = Arc::downgrade(&s);
        let a = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(e) = events.recv().await {
                let (Some(s), Some(a)) = (weak.upgrade(), a.upgrade()) else {
                    break;
                };
                match e {
                    Event::Closed => {
                        s.finish(Err(Error::new("ZCode app-server connection closed")))
                            .await;
                        break;
                    }
                    Event::Message(m) => {
                        if let Some(id) = m.get("id") {
                            let s = s.clone();
                            let id = id.clone();
                            if m["method"] == "interaction/requestUserInput" {
                                a.dispatch_user_input(&s, id, m).await;
                                continue;
                            }
                            let turn = if m["method"] == "interaction/requestPermission" {
                                s.interactive_turn(&m["params"]).await
                            } else {
                                None
                            };
                            tokio::spawn(async move {
                                let result = a
                                    .interaction(&s, text(&m["method"]), m["params"].clone(), turn)
                                    .await;
                                let _ = match result {
                                    Ok(v) => s.native.peer.reply(id, v).await,
                                    Err(e) => s.native.peer.error(id, e).await,
                                };
                            });
                        } else if m["method"] == "session/event" {
                            a.event(&s, &m["params"]).await;
                        }
                    }
                }
            }
        });
        let result=async{
            if let Some(overlay)=s.account.lock().await.initialize().await?{s.native.request("provider/updateAccountConfig",overlay).await?;}
            let default=if self.config.permission.as_deref()==Some("full"){"yolo"}else if self.restricted(){"edit"}else{"build"};let mode=self.config.env.get("ZCODE_NATIVE_MODE").map(String::as_str).unwrap_or(default);
            if !["build","plan","edit","yolo"].contains(&mode){return Err(Error::invalid("ZCODE_NATIVE_MODE must be build, plan, edit or yolo"));}
            if self.restricted()&&mode=="yolo"{return Err(Error::invalid("Full access requires BB full permissions"));}
            let mut persisted=resume;if resume{let native=s.native.request("session/list",json!({"sessionIds":[id]})).await?;persisted=list(&native["sessions"]).iter().any(|v|v["sessionId"]==id);if !persisted&&s.state.lock().await.saved["inputSubmitted"]!=false{return Err(Error::new("Native history is missing after an input was attempted or its outcome is unknown; no new session was created and nothing was resent"));}}
            let mut mcp = mcp_servers(&p["mcpServers"])?;
            crate::mcp::merge_user_servers(&mut mcp, &self.config.env);
            let mut params=json!({"sessionId":id,"workspace":workspace(&s.cwd),"mcpServers":mcp});if !persisted{
                let saved=s.state.lock().await;let initial=if resume{saved.saved["preferences"]["mode"].as_str().unwrap_or(mode)}else{mode};params["mode"]=json!(if self.restricted()&&initial=="yolo"{"edit"}else{initial});params["persistence"]=json!("immediate");params["titleGenerationEnabled"]=json!(false);if resume&&!saved.saved["preferences"]["model"].is_null(){params["model"]=saved.saved["preferences"]["model"].clone();}
            }
            let snapshot=s.native.request(if persisted{"session/resume"}else{"session/create"},params).await?;
            if snapshot["session"]["sessionId"]!=id{return Err(Error::new("Native server returned a different session identity"));}
            if !snapshot["settings"].is_object(){return Err(Error::new("Invalid native session snapshot"));}
            if let Some(error) = &s.account.lock().await.login_error {
                let available = list(&snapshot["settings"]["model"]["available"]);
                if !available.iter().any(|model| model.get("disabledReason").is_none_or(Value::is_null)
                    && !text(&model["ref"]["providerId"]).starts_with("account:")) {
                    return Err(error.clone());
                }
            }
            *s.snapshot.lock().await=snapshot;
            let current = {
                let snapshot = s.snapshot.lock().await;
                let account = s.account.lock().await;
                let model = &snapshot["settings"]["model"];
                if model["current"].is_null() || (!resume && !account.allows_model(&model["current"])) {
                    list(&model["available"]).iter().find(|m| m.get("disabledReason").is_none_or(Value::is_null) && account.allows_model(&m["ref"])).cloned()
                } else {
                    None
                }
            };
            if let Some(model)=current{s.accept(s.native.request("session/setModel",json!({"sessionId":id,"model":models::selection(&model)})).await?).await?;}
            let unsafe_mode=self.restricted()&&s.snapshot.lock().await["settings"]["mode"]["current"]=="yolo";if unsafe_mode{s.accept(s.native.request("session/setMode",json!({"sessionId":id,"mode":"edit"})).await?).await?;}
            {
                let snapshot=s.snapshot.lock().await;
                let mut state=s.state.lock().await;
                let mut patch=json!({"ready":true});
                if !resume && self.config.network.desktop_projects
                    && let Some(title)=p.pointer("/_meta/zcode/title").and_then(Value::as_str).map(str::trim).filter(|s|!s.is_empty()){
                    patch["title"]=json!(title.chars().take(512).collect::<String>());
                }
                state.save(patch)?;
                state.preferences(&snapshot)?;
            }
            if self.closed.load(Ordering::Acquire){return Err(Error::new("Agent is closed"));}self.sessions.lock().await.insert(id.into(),s.clone());
            let mut delivery = s.delivery.lock().await;
            let subscribed=s.native.request("session/subscribe",json!({"sessionId":id,"deliveryKind":"desktop-continuous","includeSnapshot":false})).await?;
            delivery.subscribe(subscribed["eventSeq"].as_u64().unwrap_or(0));
            if resume {
                let snapshot = s.snapshot.lock().await;
                let mut seen = HashSet::new();
                for m in list(&snapshot["messages"]) {
                    let info = &m["info"];
                    let user = info["role"] == "user";
                    if (!user && info["role"] != "assistant") || hidden(info) || hidden(m)
                        || (user && (info["source"] == "background_task" || info["inputSource"] == "background_task"))
                        || info["id"].as_str().is_some_and(|id| !seen.insert(id)) {continue;}
                    for part in list(&m["parts"]) {
                        if hidden(part) || (user && part["synthetic"] == true) {continue;}
                        let kind = match text(&part["type"]) {
                            "reasoning" => "agent_thought_chunk",
                            "text" if user => "user_message_chunk",
                            "text" => "agent_message_chunk",
                            _ => continue,
                        };
                        self.update(id,json!({"sessionUpdate":kind,"content":{"type":"text","text":part["text"]}})).await;
                    }
                }
            }
            drop(delivery);
            let mut response=models::state(&*s.snapshot.lock().await,self.restricted(), &*s.account.lock().await);if !resume{response["sessionId"]=json!(id);}Ok(response)
        }.await;
        if result.is_err() {
            self.sessions.lock().await.remove(id);
            s.native.close().await;
        }
        result
    }
    async fn update(&self, id: &str, update: Value) {
        if let Some(p) = &self.client {
            let _ = p
                .send(json!({"method":"session/update","params":{"sessionId":id,"update":update}}))
                .await;
        }
    }
    async fn dispatch_user_input(&self, s: &Session, id: Value, m: Value) {
        // Bind to the current turn before spawning, even if a new prompt
        // arrives while the previous question is being cancelled.
        let p = &m["params"];
        let key = text(&p["requestId"]);
        let Some(turn) = s.interactive_turn(p).await.filter(|_| !key.is_empty()) else {
            let _ = s.native.peer.reply(id, json!({"action":"cancel"})).await;
            return;
        };
        // ZCode reannounces the same question with new RPC ids. Answering
        // any one resolves all of them, including retries still in flight.
        if !turn.input_requests.lock().unwrap().insert(key.to_owned()) {
            return;
        }
        let client = self
            .client
            .clone()
            .filter(|_| self.form_elicitation.load(Ordering::Acquire));
        let peer = s.native.peer.clone();
        tokio::spawn(async move {
            let answer =
                crate::user_input::ask(client.as_deref(), &m["params"], &turn.cancel).await;
            let _ = peer.reply(id, answer).await;
        });
    }
    async fn interaction(
        &self,
        s: &Session,
        method: &str,
        p: Value,
        active: Option<Arc<Turn>>,
    ) -> Result<Value> {
        if p.get("sessionId").is_some_and(|v| v != &s.id) {
            return Err(Error::invalid("Interaction belongs to another session"));
        }
        match method {
            "session/requestRuntimePreferences" => Ok(
                json!({"nativeSearchEnhancementsEnabled":false,"toolSearchMode":"off","subagentRuntimeConfigEnabled":true,"memoryEnabled":self.config.env.get("ZCODE_NATIVE_MEMORY").is_some_and(|s|s=="1"),"askUserQuestionAutoResolutionEnabled":false,"modelContextBudgetStrategy":"preflight-v1"}),
            ),
            "subagents/readRuntimeConfig" => Ok(json!({"kind":"built-in-fallback"})),
            "interaction/requestProviderRuntimeHeaders" => {
                Ok(s.account.lock().await.authorize(&p, &s.id, &s.cwd).await)
            }
            "interaction/requestOfficialMcpAuthHeaders" => {
                Ok(s.account.lock().await.official_mcp(&p, &s.cwd).await)
            }
            "interaction/requestPermission" => {
                let Some(active) = active
                    .filter(|t| !t.cancel.is_cancelled() && !s.closing.load(Ordering::Acquire))
                else {
                    return Ok(json!({"decision":"deny","reason":"No active client turn"}));
                };
                let Some(client) = &self.client else {
                    return Ok(json!({"decision":"deny","reason":"No interactive client"}));
                };
                let options: Vec<_> = list(&p["options"])
                    .iter()
                    .filter(|o| o["kind"] == "allow_once" || o["kind"] == "deny")
                    .cloned()
                    .collect();
                let params = json!({"sessionId":s.id,"toolCall":{"toolCallId":p["toolCallId"],"title":p["toolName"],"status":"pending","rawInput":p["input"]},"options":options.iter().map(|o|json!({"optionId":o["optionId"],"name":o["name"],"kind":if o["kind"]=="deny"{"reject_once"}else{"allow_once"}})).collect::<Vec<_>>()});
                let allowed = match client
                    .request(
                        "session/request_permission",
                        params,
                        Duration::from_secs(600),
                        Some(&active.cancel),
                    )
                    .await
                {
                    Ok(v) => {
                        !active.cancel.is_cancelled()
                            && v["outcome"]["outcome"] == "selected"
                            && options.iter().any(|o| {
                                o["optionId"] == v["outcome"]["optionId"]
                                    && o["kind"] == "allow_once"
                            })
                    }
                    Err(_) => false,
                };
                Ok(
                    json!({"decision":if allowed{"allow"}else{"deny"},"reason":"ACP client permission decision"}),
                )
            }
            _ => Err(Error {
                code: -32601,
                message: format!("Unsupported ZCode interaction: {method}"),
            }),
        }
    }
    async fn publish(&self, s: &Session, answer: String) {
        if !s.closing.load(Ordering::Acquire) {
            self.update(
                &s.id,
                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":answer}}),
            ).await;
        }
    }
    async fn event(&self, s: &Session, e: &Value) {
        if e["sessionId"] != s.id || s.closing.load(Ordering::Acquire) {
            return;
        }
        let mut delivery = s.delivery.lock().await;
        let active = s.active.lock().await.clone();
        match delivery.route(e, active.as_deref(), s.cancelling.load(Ordering::Acquire)) {
            Route::Closed => {
                return s
                    .finish(Err(Error::new("ZCode session closed during a turn")))
                    .await;
            }
            Route::Publish(answer) => return self.publish(s, answer).await,
            Route::Ignore => return,
            Route::Client => {}
        }
        let Some(active) = active else {
            return;
        };
        let p = &e["payload"];
        match text(&e["type"]) {
            "model.streaming" | "tool.updated"
                if !text(&p["toolCallId"]).is_empty()
                    && (e["type"] == "tool.updated"
                        || (p["kind"] == "tool_call" && !p["input"].is_null())) =>
            {
                let first = active
                    .tools
                    .lock()
                    .unwrap()
                    .insert(text(&p["toolCallId"]).to_owned());
                self.update(&s.id, crate::tools::update(p, first)).await;
            }
            "model.streaming" => match text(&p["kind"]) {
                "text_delta" => self.chunk(s, &active, "text", text(&p["delta"])).await,
                "reasoning_delta" => self.chunk(s, &active, "reasoning", text(&p["delta"])).await,
                _ => {}
            },
            "turn.completed" => {
                if !active.emitted.load(Ordering::Acquire) {
                    self.chunk(s, &active, "text", text(&p["response"])).await;
                }
                let result = match text(&p["resultType"]) {
                    "" | "success" | "cancelled" => Ok(
                        json!({"stopReason":if p["resultType"]=="cancelled"||active.cancelled.load(Ordering::Acquire){"cancelled"}else{"end_turn"}}),
                    ),
                    _ => Err(Error::new("ZCode turn ended without success")),
                };
                s.finish(result).await;
            }
            "turn.failed" => s.finish(Err(Error::native(-32603, &p["error"]))).await,
            _ => {}
        }
    }
    async fn chunk(&self, s: &Session, t: &Turn, kind: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        if kind == "text" {
            t.emitted.store(true, Ordering::Release);
        }
        self.update(&s.id,json!({"sessionUpdate":if kind=="text"{"agent_message_chunk"}else{"agent_thought_chunk"},"content":{"type":"text","text":text}})).await;
    }
    async fn prompt(&self, s: Arc<Session>, p: Value) -> Result<Value> {
        let guard = s.operations.lock().await;
        if s.closing.load(Ordering::Acquire)
            || s.cancelling.load(Ordering::Acquire)
            || s.active.lock().await.is_some()
        {
            return Err(Error::invalid(
                "A turn or session shutdown is already in progress",
            ));
        }
        let blocks = p["prompt"]
            .as_array()
            .ok_or_else(|| Error::invalid("prompt must contain text blocks"))?;
        let mut contents = vec![];
        for b in blocks {
            let content = match text(&b["type"]) {
                "text" => b["text"].as_str(),
                "resource" => b["resource"]["text"].as_str(),
                "resource_link" => {
                    let uri = b["uri"]
                        .as_str()
                        .filter(|value| !value.trim().is_empty())
                        .ok_or_else(|| Error::invalid("Resource link requires a URI"))?;
                    if self.config.command=="serve" && uri.get(..5).is_some_and(|s|s.eq_ignore_ascii_case("file:")){
                        return Err(Error::invalid("Local file links are unavailable remotely. Paste the text or provide a server path."));
                    }
                    // BB prefixes the original OS path with file:// without URL encoding it.
                    // Leave file access to ZCode and its normal tool permissions.
                    let link = match uri.strip_prefix("file://") {
                        Some(path) if Path::new(path).is_absolute() => {
                            format!("[Attached file: {path}]")
                        }
                        _ => format!("[Attached resource: {uri}]"),
                    };
                    contents.push(link);
                    continue;
                }
                _ => None,
            }
            .ok_or_else(|| Error::invalid("Unsupported prompt block"))?;
            contents.push(content.to_owned());
        }
        let content = contents.join("\n");
        if content.trim().is_empty() {
            return Err(Error::invalid("Prompt is empty"));
        }
        {
            let snap = s.snapshot.lock().await;
            s.account
                .lock()
                .await
                .check_model_balance(&snap["settings"]["model"]["current"])
                .await?;
            if snap["settings"]["model"]["current"].is_null()
                && list(&snap["settings"]["model"]["available"]).is_empty()
            {
                return Err(Error::new(
                    "No available model. Sign in to a supported plan in ZCode or configure a personal API provider",
                ));
            }
        }
        let (tx, rx) = oneshot::channel();
        let active = Arc::new(Turn {
            input: uuid::Uuid::new_v4().to_string(),
            turn_id: StdMutex::new(None),
            input_requests: StdMutex::new(HashSet::new()),
            tools: StdMutex::new(HashSet::new()),
            emitted: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            cancel: CancellationToken::new(),
            done: StdMutex::new(Some(tx)),
            sending: AtomicBool::new(true),
            sent: Notify::new(),
        });
        // Durable checkpoint precedes the request. An unknown delivery outcome
        // must never become an automatic cold restore or a resent prompt.
        s.state.lock().await.save(json!({"inputSubmitted":true}))?;
        *s.active.lock().await = Some(active.clone());
        drop(guard);
        let send = s
            .native
            .request(
                "session/send",
                json!({"sessionId":s.id,"content":content,"inputId":active.input}),
            )
            .await;
        active.sending.store(false, Ordering::Release);
        active.sent.notify_waiters();
        if let Err(e) = send {
            s.finish(Err(e.clone())).await;
            return Err(e);
        }
        tokio::select! {r=rx=>r.map_err(|_|Error::new("Turn result unavailable"))?,_ = tokio::time::sleep(Duration::from_secs(4*60*60))=>{let _=self.cancel(&s).await;Err(Error::new("ZCode turn timed out"))}}
    }
    async fn cancel(&self, s: &Session) -> Result<()> {
        let _guard = s.cancel_operations.lock().await;
        s.cancelling.store(true, Ordering::Release);
        let result = async {
            let mut delivery = s.delivery.lock().await;
            let background = delivery.background_active();
            let active = s.active.lock().await.clone();
            delivery.cancel(active.as_deref());
            drop(delivery);
            let Some(active) = active else {
                if background {
                    s.native
                        .request("session/stop", json!({"sessionId":s.id}))
                        .await?;
                }
                return Ok(());
            };
            active.cancelled.store(true, Ordering::Release);
            active.cancel.cancel();
            loop {
                let sent = active.sent.notified();
                if !active.sending.load(Ordering::Acquire) {
                    break;
                }
                sent.await;
            }
            if let Err(e) = s
                .native
                .request("session/stop", json!({"sessionId":s.id}))
                .await
            {
                s.finish(Err(e.clone())).await;
                s.native.close().await;
                return Err(e);
            }
            s.finish(Ok(json!({"stopReason":"cancelled"}))).await;
            Ok(())
        }
        .await;
        s.cancelling.store(false, Ordering::Release);
        result
    }
    async fn configure(&self, s: &Session, method: &str, p: &Value) -> Result<Value> {
        let _guard = s.operations.lock().await;
        if s.active.lock().await.is_some()
            || s.closing.load(Ordering::Acquire)
            || s.cancelling.load(Ordering::Acquire)
        {
            return Err(Error::invalid(
                "Cannot change configuration during a turn or shutdown",
            ));
        }
        let (method_native, params) = if method == "session/set_mode" {
            let mode = text(&p["modeId"]);
            if !["build", "plan", "edit", "yolo"].contains(&mode) {
                return Err(Error::invalid("Unknown mode"));
            }
            if self.restricted() && mode == "yolo" {
                return Err(Error::invalid("Full access requires BB full permissions"));
            }
            ("session/setMode", json!({"sessionId":s.id,"mode":mode}))
        } else if method == "session/set_model" || p["configId"] == "model" {
            let selected = p.get("modelId").unwrap_or(&p["value"]);
            let snapshot = s.snapshot.lock().await;
            let settings = &snapshot["settings"]["model"];
            let current = &settings["current"];
            if !current.is_null() && models::model_id(current) == text(selected) {
                s.account.lock().await.check_model_balance(current).await?;
            }
            let model = list(&settings["available"])
                .iter()
                .find(|m| {
                    models::model_id(&m["ref"]) == text(selected)
                        && m.get("disabledReason").is_none_or(Value::is_null)
                })
                .ok_or_else(|| Error::invalid("Unknown model"))?;
            s.account
                .lock()
                .await
                .check_model_balance(&model["ref"])
                .await?;
            (
                "session/setModel",
                json!({"sessionId":s.id,"model":models::selection(model)}),
            )
        } else if p["configId"] == "effort" {
            let snap = s.snapshot.lock().await;
            let (levels, _, selection) = models::reasoning(&snap);
            if !levels.iter().any(|v| v["value"] == p["value"]) {
                return Err(Error::invalid("Unknown reasoning level"));
            }
            if selection {
                let mut model = snap["settings"]["model"]["current"].clone();
                model["options"] = json!({"reasoningLevel":p["value"]});
                ("session/setModel", json!({"sessionId":s.id,"model":model}))
            } else {
                (
                    "session/setThoughtLevel",
                    json!({"sessionId":s.id,"thoughtLevel":p["value"]}),
                )
            }
        } else {
            return Err(Error::invalid("Unknown configuration option"));
        };
        s.accept(s.native.request(method_native, params).await?)
            .await?;
        let snap = s.snapshot.lock().await;
        s.state.lock().await.preferences(&snap)?;
        Ok(if method == "session/set_config_option" {
            json!({"configOptions":models::state(&snap,self.restricted(), &*s.account.lock().await)["configOptions"]})
        } else {
            json!({})
        })
    }
    async fn end(&self, s: &Session) -> Result<()> {
        let _guard = s.operations.lock().await;
        if s.closing.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let result = async {
            self.cancel(s).await?;
            s.native
                .request("session/close", json!({"sessionId":s.id}))
                .await?;
            Ok(())
        }
        .await;
        s.native.close().await;
        self.sessions.lock().await.remove(&s.id);
        result
    }
    pub async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let sessions: Vec<_> = self.sessions.lock().await.values().cloned().collect();
        for s in sessions {
            let _ = self.end(&s).await;
        }
    }
    pub async fn doctor(self: &Arc<Self>) -> Result<Value> {
        let r = self
            .handle(
                "session/new",
                json!({"cwd":path_string(std::env::current_dir()?),"mcpServers":[]}),
            )
            .await?;
        let s = self
            .sessions
            .lock()
            .await
            .get(text(&r["sessionId"]))
            .cloned()
            .unwrap();
        let account = s.account.lock().await;
        let models: Vec<_> = list(&r["models"]["availableModels"])
            .iter()
            .map(|m| json!({"id":m["modelId"],"name":m["name"]}))
            .collect();
        Ok(
            json!({"schemaVersion":1,"ok":!models.is_empty(),"platform":platform(),"adapterRuntime":"rust","desktopVersion":s.native.env.get("ZCODE_APP_VERSION"),"nativeRuntime":s.native.runtime.info(),"transport":"ACP -> ZCode app-server stdio","desktopCodingPlanVerified":account.coding_ready,"planLabel":account.plan_label,"startPlanVerified":account.start_ready,"accountDiagnostics":account.diagnostics,"models":models,"permissions":"plan","sessionStorage":"separate-from-desktop","modelRequestsSent":0,"generationVerified":false}),
        )
    }
}
