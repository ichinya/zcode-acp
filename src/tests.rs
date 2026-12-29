use crate::{
    account::{self, Account},
    common::*,
    config::Config,
    models, quota,
    rpc::{Peer, read_frame},
    state::State,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("zcode-rust-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn env(&self) -> Env {
        let mut env: Env = std::env::vars().collect();
        env.retain(|k, _| !k.starts_with("ZCODE_"));
        env.insert("ZCODE_STORAGE_DIR".into(), path_string(&self.0));
        env.insert(
            "ZCODE_ACP_STATE_DIR".into(),
            path_string(self.0.join("state")),
        );
        env
    }
    fn write(&self, name: &str, v: &Value) {
        let p = self.0.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, serde_json::to_vec(v).unwrap()).unwrap();
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        assert_eq!(self.0.parent(), Some(std::env::temp_dir().as_path()));
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn args(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}
#[test]
fn discovery_checks_project_ids_paths_and_cli_scope() {
    let t = Temp::new();
    let dir = path_string(&t.0);
    for id in ["", "a/b", "abc def", "..", "a=b"] {
        assert!(crate::projects::validate_id(id).is_err());
    }
    assert!(crate::projects::configure(Some(&dir), &[format!("web={dir}")]).is_err());
    assert!(
        crate::projects::configure(None, &["api=not-a-real-dir-for-this-test".into()]).is_err()
    );
    assert!(
        crate::projects::configure(None, &[format!("web={dir}"), format!("web={dir}")]).is_err()
    );
    for argv in [
        vec!["--project", "foo"],
        vec!["--list", "models"],
        vec!["--cursor", "bad"],
        vec!["serve", "--list", "models"],
    ] {
        assert!(Config::parse(&args(&argv), t.env()).is_err());
    }
}

#[test]
fn discovery_paginates_and_excludes_invalid_or_private_bindings() {
    let t = Temp::new();
    let projects = crate::projects::configure(Some(&path_string(&t.0)), &[]).unwrap();
    let path = &projects[0].cwd;
    let env = t.env();
    for i in 0..56 {
        let id = format!("bb-native-{}", uuid::Uuid::new_v4());
        let dir = format!("state/{id}");
        let mut b = json!({"version":1,"id":id,"cwd":path,"ready":true,"preferences":{"secret":"never-list"}});
        match i {
            51 => b["ready"] = json!(false),
            52 => b["id"] = json!("mismatch"),
            53 => b["cwd"] = json!(path_string(t.0.join("other"))),
            54 => b = Value::Null,
            _ => {}
        }
        t.write(&format!("{dir}/binding.json"), &b);
        if i != 55 {
            t.write(&format!("{dir}/remote.lock"), &Value::Null);
        }
    }
    let mut config = Config::parse(&[], env.clone()).unwrap();
    config.network.projects = projects.clone();
    config.command = "serve".into();
    let page = |p: Value| crate::state::list_sessions(&config, &p);
    let first = page(json!({})).unwrap();
    assert_eq!(list(&first["sessions"]).len(), 50);
    assert!(!first.to_string().contains("never-list"));
    let next = page(json!({"cursor":first["nextCursor"]})).unwrap();
    assert_eq!(list(&next["sessions"]).len(), 1);
    assert!(next.get("nextCursor").is_none());
    assert!(!list(&first["sessions"]).contains(&next["sessions"][0]));
    assert!(page(json!({"cwd":"../bad"})).is_err());
    assert!(page(json!({"cursor":"not-a-real-cursor"})).is_err());
    let local =
        crate::state::list_sessions(&Config::parse(&[], env).unwrap(), &json!({"cwd":path}))
            .unwrap();
    assert_eq!(list(&local["sessions"]).len(), 1);
}

#[test]
fn desktop_catalog_is_opt_in_paginated_and_never_creates_a_profile() {
    let t = Temp::new();
    let mut env = t.env();
    env.insert("ZCODE_ACP_TOKEN".into(), "a".repeat(48));
    let server = |argv: &[&str]| Config::parse(&args(argv), env.clone());
    let index = t.0.join("v2/tasks-index.sqlite");
    assert!(server(&["serve", "--desktop-projects"]).is_err());
    assert!(!index.exists());
    assert!(server(&["--desktop-projects"]).is_err());
    assert!(server(&["connect", "--url", "ws://localhost", "--desktop-projects"]).is_err());
    std::fs::create_dir_all(index.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(&index).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL;
        CREATE TABLE projects(project_id TEXT, host_id TEXT, deleted INTEGER, name TEXT, position INTEGER, pinned INTEGER);
        CREATE TABLE project_roots(project_id TEXT, root_path TEXT, is_primary INTEGER);
        INSERT INTO projects VALUES('one','local',0,'Test',1,0);
        CREATE TABLE tasks(task_id TEXT,workspace_key TEXT,project_id TEXT,workspace_path TEXT,host_id TEXT,deleted INTEGER,archived INTEGER,cli_deleted INTEGER,
            created_at INTEGER,updated_at INTEGER,cli_updated_at INTEGER,title TEXT,cli_title TEXT,task_status TEXT,cli_last_outcome TEXT,model TEXT);
        WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<51)
        INSERT INTO tasks SELECT 'same-id',printf('workspace-%d',i),'one',NULL,'local',0,0,NULL,1,1,NULL,NULL,'Title',NULL,'completed','test' FROM seq;").unwrap();
    let dir = path_string(&t.0);
    db.execute("INSERT INTO project_roots VALUES('one',?1,1)", [&dir])
        .unwrap();
    drop(db);
    let unchanged = std::fs::read(&index).unwrap();
    let regular = server(&["serve", "--workspace", &dir]).unwrap();
    let tasks =
        |config: &Config, params: Value| crate::state::list_sessions(config, &params).unwrap();
    assert!(list(&tasks(&regular, json!({}))["sessions"]).is_empty());
    assert!(
        crate::state::list_sessions(&regular, &json!({"_meta":{"zcode":{"source":"desktop"}}}))
            .is_err()
    );
    let desktop = server(&[
        "serve",
        "--desktop-projects",
        "--project",
        &format!("alias={dir}"),
    ])
    .unwrap();
    let catalog = desktop.project_catalog().unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].id, "alias");
    let page = tasks(&desktop, json!({"projectId":"alias"}));
    assert_eq!(list(&page["sessions"]).len(), 50);
    let last = tasks(&desktop, json!({"cursor":page["nextCursor"]}));
    assert_eq!(list(&last["sessions"]).len(), 1);
    assert_eq!(last["sessions"][0]["title"], "Title");
    assert_eq!(last["sessions"][0]["_meta"]["zcode"]["status"], "completed");
    assert!(!list(&page["sessions"]).contains(&last["sessions"][0]));
    assert!(!index.with_extension("sqlite-wal").exists());
    assert!(!index.with_extension("sqlite-shm").exists());
    assert_eq!(unchanged, std::fs::read(index).unwrap());
}

