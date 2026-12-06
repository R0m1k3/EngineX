//! Skills Codex : `<data>/workspace/skills/<nom>/SKILL.md` (+ fichiers),
//! copiées dans `CODEX_HOME/skills` au démarrage de chaque sandbox. Les skills
//! livrées (`memory`, `memory-compaction`) sont posées au démarrage si elles
//! manquent, jamais écrasées.

pub mod save;
pub mod stage;
pub mod store;

use std::{
    io,
    path::{Path, PathBuf},
};

use axum::{
    Json,
    extract::{Path as UrlPath, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    error::{ApiError, ApiJson},
    state::AppState,
    system::{set_setting, setting},
    workspace::slugify,
};

pub const SHIPPED: &[(&str, &str)] = &[
    ("memory", include_str!("../skills/memory/SKILL.md")),
    (
        "memory-compaction",
        include_str!("../skills/memory-compaction/SKILL.md"),
    ),
];

const DISABLED_KEY: &str = "skills.disabled";
pub const ALWAYS_KEY: &str = "skills.always";
/// Plafond cumulé des `SKILL.md` des compétences toujours actives.
pub const ALWAYS_MAX: usize = 8 * 1024;
pub(crate) const MAX_SKILL: usize = 64 * 1024;

pub fn dir(state: &AppState) -> PathBuf {
    state.config().data_dir.join("workspace/skills")
}

pub(crate) fn valid_name(n: &str) -> bool {
    slugify(n).as_deref() == Some(n)
}

fn write_atomic(path: &Path, data: &str) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| io::Error::other("chemin sans dossier"))?;
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Pose les skills livrées absentes.
pub fn boot(state: &AppState) -> anyhow::Result<()> {
    let root = dir(state);
    std::fs::create_dir_all(&root)?;
    for (name, content) in SHIPPED {
        let d = root.join(name);
        if std::fs::symlink_metadata(&d).is_err() {
            write_atomic(&d.join("SKILL.md"), content)?;
        }
    }
    Ok(())
}

/// `(name, description)` du frontmatter `---` en tête (clés sur une ligne).
pub fn parse_frontmatter(content: &str) -> Option<(String, String)> {
    let mut lines = content.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let (mut name, mut desc) = (None, None);
    for l in lines {
        if l.trim_end() == "---" {
            let unquote = |s: &str| s.trim().trim_matches('"').trim_matches('\'').trim().to_string();
            let name = unquote(name?);
            let desc = unquote(desc?);
            return (!name.is_empty() && !desc.is_empty()).then_some((name, desc));
        }
        if let Some(v) = l.strip_prefix("name:") {
            name = Some(v);
        } else if let Some(v) = l.strip_prefix("description:") {
            desc = Some(v);
        }
    }
    None
}

