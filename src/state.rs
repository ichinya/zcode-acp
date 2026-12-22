use crate::{common::*, config::Config, desktop, projects};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
};
fn state_root(env: &Env) -> PathBuf {
    env.get("ZCODE_ACP_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".zcode-bridge/native-acp"))
}

fn linked(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

// Read only completed adapter bindings. The remote lock file distinguishes
// sessions created by serve (including 0.4.0) from local stdio sessions.
pub fn binding(env: &Env, id: &str, remote: bool) -> Option<(Value, u64)> {
    if !valid_id(id) {
        return None;
    }
    let dir = state_root(env).join(id);
    let meta = dir.symlink_metadata().ok()?;
    if linked(&meta) || !meta.is_dir() {
        return None;
    }
    let marker = dir.join("remote.lock");
    let is_remote = match marker.symlink_metadata() {
        Ok(m) if !linked(&m) && m.is_file() => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        _ => return None,
    };
    if is_remote != remote {
        return None;
    }
    let file = dir.join("binding.json");
    let meta = file.symlink_metadata().ok()?;
    if linked(&meta) || !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let saved = read_json(file).ok()?;
    if saved["version"] != 1
        || saved["id"] != id
        || saved["ready"] != true
        || !Path::new(text(&saved["cwd"])).is_absolute()
    {
        return None;
    }
    let time = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    Some((saved, time))
}

pub fn list_sessions(config: &Config, params: &Value) -> Result<Value> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let env = &config.env;
    let projects = config.project_catalog()?;
    let project = projects::selected(&projects, params)?;
    let remote = config.command == "serve";
    let desktop = config.network.desktop_projects;
    let source = params
        .pointer("/_meta/zcode/source")
        .and_then(Value::as_str);
    if source == Some("desktop") && !desktop {
        return Err(Error::invalid(
            "Desktop tasks require serve --desktop-projects",
        ));
    }
    if !matches!(source, None | Some("desktop" | "acp")) {
        return Err(Error::invalid("Expected session source acp or desktop"));
    }
    let cwd = match params.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if Path::new(s).is_absolute() => Some(s),
        _ => return Err(Error::invalid("cwd must be an absolute path")),
    };
    let cursor = match params.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.len() < 256 => {
            let pair = URL_SAFE_NO_PAD
                .decode(s)
                .ok()
                .and_then(|b| serde_json::from_slice::<(u64, String)>(&b).ok())
                .filter(|(_, id)| valid_id(id) || (desktop && id.starts_with(desktop::PREFIX)))
                .ok_or_else(|| Error::invalid("Invalid session cursor"))?;
            Some(pair)
        }
        _ => return Err(Error::invalid("Invalid session cursor")),
    };
    const PAGE: usize = 50;
    let mut page = std::collections::BTreeMap::new();
    let mut add = |time: u64, id: String, info: Value| {
        if cwd.is_some_and(|s| s != text(&info["cwd"])) {
            return;
        }
        let key = (time, id);
        if cursor.as_ref().is_some_and(|c| &key >= c) {
            return;
        }
        page.insert(key, info);
        if page.len() > PAGE + 1 {
            page.pop_first();
        }
    };
    if desktop && source != Some("acp") {
        let visible = project.map(std::slice::from_ref).unwrap_or(&projects);
        desktop::tasks(
            env,
            visible,
            project.is_none() && config.network.selected.is_none(),
            &mut add,
        )?;
    }
    if source != Some("desktop") {
        let entries = match std::fs::read_dir(state_root(env)) {
            Ok(e) => Some(e),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(Error::new("Cannot list ACP sessions")),
        };
        for entry in entries.into_iter().flatten().flatten() {
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            let Some((saved, time)) = binding(env, &id, remote) else {
                continue;
            };
            let path = text(&saved["cwd"]);
            let mut info = json!({"sessionId":id,"cwd":path,"updatedAt":iso(time as f64)});
            if remote {
                let Some(p) = projects
                    .iter()
                    .find(|p| p.cwd == path && project.is_none_or(|s| s.id == p.id))
                else {
                    continue;
                };
                info["_meta"] = json!({"zcode":{"projectId":p.id}});
            }
            if desktop {
                if let Some(title) = saved["title"].as_str() {
                    info["title"] = json!(title);
                }
                if let Some(model) = saved
                    .pointer("/preferences/model/modelId")
                    .and_then(Value::as_str)
                {
                    info["_meta"]["zcode"]["model"] = json!(model);
                }
                info["_meta"]["zcode"]["source"] = json!("acp");
                info["_meta"]["zcode"]["resumable"] = json!(true);
            }
            add(time, id, info);
        }
    }
    let mut result = json!({});
    if page.len() > PAGE {
        page.pop_first();
        result["nextCursor"] =
            json!(URL_SAFE_NO_PAD.encode(serde_json::to_vec(page.first_key_value().unwrap().0)?));
    }
    result["sessions"] = Value::Array(page.into_values().rev().collect());
    Ok(result)
}