fn runtime_bundle(t: &Temp, os: &str, mac_name: &str) -> (PathBuf, PathBuf) {
    let prefix = if os == "darwin" {
        "Z Code.app/Contents"
    } else {
        "Z Code"
    };
    let resources = t.0.join(prefix).join(if os == "darwin" {
        "Resources"
    } else {
        "resources"
    });
    let glm = resources.join("glm");
    std::fs::create_dir_all(&glm).unwrap();
    let entry = glm.join("zcode.cjs");
    std::fs::write(&entry, "fixture").unwrap();
    std::fs::write(
        glm.join(".node-bundle-meta.json"),
        json!({"runtime":"electron-node","entry":"zcode.cjs","platform":format!("{os}-x64")})
            .to_string(),
    )
    .unwrap();
    let root = resources.parent().unwrap();
    let exe = if os == "darwin" {
        std::fs::create_dir_all(root.join("MacOS")).unwrap();
        std::fs::write(root.join("Info.plist"),format!("<plist><dict><key>CFBundleExecutable</key><string>{mac_name}</string></dict></plist>")).unwrap();
        root.join("MacOS").join(mac_name)
    } else {
        root.join("ZCode.exe")
    };
    std::fs::write(&exe, "fixture executable").unwrap();
    (entry, exe)
}
#[test]
fn personal_plan_model_ids_are_read_per_provider() {
    let t = Temp::new();
    t.write("provider_config.json", &json!({"schemaVersion":1,"config":{"providerConfigRules":{"providerRules":[
        {"providerId":"account:zai-individual-coding-plan","config":{"personalModelIds":["glm-5.3-flashx",""]}},
        {"providerId":"account:zai-start-plan","config":{"personalModelIds":["GLM-5.3-Flash"]}}]}}}));
    let mut env = t.env();
    env.insert(
        "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE".into(),
        path_string(t.0.join("provider_config.json")),
    );
    let ids = crate::account::personal_model_ids(&env, "account:zai-individual-coding-plan");
    assert_eq!(ids, vec!["glm-5.3-flashx".to_owned()]);
    assert!(crate::account::personal_model_ids(&env, "account:other").is_empty());
    env.insert(
        "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE".into(),
        path_string(t.0.join("missing.json")),
    );
    assert!(
        crate::account::personal_model_ids(&env, "account:zai-individual-coding-plan").is_empty()
    );
}
#[test]
fn embedded_runtime_belongs_to_selected_windows_bundle() {
    let t = Temp::new();
    let (entry, exe) = runtime_bundle(&t, "win32", "");
    let r = crate::runtime::Runtime::for_platform(&entry, &Env::new(), "win32");
    assert_eq!(r.executable, exe);
    assert!(r.electron);
    assert_eq!(r.source, "bundle");
    assert_eq!(r.info()["kind"], "zcode-electron");
    std::fs::remove_file(exe).unwrap();
    let r = crate::runtime::Runtime::for_platform(&entry, &Env::new(), "win32");
    assert!(!r.electron);
    assert_eq!(r.source, "path");
    assert_eq!(r.executable, PathBuf::from("node"));
}
#[test]
fn mac_runtime_uses_bundle_executable_and_rejects_traversal() {
    let t = Temp::new();
    let (entry, exe) = runtime_bundle(&t, "darwin", "ZCode Test");
    let r = crate::runtime::Runtime::for_platform(&entry, &Env::new(), "darwin");
    assert!(r.electron);
    assert_eq!(r.executable, exe);
    let contents = entry.parent().unwrap().parent().unwrap().parent().unwrap();
    std::fs::write(
        contents.join("Info.plist"),
        "<key>CFBundleExecutable</key><string>../../other</string>",
    )
    .unwrap();
    assert!(!crate::runtime::Runtime::for_platform(&entry, &Env::new(), "darwin").electron);
}
#[test]
fn mac_runtime_prefers_dockless_helper_and_accepts_explicit_overrides() {
    let t = Temp::new();
    let (entry, main) = runtime_bundle(&t, "darwin", "ZCode Test");
    let contents = main.parent().unwrap().parent().unwrap().to_path_buf();
    let helper = contents.join("Frameworks/ZCode Test Helper.app/Contents/MacOS/ZCode Test Helper");
    std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
    std::fs::write(&helper, "fixture helper").unwrap();
    let r = crate::runtime::Runtime::for_platform(&entry, &Env::new(), "darwin");
    assert!(r.electron);
    assert_eq!(r.executable, helper);
    let mut env = Env::new();
    for supplied in [&main, &helper] {
        env.insert("ZCODE_NODE".into(), path_string(supplied));
        let r = crate::runtime::Runtime::for_platform(&entry, &env, "darwin");
        assert!(r.electron);
        assert_eq!(r.source, "override");
    }
}
#[test]
fn explicit_runtime_is_authoritative_and_can_select_own_electron() {
    let t = Temp::new();
    let (entry, exe) = runtime_bundle(&t, "win32", "");
    let mut env = Env::new();
    let missing = t.0.join("missing-node.exe");
    env.insert("ZCODE_NODE".into(), path_string(&missing));
    let r = crate::runtime::Runtime::for_platform(&entry, &env, "win32");
    assert_eq!(r.source, "override");
    assert_eq!(r.executable, missing);
    assert!(!r.electron);
    env.insert("ZCODE_NODE".into(), path_string(&exe));
    let r = crate::runtime::Runtime::for_platform(&entry, &env, "win32");
    assert!(r.electron);
    assert_eq!(r.source, "override");
    env.insert("ZCODE_NODE".into(), "".into());
    assert_eq!(
        crate::runtime::Runtime::for_platform(&entry, &env, "win32").source,
        "bundle"
    );
}
#[test]
fn runtime_metadata_must_match_entry_platform_and_declared_runtime() {
    let t = Temp::new();
    let (entry, _) = runtime_bundle(&t, "win32", "");
    let marker = entry.parent().unwrap().join(".node-bundle-meta.json");
    for data in [
        json!({}),
        json!({"runtime":"node","entry":"zcode.cjs","platform":"win32-x64"}),
        json!({"runtime":"electron-node","entry":"other.cjs","platform":"win32-x64"}),
        json!({"runtime":"electron-node","entry":"zcode.cjs","platform":"darwin-arm64"}),
    ] {
        std::fs::write(&marker, data.to_string()).unwrap();
        assert_eq!(
            crate::runtime::Runtime::for_platform(&entry, &Env::new(), "win32").source,
            "path"
        );
    }
    std::fs::write(&marker, " ".repeat(64 * 1024 + 1)).unwrap();
    assert_eq!(
        crate::runtime::Runtime::for_platform(&entry, &Env::new(), "win32").source,
        "path"
    );
    std::fs::remove_file(marker).unwrap();
    assert_eq!(
        crate::runtime::Runtime::for_platform(&entry, &Env::new(), "win32").source,
        "path"
    );
}
#[test]
fn runtime_flag_is_scoped_and_removed_for_external_node() {
    let t = Temp::new();
    let (entry, _) = runtime_bundle(&t, "win32", "");
    let mut env = Env::new();
    env.insert("ELECTRON_RUN_AS_NODE".into(), "parent-value".into());
    env.insert("electron_run_as_node".into(), "case-variant".into());
    let embedded = crate::runtime::Runtime::for_platform(&entry, &env, "win32");
    let child = embedded.environment(&env);
    assert_eq!(child["ELECTRON_RUN_AS_NODE"], "1");
    assert!(!child.contains_key("electron_run_as_node"));
    env.insert("ZCODE_NODE".into(), "node-override".into());
    let explicit = crate::runtime::Runtime::for_platform(&entry, &env, "win32");
    assert!(
        !explicit
            .environment(&env)
            .contains_key("ELECTRON_RUN_AS_NODE")
    );
    assert_eq!(env["ELECTRON_RUN_AS_NODE"], "parent-value");
    assert_eq!(env["electron_run_as_node"], "case-variant");
}
#[test]
fn cli_options_are_scoped_and_validate() {
    let mut env = Env::new();
    env.insert("ZCODE_NATIVE_ENTRY".into(), "old".into());
    let c = Config::parse(
        &args(&[
            "--native-entry",
            "D:/Z Code/zcode.cjs",
            "--node=node24",
            "--permission=full",
            "--bb-permission=accept-edits",
        ]),
        env.clone(),
    )
    .unwrap();
    assert_eq!(c.permission.as_deref(), Some("accept-edits"));
    assert_eq!(c.env["ZCODE_NATIVE_ENTRY"], "D:/Z Code/zcode.cjs");
    assert_eq!(env["ZCODE_NATIVE_ENTRY"], "old");
    for v in [
        vec!["--native-entry"],
        vec!["--native-entry="],
        vec!["--node", "x", "--node", "y"],
        vec!["--permission=yolo"],
        vec!["usage"],
        vec!["usage", "--plan", "wrong"],
    ] {
        assert!(Config::parse(&args(&v), Env::new()).is_err());
    }
}
#[test]
fn explicit_entry_does_not_fall_back() {
    let t = Temp::new();
    let mut env = t.env();
    env.insert(
        "ZCODE_NATIVE_ENTRY".into(),
        path_string(t.0.join("missing")),
    );
    assert!(crate::config::find_entry(&env).is_err());
}
#[test]
fn paths_match_node_lexical_identity() {
    let t = Temp::new();
    let path = absolute(t.0.join("resources/./glm/../config/provider/zcode-builtin.json")).unwrap();
    let rendered = path_string(path);
    assert!(!rendered.contains(".."));
    if cfg!(windows) {
        assert!(!rendered.contains('/'));
    }
    assert!(rendered.ends_with(if cfg!(windows) {
        r"resources\config\provider\zcode-builtin.json"
    } else {
        "resources/config/provider/zcode-builtin.json"
    }));
}
#[test]
fn mcp_translates_acp_stdio_and_http_without_extra_fields() {
    let result = crate::agent::mcp_servers(&json!([
        {"name":"stdio","type":"stdio","command":"tool","extra":"ignored"},
        {"name":"http","type":"http","url":"https://example.com/mcp"},
        {"name":"sse","type":"sse","url":"https://example.com/sse","headers":[{"name":"A","value":"B"}]}
    ])).unwrap();
    assert_eq!(
        result[0],
        json!({"name":"stdio","command":"tool","args":[],"env":[],"isolation":"session"})
    );
    assert_eq!(result[1]["headers"], json!([]));
    assert_eq!(result[2]["headers"][0]["value"], "B");
    assert!(crate::agent::mcp_servers(&json!({})).is_err());
}
#[test]
fn repeated_mcp_names_keep_one_session_scoped_client_definition() {
    let mut input = vec![json!({"name":"bridge","command":"bb","isolation":"workspace"})];
    input.extend(vec![json!({"name":"bridge","command":"duplicate"}); 9]);
    input.push(json!({"name":"another","command":"bb"}));
    let servers = crate::agent::mcp_servers(&Value::Array(input)).unwrap();
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0]["command"], "bb");
    assert_eq!(servers[0]["isolation"], "session");
    assert_eq!(servers[1]["name"], "another");
}
#[test]
fn user_mcp_follows_the_selected_profile_and_keeps_client_precedence() {
    let profile = Temp::new();
    let mut env = profile.env();
    let mut servers = vec![json!({"name":"bridge","command":"bb"})];
    let client = servers.clone();
    profile.write(
        "cli/config.json",
        &json!({"mcp":{"servers":{
            "bridge":{"command":"other"},
            "disabled":{"enabled":false,"command":"unused"},
            "old-disabled":{"enable":false,"command":"unused"},
            "broken":{"command":"bad","args":"invalid"},
            "bad-header":{"url":"https://example.org","headers":{"secret":false}},
            "local":{"command":"tool","args":["abc"],"environment":{"VAR":"1"},"extra":"ignored","isolation":"workspace"},
            "remote":{"type":"remote","url":"https://example.org","http_headers":{"H":"2"}},
            "stream":{"type":"sse","url":"http://localhost/sse","alwaysLoad":true}
        }}}),
    );
    crate::mcp::merge_user_servers(&mut servers, &env);
    assert_eq!(servers, client);
    env.insert("ZCODE_NATIVE_USER_MCP".into(), "1".into());
    let mut empty = Vec::new();
    crate::mcp::merge_user_servers(&mut empty, &env);
    assert!(empty.is_empty());
    crate::mcp::merge_user_servers(&mut servers, &env);
    assert_eq!(
        servers,
        vec![
            client[0].clone(),
            json!({"name":"local","scope":"user","isolation":"workspace","command":"tool","args":["abc"],"env":[{"name":"VAR","value":"1"}]}),
            json!({"name":"remote","scope":"user","isolation":"session","type":"http","url":"https://example.org","headers":[{"name":"H","value":"2"}]}),
            json!({"name":"stream","scope":"user","isolation":"session","type":"sse","url":"http://localhost/sse","headers":[],"alwaysLoad":true})
        ]
    );
}
#[test]
fn credentials_match_node_encryption_and_scope() {
    use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    let t = Temp::new();
    let mut env = t.env();
    env.insert("ZCODE_CREDENTIAL_SECRET".into(), "fixture-secret".into());
    let cipher = Aes256Gcm::new_from_slice(&Sha256::digest(b"fixture-secret")).unwrap();
    let iv = [7_u8; 12];
    let mut encrypted = cipher
        .encrypt(&Nonce::from(iv), b"fixture-jwt".as_ref())
        .unwrap();
    let tag = encrypted.split_off(encrypted.len() - 16);
    let encoded = format!(
        "enc:v1:{}.{}.{}",
        URL_SAFE_NO_PAD.encode(iv),
        URL_SAFE_NO_PAD.encode(tag),
        URL_SAFE_NO_PAD.encode(encrypted)
    );
    t.write("v2/credentials.json",&json!({"oauth:active_provider":"zai","oauth:zai:access_token":"Bearer fixture-oauth","oauth:zai:user_info":"identity","zcodejwttoken":encoded}));
    let login = account::read_login(&env).unwrap().unwrap();
    assert_eq!(login.jwt, "fixture-jwt");
    assert_eq!(
        login.fingerprint,
        hash(
            serde_json::to_vec(&json!(["zai", "fixture-oauth", "identity", "fixture-jwt"]))
                .unwrap()
        )
    );
    env.insert("ZCODE_CREDENTIAL_SECRET".into(), "wrong".into());
    assert!(account::read_login(&env).is_err());
}
fn balance() -> Value {
    json!({"server_time":1000,"plans":[{"user_plan_id":"p","status":"active","starts_at":900,"ends_at":1100}],"balances":[{"user_plan_id":"p","unit_type":"token","meter":"model_usage","total_units":100,"used_units":25,"remaining_units":75,"available_units":75,"capabilities":["model:GLM-Flash"]}]})
}
#[test]
fn start_grants_only_active_matching_balances() {
    let data = balance();
    let ids = vec![json!("GLM-Flash"), json!("unrelated")];
    assert_eq!(
        account::start_entitlement(&data, &ids, 1_000_000.0, None)
            .unwrap()
            .ids,
        vec!["GLM-Flash"]
    );
    for (field, value) in [
        ("available_units", json!(0)),
        ("expires_at", json!(999)),
        ("effective_at", json!(1001)),
        ("user_plan_id", json!("other")),
        ("capabilities", json!(["model:unknown"])),
    ] {
        let mut b = data.clone();
        b["balances"][0][field] = value;
        assert!(
            account::start_entitlement(&b, &ids, 1_000_000.0, None)
                .unwrap()
                .ids
                .is_empty(),
            "{field}"
        );
    }
    let mut b = data.clone();
    b["plans"][0]["status"] = json!("expired");
    assert!(
        account::start_entitlement(&b, &ids, 1_000_000.0, None)
            .unwrap()
            .ids
            .is_empty()
    );
    assert!(account::start_entitlement(&json!({}), &ids, 0.0, None).is_err());
}
#[test]
fn server_clock_controls_entitlements() {
    let e = account::start_entitlement(
        &balance(),
        &[json!("GLM-Flash")],
        999_000_000.0,
        Some(1_000_000.0),
    )
    .unwrap();
    assert_eq!(e.ids, vec!["GLM-Flash"]);
    assert_eq!(e.until, 999_060_000.0);
}
#[test]
fn quota_windows_and_bad_data() {
    let r = quota::coding_usage(
        &json!({"limits":[{"type":"TIME_LIMIT","unit":5,"number":1,"percentage":45},{"type":"TOKENS_LIMIT","unit":3,"number":5,"percentage":3,"nextResetTime":1234000}]}),
        "Coding Pro",
    );
    assert_eq!(r["windows"][0]["id"], "model-5h");
    assert_eq!(r["windows"][1]["usedPercent"], 45.0);
    assert_eq!(
        quota::coding_usage(
            &json!({"limits":[{"type":"TOKENS_LIMIT","unit":3,"number":5,"percentage":"3"}]}),
            "X"
        )["status"],
        "error"
    );
    let r = quota::start_usage(&balance(), 1_000_000.0, None);
    assert_eq!(r["windows"][0]["usedPercent"], 25.0);
    let mut b = balance();
    b["balances"][0]["used_units"] = json!(101);
    assert_eq!(quota::start_usage(&b, 1_000_000.0, None)["status"], "error");
}
#[test]
fn models_keep_plan_and_provider_identity() {
    let available = vec![
        json!({"ref":{"providerId":"personal","modelId":"same"},"label":"Same","providerLabel":"API"}),
        json!({"ref":{"providerId":"account:zai-start-plan","modelId":"same"},"label":"Same"}),
        json!({"ref":{"providerId":"account:zai-individual-coding-plan","modelId":"same"},"label":"Same"}),
    ];
    let (m, o) = models::catalog(&available);
    assert!(text(&m[0]["name"]).starts_with("Coding Plan"));
    assert!(text(&m[1]["name"]).starts_with("Start Plan"));
    assert_eq!(o.len(), 3);
    assert_ne!(m[0]["modelId"], m[1]["modelId"]);
    assert_eq!(
        models::model_id(&json!({"providerId":"fake","modelId":"offline"})),
        "eyJwcm92aWRlcklkIjoiZmFrZSIsIm1vZGVsSWQiOiJvZmZsaW5lIn0"
    );
}
#[tokio::test]
async fn framing_preserves_split_unicode_and_bounds() {
    let (mut tx, rx) = tokio::io::duplex(128);
    tokio::spawn(async move {
        tx.write_all(&[b'"', 0xd0]).await.unwrap();
        tx.write_all(&[0x9f, b'"', b'\n']).await.unwrap();
    });
    let mut r = BufReader::new(rx);
    let b = read_frame(&mut r, 100).await.unwrap().unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap(), "П");
    let mut r = BufReader::new(&b"12345678\n"[..]);
    assert!(read_frame(&mut r, 4).await.is_err());
}
#[test]
fn provider_diagnostics_explain_known_errors_without_disclosing_native_data() {
    for (diagnostic, expected) in [
        (json!({"data":{"error":{"code":1301}}}), "код 1301"),
        (
            json!({"attribution":{"providerErrorCode":"1301"}}),
            "код 1301",
        ),
        (
            json!({"message":"Unrelated request [1301]"}),
            "native diagnostic contents omitted",
        ),
        (
            json!({"attribution":{"providerErrorCode":"1316"}}),
            "пятичасовой",
        ),
        (json!({"data":{"error":{"code":1320}}}), "пятичасовой"),
        (
            json!({"attribution":{"providerErrorCode":"1308"}, "underlyingErrorDetail":"Usage limit reached for the past 7 days."}),
            "недельный",
        ),
        (
            json!({"attribution":{"providerErrorCode":"1317"}}),
            "недельный",
        ),
        (json!({"data":{"code":"1308"}}), "лимит использования"),
        (
            json!({"data":{"error":{"underlyingErrorMessage": START_BALANCE_ERROR}}}),
            "баланса в Start Plan",
        ),
        (
            json!({"data":{"error":{"name":"AiSdkModelAdapterError","data":{
                "message":"Insufficient Start Plan balance. Switch models or subscribe to a Coding Plan. do-not-leak-secret",
                "attribution":{"providerErrorCode":"1005","reason":"invalid_request"}
            }}}}),
            "Недостаточно токенов в Start Plan",
        ),
        (
            json!({"attribution":{"providerErrorCode":"1005"},"message":"Invalid request"}),
            "native diagnostic contents omitted",
        ),
        (
            json!({"message":"Turn execution failed","cause":{"message":"ZCode account request failed: timeout do-not-leak-secret"}}),
            "сервиса аккаунтов ZCode",
        ),
        (
            json!({"underlyingErrorDetail":"Connect Timeout Error (attempted address: do-not-leak-secret)"}),
            "подключиться к API",
        ),
        (
            json!({"attribution":{"source":"network","reason":"timeout"},"message":"do-not-leak-secret"}),
            "время ожидания",
        ),
        (
            json!({"attribution":{"source":"tool","reason":"timeout"},"message":"MCP tool timeout"}),
            "native diagnostic contents omitted",
        ),
        (
            json!({"message":"Usage limit reached for 15 hours."}),
            "лимит использования",
        ),
        (
            json!({"attribution":{"providerErrorCode":"MODEL_TLS_VALIDATION_FAILED"},"message":"do-not-leak-secret"}),
            "TLS-сертификата",
        ),
        (
            json!({"code":"MODEL_TLS_VALIDATION_FAILED","message":"do-not-leak-secret"}),
            "TLS-сертификата",
        ),
        (
            json!({"data":{"error":{"underlyingErrorMessage":"TLS validation failed for the provider request."}}}),
            "TLS-сертификата",
        ),
        (
            json!({"message":"TLS handshake timeout"}),
            "native diagnostic contents omitted",
        ),
        (
            json!({"code":429,"message":"Too many requests"}),
            "native diagnostic contents omitted",
        ),
        (
            json!({"stack":"Usage limit reached for 5 hours."}),
            "native diagnostic contents omitted",
        ),
    ] {
        let e = Error::native(-32603, &diagnostic);
        assert_eq!(e.code, -32603);
        assert!(e.message.contains(expected), "{}", e.message);
        assert!(!e.message.contains("do-not-leak-secret"), "{}", e.message);
    }
}