async fn disabled(state: &AppState) -> Vec<String> {
    setting(state, DISABLED_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}

/// Noms des compétences toujours actives, dans l'ordre de la liste.
pub async fn always(state: &AppState) -> Vec<String> {
    setting(state, ALWAYS_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}

async fn store_always(state: &AppState, list: &[String]) -> Result<(), ApiError> {
    set_setting(state, ALWAYS_KEY, Some(&serde_json::to_string(list)?)).await?;
    Ok(())
}

/// Ajoute en fin de liste les noms absents (sans doublon).
pub async fn set_always(state: &AppState, names: &[String]) -> Result<(), ApiError> {
    let mut list = always(state).await;
    for n in names {
        if !list.contains(n) {
            list.push(n.clone());
        }
    }
    store_always(state, &list).await
}

pub async fn unset_always(state: &AppState, name: &str) -> Result<(), ApiError> {
    let mut list = always(state).await;
    list.retain(|n| n != name);
    store_always(state, &list).await
}

pub struct AlwaysEntry {
    pub name: String,
    pub bytes: usize,
    pub included: bool,
}

/// Compétences toujours actives, dans l'ordre de la liste : les désactivées,
/// invalides ou absentes sont sautées ; `included` tant que le cumul des
/// incluses reste ≤ `ALWAYS_MAX` (une trop grosse est sautée, une suivante plus
/// petite peut entrer).
pub async fn always_entries(state: &AppState) -> Vec<AlwaysEntry> {
    let off = disabled(state).await;
    let root = dir(state);
    let mut total = 0;
    let mut out = Vec::new();
    for name in always(state).await {
        if off.contains(&name) {
            continue;
        }
        let Some((content, _)) = read_skill(&root, &name) else {
            continue;
        };
        let bytes = content.len();
        let included = total + bytes <= ALWAYS_MAX;
        if included {
            total += bytes;
        }
        out.push(AlwaysEntry { name, bytes, included });
    }
    out
}

/// Bloc joint à la mémoire : `SKILL.md` complets des compétences incluses, ou
/// `""` s'il n'y en a aucune.
pub async fn always_block(state: &AppState) -> String {
    let root = dir(state);
    let mut out = String::new();
    for e in always_entries(state).await.into_iter().filter(|e| e.included) {
        if let Some((content, _)) = read_skill(&root, &e.name) {
            if out.is_empty() {
                out.push_str("### Compétences toujours actives\nApplique-les à chaque tâche.\n");
            }
            out.push_str(&format!("\n#### {}\n{}", e.name, content));
            if !content.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    out
}

/// Skill valide : dossier réel (pas un lien), `SKILL.md` lisible, frontmatter
/// dont le `name` est le nom du dossier.
fn read_skill(root: &Path, name: &str) -> Option<(String, String)> {
    if !valid_name(name) {
        return None;
    }
    let d = root.join(name);
    if !std::fs::symlink_metadata(&d).ok()?.is_dir() {
        return None;
    }
    let f = d.join("SKILL.md");
    if !std::fs::symlink_metadata(&f).ok()?.is_file() {
        return None;
    }
    let content = std::fs::read_to_string(f).ok()?;
    let (n, desc) = parse_frontmatter(&content)?;
    (n == name).then_some((content, desc))
}

fn names(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    out.sort();
    out
}

/// Copie les skills actives dans `codex_home/skills`, sans suivre de lien :
/// l'ancien `skills` (dossier, fichier ou lien) est retiré, le nouveau créé
/// par `create_dir`, chaque fichier par `File::create_new`. `enabled = false` :
/// dossier `skills` vide.
pub async fn install_into(state: &AppState, codex_home: &Path, enabled: bool) -> io::Result<()> {
    let off = disabled(state).await;
    let target = codex_home.join("skills");
    match std::fs::symlink_metadata(&target) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(&target)?,
        Ok(_) => std::fs::remove_file(&target)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::create_dir(&target)?;
    if !enabled {
        return Ok(());
    }
    let root = dir(state);
    for name in names(&root) {
        if off.contains(&name) {
            continue;
        }
        if read_skill(&root, &name).is_none() {
            tracing::warn!("skill {name} invalide (SKILL.md ou frontmatter) : non installée");
            continue;
        }
        if let Err(e) = copy_tree(&root.join(&name), &target.join(&name)) {
            tracing::warn!("skill {name} : copie impossible : {e}");
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::create_dir(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else if ft.is_file() {
            let mut from = std::fs::File::open(entry.path())?;
            let mut out = std::fs::File::create_new(&to)?;
            io::copy(&mut from, &mut out)?;
        } else {
            tracing::warn!(
                "skill : {} n'est ni un fichier ni un dossier, sauté",
                entry.path().display()
            );
        }
    }
    Ok(())
}

// ---- API ----

pub async fn list(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let root = dir(&state);
    let off = disabled(&state).await;
    let list = always(&state).await;
    let entries = always_entries(&state).await;
    let always_bytes: usize = entries.iter().filter(|e| e.included).map(|e| e.bytes).sum();
    let skills: Vec<Value> = names(&root)
        .into_iter()
        .map(|n| {
            let skill = read_skill(&root, &n);
            json!({
                "always": list.contains(&n),
                "always_included": entries.iter().any(|e| e.name == n && e.included),
                "name": n,
                "description": skill.as_ref().map(|s| &s.1),
                "valid": skill.is_some(),
                "shipped": SHIPPED.iter().any(|(s, _)| *s == n),
                "enabled": !off.contains(&n),
            })
        })
        .collect();
    Ok(Json(
        json!({ "skills": skills, "always_bytes": always_bytes, "always_max": ALWAYS_MAX }),
    ))
}

pub async fn get(State(state): State<AppState>, UrlPath(name): UrlPath<String>) -> Result<Json<Value>, ApiError> {
    if !valid_name(&name) {
        return Err(ApiError::NotFound);
    }
    let f = dir(&state).join(&name).join("SKILL.md");
    if !std::fs::symlink_metadata(&f).is_ok_and(|m| m.is_file()) {
        return Err(ApiError::NotFound);
    }
    let content = std::fs::read_to_string(f)?;
    Ok(Json(json!({
        "name": name,
        "content": content,
        "shipped": SHIPPED.iter().any(|(s, _)| *s == name),
        "enabled": !disabled(&state).await.contains(&name),
    })))
}

#[derive(Deserialize)]
pub struct PutBody {
    content: String,
}

/// Crée ou modifie `SKILL.md` (frontmatter vérifié, 64 Kio au plus).
pub async fn put(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
    ApiJson(b): ApiJson<PutBody>,
) -> Result<Json<Value>, ApiError> {
    if !valid_name(&name) {
        return Err(ApiError::InvalidName);
    }
    if b.content.len() > MAX_SKILL {
        return Err(ApiError::TooLarge);
    }
    match parse_frontmatter(&b.content) {
        Some((n, _)) if n == name => {}
        _ => return Err(ApiError::InvalidSkill),
    }
    let d = dir(&state).join(&name);
    if std::fs::symlink_metadata(&d).is_ok_and(|m| !m.is_dir()) {
        return Err(ApiError::InvalidSkill);
    }
    let content = state.masker().mask(&b.content).into_owned();
    // Seul SKILL.md est remplacé : les autres fichiers sont relus et gardés.
    let mut files = if d.is_dir() {
        store::read_tree(&d).map_err(|e| match e.kind() {
            io::ErrorKind::InvalidData => ApiError::Invalid(format!(
                "La compétence contient un fichier binaire ({e}) : modifiez-la sur le disque."
            )),
            _ => e.into(),
        })?
    } else {
        store::Files::default()
    };
    files.0.insert("SKILL.md".into(), content);
    store::save(&state, &name, &files, "michael").await?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn versions(State(state): State<AppState>, UrlPath(name): UrlPath<String>) -> Result<Json<Value>, ApiError> {
    if !valid_name(&name) {
        return Err(ApiError::NotFound);
    }
    Ok(Json(json!({ "versions": store::versions(&state, &name) })))
}

pub async fn version_get(
    State(state): State<AppState>,
    UrlPath((name, id)): UrlPath<(String, i64)>,
) -> Result<Json<Value>, ApiError> {
    if !valid_name(&name) {
        return Err(ApiError::NotFound);
    }
    let files = store::version_tree(&state, &name, id)?.ok_or(ApiError::NotFound)?;
    Ok(Json(json!({ "files": files.0 })))
}

pub async fn version_restore(
    State(state): State<AppState>,
    UrlPath((name, id)): UrlPath<(String, i64)>,
) -> Result<Json<Value>, ApiError> {
    if !valid_name(&name) {
        return Err(ApiError::NotFound);
    }
    let version = store::restore(&state, &name, id).await?;
    Ok(Json(json!({ "ok": true, "version": version })))
}

#[derive(Deserialize)]
pub struct EnabledBody {
    enabled: bool,
}

pub async fn put_enabled(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
    ApiJson(b): ApiJson<EnabledBody>,
) -> Result<Json<Value>, ApiError> {
    if !valid_name(&name) || !dir(&state).join(&name).is_dir() {
        return Err(ApiError::NotFound);
    }
    let mut off = disabled(&state).await;
    off.retain(|n| n != &name);
    if !b.enabled {
        off.push(name);
    }
    off.sort();
    set_setting(&state, DISABLED_KEY, Some(&serde_json::to_string(&off)?)).await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct AlwaysBody {
    always: bool,
}

pub async fn put_always(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
    ApiJson(b): ApiJson<AlwaysBody>,
) -> Result<Json<Value>, ApiError> {
    if !valid_name(&name) || !dir(&state).join(&name).is_dir() {
        return Err(ApiError::NotFound);
    }
    if b.always {
        set_always(&state, &[name]).await?;
    } else {
        unset_always(&state, &name).await?;
    }
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter() {
        assert_eq!(
            parse_frontmatter("---\nname: demo\ndescription: \"Fait X\"\n---\n# Corps"),
            Some(("demo".into(), "Fait X".into()))
        );
        assert_eq!(parse_frontmatter("---\ndescription: x\n---\n"), None);
        assert_eq!(parse_frontmatter("---\nname: demo\ndescription:\n---\n"), None);
        assert_eq!(parse_frontmatter("# Pas de frontmatter\nname: demo\n"), None);
        assert_eq!(parse_frontmatter("---\nname: demo\ndescription: x\n"), None);
        for (name, content) in SHIPPED {
            assert_eq!(parse_frontmatter(content).unwrap().0, *name);
        }
    }

    #[test]
    fn names_must_be_slugs() {
        assert!(valid_name("memory-compaction"));
        assert!(!valid_name("Memory"));
        assert!(!valid_name("../x"));
        assert!(!valid_name(""));
    }
}
