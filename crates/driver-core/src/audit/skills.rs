//! Skills (`skill.*`, user-only): the project's skills under `.driver/skills/`, the
//! personal library under `<appdata>/library/skills/`, and their generated copies under
//! `.claude/skills/` (where the Claude CLI finds them). Every change re-places the
//! copies and publishes `skill.updated`. Agents never write skills: they propose.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use driver_audit::fsutil;
use driver_audit::skills::{
    self as dskills, add_from_library, library_skills_dir, promote_skill, read_skill,
    update_from_library, validate_skill_name, CopyOutcome, InventoryInput, SKILLS_DIR,
    SKILL_FILE,
};
use driver_proto::audit::{FileChange, FileChangeKind, ProposalFile, SkillScope};
use driver_proto::methods::{
    ProjectRef, SkillChangeResult, SkillGetParams, SkillGetResult, SkillListResult, SkillRef,
    SkillSaveParams,
};
use driver_proto::notifications::{SkillUpdated, SkillUpdatedParams};

use super::{place_skills, proposal_err, proposal_store, skill_err, Snapshot, EST};
use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::review::blocking;
use crate::util;

fn project_dir(p: &ProjectCtx) -> PathBuf {
    p.root.join(SKILLS_DIR)
}

fn library_dir(app: &App) -> PathBuf {
    library_skills_dir(&app.paths.root)
}

fn invalid(problems: Vec<String>) -> CoreError {
    CoreError::with_data(
        driver_proto::ErrorCode::ProposalInvalid,
        problems.join("; "),
        serde_json::json!({ "problems": problems }),
    )
}

/// Re-place the generated copies, publish `skill.updated` and `instructions.updated`.
fn changed(app: &App, p: &ProjectCtx, name: &str) {
    let mut paths = place_skills(app, p);
    paths.push(format!("{SKILLS_DIR}/{name}"));
    app.bus.publish::<SkillUpdated>(
        Some(&p.id),
        None,
        &SkillUpdatedParams {
            project_id: p.id.clone(),
            names: vec![name.to_string()],
        },
    );
    super::publish_instructions(app, p, paths);
}

fn copy_result(o: CopyOutcome) -> SkillChangeResult {
    SkillChangeResult {
        name: o.name,
        changes: o.changes,
    }
}

/// `skill.list`: project and library skills with standing cost, usage and pending
/// proposals.
pub async fn list(app: &Arc<App>, r: ProjectRef) -> CoreResult<SkillListResult> {
    let p = app.project(&r.project_id)?;
    let (a2, p2) = (app.clone(), p.clone());
    blocking(move || {
        let snap = Snapshot::load(&p2)?;
        let pending = proposal_store(&a2, &p2)?.pending().map_err(proposal_err)?;
        let lib = library_dir(&a2);
        let skills = dskills::skill_inventory(&InventoryInput {
            project_skills: &project_dir(&p2),
            library_skills: Some(&lib),
            events: &snap.events,
            extras: &snap.extras,
            proposals: &pending,
            estimator: &EST,
        });
        Ok(SkillListResult { skills })
    })
    .await
}