#[test]
fn node_version_parser_recognizes_semver_and_rejects_noise() {
    for valid in [b"v24.21.0\r\n".as_slice(), b"v22.15.0\n", b"v24.0.0-rc.1"] {
        assert!(crate::runtime::is_node_version_output(valid));
    }
    for invalid in [
        b"".as_slice(),
        b"24.21.0",
        b"bad option",
        b"v24.21",
        b"v24.x.0",
    ] {
        assert!(!crate::runtime::is_node_version_output(invalid));
    }
}

#[tokio::test]
async fn runtime_probing_enables_system_ca_only_when_supported() {
    let t = Temp::new();
    let entry = t.0.join("zcode.cjs");
    std::fs::write(&entry, "fixture").unwrap();
    let make_probe = |name: &str, accepted: bool| {
        let path = t.0.join(if cfg!(windows) {
            format!("{name}.cmd")
        } else {
            format!("{name}.sh")
        });
        let body = if cfg!(windows) {
            if accepted {
                "@echo off\r\nif \"%1\"==\"--use-system-ca\" if \"%2\"==\"-v\" (\r\n  echo v24.21.0\r\n  exit /b 0\r\n)\r\nexit /b 9\r\n"
            } else {
                "@echo off\r\nexit /b 9\r\n"
            }
        } else if accepted {
            "#!/bin/sh\nif [ \"$1\" = \"--use-system-ca\" ] && [ \"$2\" = \"-v\" ]; then\n  echo v24.21.0\n  exit 0\nfi\nexit 9\n"
        } else {
            "#!/bin/sh\nexit 9\n"
        };
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    };
    let mut env = Env::new();
    let ok_exe = make_probe("node-ok", true);
    env.insert("ZCODE_NODE".into(), path_string(&ok_exe));
    let ok_runtime = crate::runtime::Runtime::for_platform(&entry, &env, platform());
    assert_eq!(ok_runtime.node_args(&env).await, vec!["--use-system-ca"]);
    let old_exe = make_probe("node-old", false);
    env.insert("ZCODE_NODE".into(), path_string(&old_exe));
    let old_runtime = crate::runtime::Runtime::for_platform(&entry, &env, platform());
    assert!(old_runtime.node_args(&env).await.is_empty());
}