pub struct State {
    pub directory: PathBuf,
    pub saved: Value,
}
impl State {
    pub async fn prepare(id: &str, cwd: &Path, resume: bool, env: &Env) -> Result<Self> {
        if !valid_id(id) {
            return Err(Error::invalid(
                "Only sessions created by this adapter can be resumed",
            ));
        }
        let base = state_root(env);
        let directory = base.join(id);
        let canonical = path_string(std::fs::canonicalize(cwd)?);
        let saved = if resume {
            let s = read_json(directory.join("binding.json")).map_err(|_| {
                Error::new(
                    "Native session binding is missing or unreadable; no new session was created",
                )
            })?;
            if s["version"] != 1 || s["id"] != id || s["cwd"] != canonical || s["ready"] != true {
                return Err(Error::new(
                    "Native session binding does not match this workspace or creation is incomplete",
                ));
            }
            s
        } else {
            private_directory(&base, true)?;
            private_directory(&directory, false)?;
            json!({"version":1,"id":id,"cwd":canonical,"ready":false,"inputSubmitted":false})
        };
        let meta = std::fs::symlink_metadata(&directory)?;
        if linked(&meta) || !meta.is_dir() {
            return Err(Error::new(
                "Native ACP session state cannot be a symbolic link or reparse point",
            ));
        }
        protect(&directory).await?;
        let mut state = Self { directory, saved };
        if !resume {
            state.save(json!({}))?;
        }
        Ok(state)
    }
    pub fn environment(&self, env: &Env) -> Env {
        let mut e = env.clone();
        e.insert(
            "ZCODE_SESSION_DB_PATH".into(),
            path_string(self.directory.join("db.sqlite")),
        );
        e.insert(
            "ZCODE_LOG_DIR".into(),
            path_string(self.directory.join("logs")),
        );
        e
    }
    pub fn save(&mut self, patch: Value) -> Result<()> {
        let mut next = self.saved.clone();
        for (k, v) in patch
            .as_object()
            .ok_or_else(|| Error::new("Invalid state update"))?
        {
            next[k] = v.clone();
        }
        let temporary = self
            .directory
            .join(format!("binding-{}.tmp", uuid::Uuid::new_v4()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(&temporary)?;
        f.write_all(serde_json::to_string(&next)?.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&temporary, self.directory.join("binding.json"))?;
        self.saved = next;
        Ok(())
    }
    pub fn preferences(&mut self, snapshot: &Value) -> Result<()> {
        let mut p = json!({"mode":snapshot["settings"]["mode"]["current"]});
        if !snapshot["settings"]["model"]["current"].is_null() {
            p["model"] = snapshot["settings"]["model"]["current"].clone();
        }
        self.save(json!({"preferences":p}))
    }
}
pub fn valid_id(s: &str) -> bool {
    s.strip_prefix("bb-native-")
        .is_some_and(|v| v.len() == 36 && uuid::Uuid::parse_str(v).is_ok())
}
fn private_directory(p: &Path, recursive: bool) -> Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(recursive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(p)?;
    Ok(())
}
async fn protect(p: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    {
        use base64::Engine;
        // Embedded helper survives relocation of the single binary. The path is
        // an environment value, never interpolated into PowerShell source.
        let script = include_str!("../native/protect-state.ps1");
        let body = script.lines().skip(1).collect::<Vec<_>>().join("\n");
        let body = format!("$Directory = $env:ZCODE_ACP_PROTECT_DIR\n{body}");
        let bytes: Vec<_> = body.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let mut c = tokio::process::Command::new("powershell.exe");
        hide(&mut c);
        c.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .env("ZCODE_ACP_PROTECT_DIR", p)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
        let result = tokio::time::timeout(std::time::Duration::from_secs(15), c.status()).await;
        if !matches!(result,Ok(Ok(s))if s.success()) {
            return Err(Error::new(
                "Cannot protect native session directory with a current-user Windows ACL",
            ));
        }
    }
    Ok(())
}