/// `skill.get`: every file of a skill, `SKILL.md` first.
pub async fn get(app: &Arc<App>, params: SkillGetParams) -> CoreResult<SkillGetResult> {
    let p = app.project(&params.project_id)?;
    validate_skill_name(&params.name).map_err(|e| invalid(vec![e]))?;
    let lib = library_dir(app);
    blocking(move || {
        let try_scope = |scope: SkillScope| -> Option<(SkillScope, PathBuf)> {
            let base = match scope {
                SkillScope::Project => project_dir(&p),
                SkillScope::Library => lib.clone(),
            };
            let dir = base.join(&params.name);
            dir.join(SKILL_FILE).is_file().then_some((scope, dir))
        };
        let found = match params.scope {
            Some(s) => try_scope(s),
            None => try_scope(SkillScope::Project).or_else(|| try_scope(SkillScope::Library)),
        };
        let Some((scope, dir)) = found else {
            return Err(CoreError::not_found(format!("skill {}", params.name)));
        };
        let entry = read_skill(&dir);
        let mut files = Vec::new();
        for f in &entry.files {
            let bytes = std::fs::read(dir.join(&f.rel))?;
            files.push(ProposalFile {
                path: f.rel.clone(),
                text: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        files.sort_by(|a, b| {
            (a.path != SKILL_FILE)
                .cmp(&(b.path != SKILL_FILE))
                .then_with(|| a.path.cmp(&b.path))
        });
        Ok(SkillGetResult {
            name: params.name,
            scope,
            files,
        })
    })
    .await
}

/// `skill.promote`: copy a project skill into the personal library.
pub async fn promote(app: &Arc<App>, r: SkillRef) -> CoreResult<SkillChangeResult> {
    let p = app.project(&r.project_id)?;
    let (a2, p2) = (app.clone(), p.clone());
    blocking(move || {
        let o = promote_skill(&project_dir(&p2), &library_dir(&a2), &r.name).map_err(skill_err)?;
        a2.bus.publish::<SkillUpdated>(
            Some(&p2.id),
            None,
            &SkillUpdatedParams {
                project_id: p2.id.clone(),
                names: vec![r.name.clone()],
            },
        );
        Ok(copy_result(o))
    })
    .await
}

/// `skill.library.add`: copy a library skill into the project.
pub async fn library_add(app: &Arc<App>, r: SkillRef) -> CoreResult<SkillChangeResult> {
    let p = app.project(&r.project_id)?;
    let (a2, p2) = (app.clone(), p.clone());
    blocking(move || {
        let o =
            add_from_library(&project_dir(&p2), &library_dir(&a2), &r.name).map_err(skill_err)?;
        changed(&a2, &p2, &r.name);
        Ok(copy_result(o))
    })
    .await
}

/// `skill.library.update`: replace the project copy with the library copy.
pub async fn library_update(app: &Arc<App>, r: SkillRef) -> CoreResult<SkillChangeResult> {
    let p = app.project(&r.project_id)?;
    let (a2, p2) = (app.clone(), p.clone());
    blocking(move || {
        let o = update_from_library(&project_dir(&p2), &library_dir(&a2), &r.name)
            .map_err(skill_err)?;
        changed(&a2, &p2, &r.name);
        Ok(copy_result(o))
    })
    .await
}

fn write_file(dir: &Path, rel: &str, text: &str, out: &mut Vec<FileChange>, prefix: &str) -> CoreResult<()> {
    let parts = fsutil::validate_rel_path(rel).map_err(|e| invalid(vec![format!("{rel}: {e}")]))?;
    fsutil::ensure_no_links(dir, &parts).map_err(|e| invalid(vec![e]))?;
    let path = fsutil::join_parts(dir, &parts);
    let before = std::fs::read(&path).ok();
    if before.as_deref() == Some(text.as_bytes()) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    fsutil::atomic_write(&path, text.as_bytes())?;
    out.push(FileChange {
        path: format!("{prefix}/{}", parts.join("/")),
        kind: if before.is_some() {
            FileChangeKind::Modified
        } else {
            FileChangeKind::Created
        },
        bytes: text.len() as u64,
    });
    Ok(())
}

/// `skill.save` (user-only): write `SKILL.md` (and, with `files`, exactly these other
/// files) of a project skill.
pub async fn save(app: &Arc<App>, params: SkillSaveParams) -> CoreResult<SkillChangeResult> {
    let p = app.project(&params.project_id)?;
    validate_skill_name(&params.name).map_err(|e| invalid(vec![e]))?;
    let doc = dskills::parse_skill_md(&params.name, &params.content);
    if !doc.problems.is_empty() {
        return Err(invalid(doc.problems));
    }
    let (a2, p2) = (app.clone(), p.clone());
    blocking(move || {
        let root_parts = vec![".driver".to_string(), "skills".to_string(), params.name.clone()];
        fsutil::ensure_no_links(&p2.root, &root_parts).map_err(|e| invalid(vec![e]))?;
        let dir = project_dir(&p2).join(&params.name);
        std::fs::create_dir_all(&dir)?;
        let prefix = format!("{SKILLS_DIR}/{}", params.name);
        let mut changes = Vec::new();
        write_file(&dir, SKILL_FILE, &params.content, &mut changes, &prefix)?;
        if let Some(files) = &params.files {
            let mut keep: Vec<String> = vec![SKILL_FILE.to_string()];
            for f in files {
                if f.path == SKILL_FILE {
                    continue;
                }
                write_file(&dir, &f.path, &f.text, &mut changes, &prefix)?;
                keep.push(fsutil::validate_rel_path(&f.path).map(|v| v.join("/")).unwrap_or_default());
            }
            for f in read_skill(&dir).files {
                if keep.contains(&f.rel) || f.rel.split('/').any(|c| c.starts_with('.')) {
                    continue;
                }
                std::fs::remove_file(dir.join(&f.rel))?;
                changes.push(FileChange {
                    path: format!("{prefix}/{}", f.rel),
                    kind: FileChangeKind::Deleted,
                    bytes: 0,
                });
            }
        }
        changed(&a2, &p2, &params.name);
        tracing::info!(project = %p2.id, skill = %params.name, files = changes.len(), "skill saved");
        Ok(SkillChangeResult {
            name: params.name,
            changes,
        })
    })
    .await
}

/// `skill.remove` (user-only): delete a project skill and its generated copy.
pub async fn remove(app: &Arc<App>, r: SkillRef) -> CoreResult<SkillChangeResult> {
    let p = app.project(&r.project_id)?;
    validate_skill_name(&r.name).map_err(|e| invalid(vec![e]))?;
    let (a2, p2) = (app.clone(), p.clone());
    blocking(move || {
        let dir = project_dir(&p2).join(&r.name);
        if !dir.is_dir() {
            return Err(CoreError::not_found(format!("skill {}", r.name)));
        }
        let parts = vec![".driver".to_string(), "skills".to_string(), r.name.clone()];
        fsutil::ensure_no_links(&p2.root, &parts).map_err(|e| invalid(vec![e]))?;
        let changes: Vec<FileChange> = read_skill(&dir)
            .files
            .into_iter()
            .map(|f| FileChange {
                path: format!("{SKILLS_DIR}/{}/{}", r.name, f.rel),
                kind: FileChangeKind::Deleted,
                bytes: 0,
            })
            .collect();
        std::fs::remove_dir_all(&dir)?;
        changed(&a2, &p2, &r.name);
        tracing::info!(project = %p2.id, skill = %r.name, at = %util::slash(&dir), "skill removed");
        Ok(SkillChangeResult {
            name: r.name,
            changes,
        })
    })
    .await
}
