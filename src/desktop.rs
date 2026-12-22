//! Read-only projection of ZCode Desktop's task index. Never open its CLI
//! history as the database for a running ACP session.
use crate::{
    common::*,
    projects::{self, Project},
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

fn unavailable(_: rusqlite::Error) -> Error {
    Error::new(
        "Cannot read ZCode Desktop tasks-index.sqlite. Check the profile, file permissions and Desktop database format.",
    )
}

fn index(env: &Env) -> Result<Connection> {
    let path = storage(env).join("tasks-index.sqlite");
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(Error::new(
            "Desktop index not found. Open ZCode Desktop in this profile or start serve without --desktop-projects.",
        ));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let wal = path.with_extension("sqlite-wal");
    let shm = path.with_extension("sqlite-shm");
    // A read-only SQLite connection may still create sidecars for a closed WAL
    // database. Use an immutable handle only while no journal needs replay.
    let db = if wal.exists() && shm.exists() {
        Connection::open_with_flags(&path, flags)
    } else {
        if wal.exists() || path.with_extension("sqlite-journal").exists() {
            return Err(Error::new(
                "Desktop index is changing. Retry after opening ZCode Desktop.",
            ));
        }
        let mut uri = url::Url::from_file_path(absolute(&path)?)
            .map_err(|_| Error::invalid("Invalid Desktop index path"))?;
        uri.set_query(Some("immutable=1"));
        Connection::open_with_flags(uri.as_str(), flags | OpenFlags::SQLITE_OPEN_URI)
    }
    .map_err(unavailable)?;
    db.busy_timeout(Duration::from_millis(500))
        .map_err(unavailable)?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")
        .map_err(unavailable)?;
    Ok(db)
}

pub fn projects(env: &Env, mut projects: Vec<Project>) -> Result<Vec<Project>> {
    let db = index(env)?;
    let mut stmt = db
        .prepare(
            "SELECT p.project_id, substr(p.name,1,512), r.root_path
         FROM projects p JOIN project_roots r ON r.project_id=p.project_id
         WHERE p.host_id='local' AND p.deleted=0 AND r.is_primary=1
         ORDER BY p.pinned DESC, p.position, p.project_id",
        )
        .map_err(unavailable)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(unavailable)?;
    for row in rows {
        let (id, name, root) = row.map_err(unavailable)?;
        let path = Path::new(&root);
        if projects::validate_id(&id).is_err() || !path.is_absolute() {
            continue;
        }
        let canonical = std::fs::canonicalize(path)
            .ok()
            .filter(|p| p.is_dir() && p.to_str().is_some());
        let available = canonical.is_some();
        let cwd = canonical.map(path_string).unwrap_or(root);
        if projects.iter().any(|p| p.id == id && p.cwd != cwd) {
            return Err(Error::invalid(
                "Desktop project ID conflicts with another directory. Rename the manual --project ID.",
            ));
        }
        let info = DesktopProject {
            id: id.clone(),
            name: name.unwrap_or_default(),
            available,
        };
        if let Some(p) = projects.iter_mut().find(|p| p.cwd == cwd) {
            // Preserve explicit IDs and avoid returning the same folder twice.
            if p.desktop.is_none() {
                p.desktop = Some(info);
            }
        } else {
            projects.push(Project {
                id,
                cwd,
                desktop: Some(info),
            });
        }
    }
    Ok(projects)
}

#[derive(Clone)]
pub struct DesktopProject {
    pub id: String,
    pub name: String,
    pub available: bool,
}

pub const PREFIX: &str = "desktop:";
pub fn tasks(
    env: &Env,
    projects: &[Project],
    include_ungrouped: bool,
    mut add: impl FnMut(u64, String, Value),
) -> Result<()> {
    let db = index(env)?;
    // No meta_json, messages, credentials, or search text are read here.
    let sql =
        "SELECT t.project_id,t.task_id,t.workspace_path,
                substr(coalesce(nullif(t.title,''),t.cli_title),1,512),
                substr(t.model,1,512),substr(coalesce(t.task_status,t.cli_last_outcome),1,64),
                max(coalesce(t.created_at,0),coalesce(t.updated_at,0),coalesce(t.cli_updated_at,0)), t.workspace_key
         FROM tasks t LEFT JOIN projects p ON t.project_id=p.project_id
         WHERE t.host_id='local' AND t.archived=0 AND t.deleted=0 AND coalesce(t.cli_deleted,0)=0
           AND (t.project_id IS NULL OR (p.deleted=0 AND p.host_id='local'))
           AND (t.created_at>0 OR t.updated_at>0 OR t.cli_updated_at>0 OR length(t.title)>0 OR length(t.cli_title)>0)";
    let mut stmt = db.prepare(sql).map_err(unavailable)?;
    let mut rows = stmt.query([]).map_err(unavailable)?;
    while let Some(row) = rows.next().map_err(unavailable)? {
        let group: Option<String> = row.get(0).map_err(unavailable)?;
        let (project_id, cwd) = match group {
            Some(group) => {
                let Some(p) = projects
                    .iter()
                    .find(|p| p.desktop.as_ref().is_some_and(|d| d.id == group))
                else {
                    continue;
                };
                (Some(p.id.as_str()), p.cwd.clone())
            }
            None if include_ungrouped => {
                let path: String = row.get(2).map_err(unavailable)?;
                if !Path::new(&path).is_absolute() {
                    continue;
                }
                (None, path)
            }
            None => continue,
        };
        let task: String = row.get(1).map_err(unavailable)?;
        if task.is_empty() || task.len() > 128 || task.chars().any(char::is_control) {
            continue;
        }
        let value = |i: usize| row.get::<_, Option<String>>(i).map_err(unavailable);
        let time = row.get::<_, i64>(6).map_err(unavailable)?.max(0) as u64;
        // The Desktop primary key is (workspace_key, task_id).
        let workspace: String = row.get(7).map_err(unavailable)?;
        let id = format!("{PREFIX}{}", hash(format!("{workspace}\0{task}")));
        let mut info = json!({"sessionId":id,"cwd":cwd,"_meta":{"zcode":{
            "source":"desktop","projectId":project_id,"taskId":task,"model":value(4)?,
            "status":value(5)?,"resumable":false
        }}});
        if let Some(title) = value(3)?.filter(|s| !s.trim().is_empty()) {
            info["title"] = json!(title);
        }
        if time > 0 {
            info["updatedAt"] = iso(time as f64);
        }
        add(time, id, info);
    }
    Ok(())
}
