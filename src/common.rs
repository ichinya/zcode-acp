use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const START_BALANCE_ERROR: &str =
    "Start Plan model balance is unavailable, expired or exhausted";
pub type Env = HashMap<String, String>;
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, Clone)]
pub struct Error {
    pub code: i64,
    pub message: String,
}
impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: message.into(),
        }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
        }
    }
    pub fn native(code: i64, diagnostic: &Value) -> Self {
        if let Some(message) = provider_error_message(diagnostic) {
            return Self {
                code,
                message: message.into(),
            };
        }
        Self {
            code,
            message: format!(
                "ZCode runtime reported an error (code {code}); native diagnostic contents omitted"
            ),
        }
    }
    pub fn wire(&self) -> Value {
        json!({"code": self.code, "message": self.message})
    }
}

// Return only recognized explanations. Even the native message and detail fields
// can contain credentials or request bodies.
fn provider_error_message(diagnostic: &Value) -> Option<&'static str> {
    const CONTENT_FILTER: &str =
        "Z.ai остановил запрос или генерацию ответа по правилам обработки содержимого (код 1301).";
    const TLS_VALIDATION: &str = "Ошибка проверки TLS-сертификата при запросе к провайдеру. Проверьте системные корневые сертификаты, антивирус или прокси.";
    const FIVE_HOURS: &str =
        "Исчерпан пятичасовой лимит ZCode. Повторите запрос после сброса квоты.";
    const WEEK: &str = "Исчерпан недельный лимит ZCode. Повторите запрос после сброса квоты.";
    const QUOTA: &str = "Исчерпан лимит использования ZCode. Повторите запрос после сброса квоты.";
    const TIMEOUT: &str =
        "Истекло время ожидания ответа по сети. Проверьте подключение к сети и повторите запрос.";
    let mut fallback = None;
    // RPC and turn.failed may wrap the model error in a single data or cause
    // field. Only inspect known wrappers, never arbitrary request data or stacks.
    for error in [
        diagnostic.pointer("/data/error"),
        diagnostic.get("error"),
        Some(diagnostic),
    ]
    .into_iter()
    .flatten()
    .flat_map(|e| [e.get("data"), e.get("cause"), Some(e)])
    .flatten()
    {
        let attribution = &error["attribution"];
        if matches!(attribution["source"].as_str(), Some("network" | "provider"))
            && attribution["reason"] == "timeout"
        {
            fallback.get_or_insert(TIMEOUT);
        }
        for field in [
            error.pointer("/attribution/providerErrorCode"),
            error.get("code"),
        ]
        .into_iter()
        .flatten()
        {
            if field
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("MODEL_TLS_VALIDATION_FAILED"))
            {
                return Some(TLS_VALIDATION);
            }
            match field.as_u64().or_else(|| field.as_str()?.parse().ok()) {
                Some(1301) => return Some(CONTENT_FILTER),
                Some(1316 | 1318 | 1320) => return Some(FIVE_HOURS),
                Some(1317 | 1319 | 1321) => return Some(WEEK),
                Some(1308 | 1310) => fallback = Some(QUOTA),
                _ => {}
            }
        }
        for field in [
            "underlyingErrorMessage",
            "underlyingErrorDetail",
            "message",
            "detail",
        ] {
            let Some(message) = error[field].as_str() else {
                continue;
            };
            if message.contains(START_BALANCE_ERROR) {
                return Some(
                    "У выбранной модели нет активного баланса в Start Plan. Выберите другую модель или план.",
                );
            }
            let message = message.to_ascii_lowercase();
            if message.contains("insufficient start plan balance") {
                return Some(
                    "Недостаточно токенов в Start Plan. Выберите другую модель или переключитесь на Coding Plan.",
                );
            }
            if message.contains("zcode account request failed: timeout") {
                return Some(
                    "Истекло время ожидания ответа от сервиса аккаунтов ZCode. Проверьте подключение к сети и повторите запрос.",
                );
            }
            if attribution["source"] != "tool" && message.contains("connect timeout error") {
                return Some(
                    "Не удалось подключиться к API за отведённое время. Проверьте подключение к сети и повторите запрос.",
                );
            }
            if message.contains("[1301][system detected potentially unsafe or sensitive content") {
                return Some(CONTENT_FILTER);
            }
            if message.contains("tls validation failed for the provider request") {
                return Some(TLS_VALIDATION);
            }
            if message.contains("today's free usage is used up") {
                return Some(if message.contains("it resets at 00:00 utc") {
                    "Исчерпана суточная бесплатная квота провайдера. Она обновится в 00:00 UTC. После сброса продолжите в этом чате."
                } else {
                    "Исчерпана суточная бесплатная квота провайдера. Продолжите в этом чате после сброса квоты."
                });
            }
            if message.contains("is not part of the free tier") {
                return Some(
                    "Выбранная модель недоступна на бесплатном тарифе провайдера. Выберите бесплатную модель или пополните баланс у провайдера.",
                );
            }
            if let Some((_, period)) = message.split_once("usage limit reached for ") {
                let period = period.strip_prefix("the past ").unwrap_or(period);
                let mut words = period.split(|c: char| !c.is_ascii_alphanumeric());
                match (words.next(), words.next()) {
                    (Some("5"), Some("hour" | "hours")) => return Some(FIVE_HOURS),
                    (Some("7"), Some("day" | "days")) => return Some(WEEK),
                    _ => fallback = Some(QUOTA),
                }
            }
        }
    }
    fallback
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self::new("File or process operation failed")
    }
}
impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::new("Invalid JSON data")
    }
}
pub fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
pub fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}
pub fn hash(s: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(s.as_ref()) {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}
pub fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}
pub fn platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}
pub fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        v => v,
    }
}
pub fn absolute(path: impl AsRef<Path>) -> Result<PathBuf> {
    let p = path.as_ref();
    let absolute = if p.is_absolute() {
        p.to_owned()
    } else {
        std::env::current_dir()?.join(p)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}
pub fn path_string(p: impl AsRef<Path>) -> String {
    let s = p.as_ref().to_string_lossy();
    if cfg!(windows) {
        if let Some(x) = s.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{x}");
        }
        if let Some(x) = s.strip_prefix(r"\\?\") {
            return x.to_string();
        }
    }
    if cfg!(windows) {
        s.replace('/', "\\")
    } else {
        s.into_owned()
    }
}
pub fn workspace(cwd: &Path) -> Value {
    let p = path_string(cwd);
    json!({"workspacePath":p,"workspaceKey":p})
}
pub fn storage_root(env: &Env) -> PathBuf {
    env.get("ZCODE_STORAGE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env.get("ZCODE_DATA_BASE_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(home)
                .join(".zcode")
        })
}
pub fn storage(env: &Env) -> PathBuf {
    storage_root(env).join("v2")
}
pub fn read_json(p: impl AsRef<Path>) -> Result<Value> {
    let f = std::fs::File::open(p)?;
    if f.metadata()?.len() > 64 * 1024 * 1024 {
        return Err(Error::new("JSON file exceeds size limit"));
    }
    Ok(serde_json::from_reader(f)?)
}
pub fn number(v: &Value) -> Option<f64> {
    let n = v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())?;
    (n.is_finite() && n >= 0.0).then_some(n)
}
pub fn epoch(v: &Value) -> Option<f64> {
    number(v).filter(|n| *n > 0.0).map(|n| n * 1000.0)
}
pub fn iso(ms: f64) -> Value {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|x| json!(x.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)))
        .unwrap_or(Value::Null)
}
pub fn hide(command: &mut tokio::process::Command) {
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    #[cfg(not(windows))]
    let _ = command;
}
