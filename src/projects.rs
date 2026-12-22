use crate::{common::*, state};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Clone)]
pub struct Project {
    pub id: String,
    pub cwd: String,
}

pub fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(Error::invalid(
            "Project ID must be 1-64 letters, numbers, underscores or hyphens",
        ));
    }
    Ok(())
}

pub fn configure(workspace: Option<&str>, entries: &[String]) -> Result<Vec<Project>> {
    let mut projects = Vec::new();
    let mut add = |id: &str, dir: &str| -> Result<()> {
        validate_id(id)?;
        let cwd = std::fs::canonicalize(dir)
            .ok()
            .filter(|p| p.is_dir() && p.to_str().is_some())
            .ok_or_else(|| Error::invalid("Expected an existing project directory"))?;
        let cwd = path_string(cwd);
        if projects
            .iter()
            .any(|p: &Project| p.id == id || p.cwd == cwd)
        {
            return Err(Error::invalid("Duplicate project ID or directory"));
        }
        projects.push(Project {
            id: id.to_owned(),
            cwd,
        });
        Ok(())
    };
    // Explicit projects replace the implicit current directory.
    if workspace.is_some() || entries.is_empty() {
        add("default", workspace.unwrap_or("."))?;
    }
    for entry in entries {
        let (id, dir) = entry
            .split_once('=')
            .ok_or_else(|| Error::invalid("serve requires --project ID=DIR"))?;
        add(id, dir)?;
    }
    Ok(projects)
}

pub fn list_projects(projects: &[Project]) -> Value {
    let entries: Vec<_> = projects
        .iter()
        .map(|p| json!({"projectId":p.id,"cwd":p.cwd}))
        .collect();
    json!({"defaultProjectId":projects[0].id,"projects":entries})
}

pub fn selected<'a>(projects: &'a [Project], params: &Value) -> Result<Option<&'a Project>> {
    let Some(value) = params
        .get("projectId")
        .or_else(|| params.pointer("/_meta/zcode/projectId"))
    else {
        return Ok(None);
    };
    let project = projects.iter().find(|p| value == &p.id).ok_or_else(|| {
        Error::invalid("Unknown project. Use project/list to see allowed projects.")
    })?;
    Ok(Some(project))
}

pub fn resolve<'a>(
    projects: &'a [Project],
    params: &Value,
    resume: bool,
    env: &Env,
) -> Result<&'a Project> {
    let selected = selected(projects, params)?;
    let project = if resume {
        let unavailable = || Error::invalid("Remote session unavailable for this project");
        let (binding, _) =
            state::binding(env, text(&params["sessionId"]), true).ok_or_else(unavailable)?;
        projects
            .iter()
            .find(|p| binding["cwd"] == p.cwd && selected.is_none_or(|s| s.id == p.id))
            .ok_or_else(unavailable)?
    } else {
        selected.unwrap_or(&projects[0])
    };
    // Don't follow a replacement symlink after startup.
    let path = Path::new(&project.cwd);
    if !path.is_dir()
        || std::fs::canonicalize(path).map(path_string).ok().as_ref() != Some(&project.cwd)
    {
        return Err(Error::invalid(
            "Project directory changed or unavailable. Restart the server.",
        ));
    }
    Ok(project)
}
