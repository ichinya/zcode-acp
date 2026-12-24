use crate::common::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Mutex, OnceLock},
    time::{Duration, UNIX_EPOCH},
};
use tokio::process::Command;

#[derive(Clone, Eq, Hash, PartialEq)]
struct SystemCaCacheKey {
    executable: PathBuf,
    electron: bool,
    path_env: Option<String>,
    metadata: Option<(u64, Option<u128>)>,
}

static SYSTEM_CA_CACHE: OnceLock<Mutex<HashMap<SystemCaCacheKey, bool>>> = OnceLock::new();

/// The executable belongs to the selected CLI's bundle, never another detected
/// installation. Explicit overrides remain authoritative, including failures.
#[derive(Clone, Debug)]
pub struct Runtime {
    pub executable: PathBuf,
    pub electron: bool,
    pub source: &'static str,
}
impl Runtime {
    pub fn resolve(entry: &Path, env: &Env) -> Self {
        Self::for_platform(entry, env, platform())
    }

    pub(crate) fn for_platform(entry: &Path, env: &Env, os: &str) -> Self {
        let main = bundled_executable(entry, os);
        let bundled = main.as_deref().map(|m| helper_executable(m, os));
        if let Some(explicit) = env.get("ZCODE_NODE").filter(|s| !s.trim().is_empty()) {
            let executable = PathBuf::from(explicit);
            let electron = main.as_ref().zip(bundled.as_ref()).is_some_and(|pair| {
                let supplied = absolute(&executable).map(path_string).unwrap_or_default();
                [pair.0, pair.1].into_iter().any(|candidate| {
                    let candidate = path_string(candidate);
                    if os == "win32" {
                        supplied.eq_ignore_ascii_case(&candidate)
                    } else {
                        supplied == candidate
                    }
                })
            });
            return Self {
                executable,
                electron,
                source: "override",
            };
        }
        if let Some(executable) = bundled {
            return Self {
                executable,
                electron: true,
                source: "bundle",
            };
        }
        Self {
            executable: PathBuf::from("node"),
            electron: false,
            source: "path",
        }
    }

    pub fn environment(&self, env: &Env) -> Env {
        let mut child = env.clone();
        child.retain(|key, _| !key.eq_ignore_ascii_case("ELECTRON_RUN_AS_NODE"));
        if self.electron {
            child.insert("ELECTRON_RUN_AS_NODE".into(), "1".into());
        }
        child
    }

    pub fn info(&self) -> Value {
        json!({"kind":if self.electron {"zcode-electron"} else {"node"},
            "executable":path_string(&self.executable),"source":self.source})
    }

    pub async fn node_args(&self, env: &Env) -> Vec<&'static str> {
        if self.supports_system_ca(env).await {
            vec!["--use-system-ca"]
        } else {
            vec![]
        }
    }

    pub async fn supports_system_ca(&self, env: &Env) -> bool {
        let key = system_ca_cache_key(&self.executable, self.electron, env);
        if let Some(&cached) = SYSTEM_CA_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .get(&key)
        {
            return cached;
        }
        let supported = probe_system_ca(&self.executable, env).await;
        SYSTEM_CA_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .insert(key, supported);
        supported
    }
}

fn system_ca_cache_key(executable: &Path, electron: bool, env: &Env) -> SystemCaCacheKey {
    let path_env = env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.clone());
    let metadata = (executable.is_absolute() || executable.components().count() > 1)
        .then(|| {
            std::fs::metadata(executable).ok().map(|m| {
                (
                    m.len(),
                    m.modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos()),
                )
            })
        })
        .flatten();
    SystemCaCacheKey {
        executable: executable.to_path_buf(),
        electron,
        path_env,
        metadata,
    }
}

async fn probe_system_ca(executable: &Path, env: &Env) -> bool {
    let mut command = Command::new(executable);
    hide(&mut command);
    command
        .args(["--use-system-ca", "-v"])
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(child) = command.spawn() else {
        return false;
    };
    let Ok(Ok(output)) =
        tokio::time::timeout(Duration::from_secs(3), child.wait_with_output()).await
    else {
        return false;
    };
    output.status.success() && is_node_version_output(&output.stdout)
}

pub(crate) fn is_node_version_output(stdout: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return false;
    };
    let Some(rest) = text.trim().strip_prefix('v') else {
        return false;
    };
    let core = rest.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(maj), Some(min), Some(pat), None)
            if [maj, min, pat]
                .into_iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    )
}

// A Helper app is LSUIElement, so ELECTRON_RUN_AS_NODE children of it get no
// Dock icon; the main binary would show one per process.
fn helper_executable(main: &Path, os: &str) -> PathBuf {
    if os != "darwin" {
        return main.to_path_buf();
    }
    let helper = (|| {
        let name = main.file_name()?.to_str()?;
        let contents = main.parent()?.parent()?;
        let helper = contents
            .join("Frameworks")
            .join(format!("{name} Helper.app/Contents/MacOS/{name} Helper"));
        helper.is_file().then_some(helper)
    })();
    helper.unwrap_or_else(|| main.to_path_buf())
}

fn bundled_executable(entry: &Path, os: &str) -> Option<PathBuf> {
    if !["win32", "darwin"].contains(&os) {
        return None;
    }
    let entry = absolute(entry).ok()?;
    let glm = entry.parent()?;
    // ZCode declares its Electron runtime in the distributed CLI metadata.
    // A loose/custom JS file without that declaration continues to use Node.
    let marker = glm.join(".node-bundle-meta.json");
    if std::fs::metadata(&marker).ok()?.len() > 64 * 1024 {
        return None;
    }
    let meta = read_json(&marker).ok()?;
    if meta["runtime"] != "electron-node"
        || text(&meta["entry"]) != entry.file_name()?.to_str()?
        || !text(&meta["platform"]).starts_with(&format!("{os}-"))
    {
        return None;
    }
    let resources = glm.parent()?;
    let executable = if os == "win32" {
        resources.parent()?.join("ZCode.exe")
    } else {
        let contents = resources.parent()?;
        let plist = contents.join("Info.plist");
        let name = std::fs::metadata(&plist)
            .ok()
            .filter(|m| m.len() <= 1024 * 1024)
            .and_then(|_| std::fs::read_to_string(&plist).ok())
            .and_then(|s| plist_string(&s, "CFBundleExecutable").map(str::to_owned))
            .unwrap_or_else(|| "ZCode".into());
        // CFBundleExecutable is a basename. Do not allow a path in metadata.
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
            return None;
        }
        contents.join("MacOS").join(name)
    };
    executable.is_file().then_some(executable)
}

fn plist_string<'a>(plist: &'a str, key: &str) -> Option<&'a str> {
    let rest = plist
        .split_once(&format!("<key>{key}</key>"))?
        .1
        .trim_start();
    rest.strip_prefix("<string>")?
        .split_once("</string>")
        .map(|(s, _)| s)
}