#[tokio::test]
async fn rpc_correlates_reordered_results_and_redacts_native_errors() {
    let (a, b) = tokio::io::duplex(4096);
    let (ar, aw) = tokio::io::split(a);
    let (br, mut bw) = tokio::io::split(b);
    let (peer, _) = Peer::start(ar, aw, false);
    tokio::spawn(async move {
        let mut r = BufReader::new(br).lines();
        let one: Value = serde_json::from_str(&r.next_line().await.unwrap().unwrap()).unwrap();
        let two: Value = serde_json::from_str(&r.next_line().await.unwrap().unwrap()).unwrap();
        let messages = [
            json!({"id":two["id"],"result":2}),
            json!({"id":one["id"],"error":{"code":-32000,"message":"fixture-secret"}}),
        ];
        for m in messages {
            bw.write_all(format!("{m}\n").as_bytes()).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    });
    let (a, b) = tokio::join!(
        peer.request("a", json!({}), Duration::from_secs(1), None),
        peer.request("b", json!({}), Duration::from_secs(1), None)
    );
    let e = a.unwrap_err();
    assert_eq!(e.code, -32000);
    assert!(!e.message.contains("fixture-secret"));
    assert_eq!(b.unwrap(), 2);
    peer.fail();
}
#[tokio::test]
async fn state_binding_prevents_wrong_workspace_and_records_unknown_delivery() {
    let t = Temp::new();
    let env = t.env();
    let id = format!("bb-native-{}", uuid::Uuid::new_v4());
    let mut s = State::prepare(&id, &t.0, false, &env).await.unwrap();
    s.save(json!({"ready":true})).unwrap();
    s.save(json!({"inputSubmitted":true})).unwrap();
    let loaded = State::prepare(&id, &t.0, true, &env).await.unwrap();
    assert_eq!(loaded.saved["inputSubmitted"], true);
    let other = t.0.join("other");
    std::fs::create_dir(&other).unwrap();
    assert!(State::prepare(&id, &other, true, &env).await.is_err());
    assert!(
        State::prepare("desktop-task", &t.0, true, &env)
            .await
            .is_err()
    );
}

async fn mock_service(
    reject_coding: bool,
) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(vec![]));
    let log = seen.clone();
    let handle = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let log = log.clone();
            tokio::spawn(async move {
                let (mut read, mut write) = socket.into_split();
                let mut r = BufReader::new(&mut read);
                let mut head = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("content-length:") {
                        length = line.split(':').nth(1).unwrap().trim().parse().unwrap();
                    }
                    head += &line;
                }
                let mut body = vec![0; length];
                r.read_exact(&mut body).await.unwrap();
                let path = head.split_whitespace().nth(1).unwrap();
                log.lock().unwrap().push(path.to_string());
                let start = path.starts_with("/api/v1/zcode-plan/");
                let denied = reject_coding && !start;
                let data = if start {
                    let mut b = balance();
                    b["server_time"] = json!(now() / 1000.0);
                    b["plans"][0]["starts_at"] = json!(now() / 1000.0 - 100.0);
                    b["plans"][0]["ends_at"] = json!(now() / 1000.0 + 100.0);
                    b
                } else if path.ends_with("getCustomerInfo") {
                    json!({"organizations":[{"organizationId":"org","projects":[{"projectId":"project"}]}]})
                } else if path.ends_with("/api_keys") {
                    json!([{"name":"zcode-api-key","apiKey":"key-id"}])
                } else if path.ends_with("/access_tokens") {
                    assert!(String::from_utf8_lossy(&body).contains("3.17.2"));
                    json!({"accessToken":"fixture-project-token","tokenType":"Bearer","expiresIn":3600,"expiresAt":now()/1000.0+3600.0})
                } else if path.ends_with("/subscription/list") {
                    json!([{"productName":"Coding Plan","status":"VALID","inCurrentPeriod":true}])
                } else {
                    json!({})
                };
                let body = json!({"code":200,"data":data}).to_string();
                let status = if denied { "403 Forbidden" } else { "200 OK" };
                let output = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                write.write_all(output.as_bytes()).await.unwrap();
            });
        }
    });
    (format!("http://{addr}"), seen, handle)
}
fn account_fixture(t: &Temp, family: &str, jwt_only: bool) -> Env {
    t.write("v2/credentials.json",&json!({"oauth:active_provider":family,format!("oauth:{family}:access_token"):if jwt_only{""}else{"fixture-oauth"},"zcodejwttoken":"fixture-jwt"}));
    t.write(
        "v2/telemetry-state.json",
        &json!({"deviceMid":"fixture-mid"}),
    );
    let rules:Vec<_>=["individual-coding-plan","start-plan"].iter().map(|mode|json!({"providerId":format!("account:{family}-{mode}"),"config":{"access":{"type":"zhipu-account","mode":mode,"accountType":family},"builtinModelIds":["GLM-Flash"]}})).collect();
    t.write(
        "builtin.json",
        &json!({"revision":43,"config":{"providerConfigRules":{"providerRules":rules}}}),
    );
    let mut env = t.env();
    env.insert(
        "ZCODE_BUILTIN_PROVIDER_CONFIG_FILE".into(),
        path_string(t.0.join("builtin.json")),
    );
    env.insert("ZCODE_APP_VERSION".into(), "3.17.2".into());
    env
}
#[tokio::test]
async fn both_plan_families_authenticate_without_mixing_credentials() {
    for family in ["zai", "bigmodel"] {
        let t = Temp::new();
        let env = account_fixture(&t, family, false);
        let before = std::fs::read(t.0.join("v2/credentials.json")).unwrap();
        let mut a = Account::new(env).unwrap();
        let (origin, seen, server) = mock_service(false).await;
        a.test_origin = Some(origin);
        let overlay = a.initialize().await.unwrap().unwrap();
        assert!(text(&overlay["basedOnZCodeBuiltinRevision"]).starts_with("zcode-builtin:43:"));
        assert_eq!(overlay["providers"].as_object().unwrap().len(), 2);
        let id = format!("account:{family}-start-plan");
        let mut p = json!({"sessionId":"s","requestId":"r","reason":"model-request","providerId":id,"accountAccess":{"type":"zhipu-account","mode":"start-plan","accountType":family,"entitled":true},"modelSelection":{"providerId":id,"modelId":"GLM-Flash"},"workspace":workspace(&t.0)});
        assert_eq!(
            a.authorize(&p, "s", &t.0).await["requestAuth"]["apiKey"],
            "fixture-jwt"
        );
        for key in [
            "sessionId",
            "providerId",
            "workspace",
            "modelSelection",
            "accountAccess",
            "expectedAccountScope",
            "rejectedProjectTokenFingerprint",
        ] {
            let mut bad = p.clone();
            bad[key] = json!("wrong");
            let r = a.authorize(&bad, "s", &t.0).await;
            assert_eq!(r["headersApplied"], false, "{key}");
            assert!(r.get("requestAuth").is_none());
        }
        let coding = format!("account:{family}-individual-coding-plan");
        p["providerId"] = json!(coding);
        p["modelSelection"]["providerId"] = json!(coding);
        p["accountAccess"]["mode"] = json!("individual-coding-plan");
        assert_eq!(
            a.authorize(&p, "s", &t.0).await["requestAuth"]["apiKey"],
            "fixture-project-token"
        );
        assert_eq!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|p| p.ends_with("/access_tokens"))
                .count(),
            1
        );
        assert_eq!(
            std::fs::read(t.0.join("v2/credentials.json")).unwrap(),
            before
        );
        t.write("v2/credentials.json", &json!({}));
        assert_eq!(a.authorize(&p, "s", &t.0).await["headersApplied"], false);
        server.abort();
    }
}
#[tokio::test]
async fn start_catalog_and_saved_selection_use_the_same_model_balance() {
    let t = Temp::new();
    let mut account = Account::new(account_fixture(&t, "zai", false)).unwrap();
    let (origin, _, server) = mock_service(false).await;
    account.test_origin = Some(origin);
    account.initialize().await.unwrap();

    let funded = json!({"providerId":"account:zai-start-plan","modelId":"GLM-Flash"});
    let unfunded = json!({"providerId":"account:zai-start-plan","modelId":"GLM-Other"});
    let coding = json!({"providerId":"account:zai-individual-coding-plan","modelId":"GLM-Other"});
    let snapshot = json!({"settings":{"model":{"current":unfunded,"available":[
        {"ref":unfunded},{"ref":funded},{"ref":coding}
    ]}}});
    let state = models::state(&snapshot, false, &account);
    let ids: Vec<_> = list(&state["models"]["availableModels"])
        .iter()
        .map(|m| text(&m["modelId"]))
        .collect();
    assert_eq!(ids, [models::model_id(&coding), models::model_id(&funded)]);
    assert_eq!(
        state["configOptions"][0]["options"][1]["options"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let error = account.check_model_balance(&unfunded).await.unwrap_err();
    assert!(error.message.contains("GLM-Other") && error.message.contains("Start Plan"));
    account.check_model_balance(&coding).await.unwrap();
    account.check_model_balance(&funded).await.unwrap();
    account.entitlement.as_mut().unwrap().ids.clear();
    assert_eq!(
        models::state(&snapshot, false, &account)["models"]["availableModels"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    server.abort();
}

#[tokio::test]
async fn start_survives_rejected_coding_or_jwt_only_signin() {
    for jwt_only in [true, false] {
        let t = Temp::new();
        let mut a = Account::new(account_fixture(&t, "zai", jwt_only)).unwrap();
        let (origin, _, server) = mock_service(true).await;
        a.test_origin = Some(origin);
        let o = a.initialize().await.unwrap().unwrap();
        assert!(!a.coding_ready);
        assert!(a.start_ready);
        assert_eq!(o["providers"].as_object().unwrap().len(), 1);
        server.abort();
    }
}
