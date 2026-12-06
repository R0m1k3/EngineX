//! Outil MCP `skill_save` : lecture et contrôle des compétences préparées par
//! le modèle dans `/workspace/.skills/<nom>/` ([`prepare`] : carte d'accord et
//! clé), puis enregistrement de ce qui a été lu et montré ([`commit`]).
//! L'accord de Michael lui-même est demandé par `mcp.rs`, entre les deux, avec
//! la clé de [`Prepared`] : ce qui s'enregistre est toujours le contenu lu par
//! l'appel qui a reçu l'accord, dont l'empreinte est la clé acceptée.

use std::{io, path::Path};

use serde_json::{Value, json};

use super::{
    ALWAYS_MAX, always, always_entries, dir, disabled, read_skill, set_always,
    stage::{self, Staged, Status},
    store::{self, Files},
    valid_name,
};
use crate::{bridge::SKILL_KEY, feed, state::AppState};

/// Compétences au plus par appel.
pub const MAX_NAMES: usize = 10;

/// Consigne ajoutée aux instructions des sessions (jamais au Tester).
pub const TOOL_TEXT: &str = "Compétences : quand Michael demande de créer, modifier ou installer une compétence \
(y compris depuis GitHub), prépare ses fichiers dans /workspace/.skills/<nom>/ (SKILL.md avec un frontmatter \
name: <nom> et description:, nom en minuscules et tirets), puis appelle mcp__enginex__skill_save {names, always}. \
« always » = compétences à appliquer dans toutes les sessions. Michael relit et accepte dans une carte. Ne \
l'appelle jamais sans sa demande.";

/// Refus d'un tour sans Michael devant l'écran (cron, agent, mémoire, hors tour).
pub const NOBODY: &str = "enregistrer une compétence demande Michael devant l'écran ; ce tour n'a personne pour \
accepter. Laisse les fichiers dans /workspace/.skills et signale-le dans ta réponse.";

/// Ce que fait le modèle sans l'accord.
pub const ELSE_DO: &str =
    "laisse les fichiers dans /workspace/.skills ; Michael pourra les ajouter depuis la page Compétences";

/// Pas encore de réponse : la carte reste après le tour, l'accord enregistre
/// sans nouvel appel.
pub const PENDING: &str = "[attente] Michael relit la carte ; elle reste affichée après ton tour. S'il accepte, \
EngineX enregistre lui-même cette version et le note dans le fil : tu n'as pas besoin de rappeler l'outil. Si tu \
modifies les fichiers, rappelle skill_save (nouvelle carte). Continue ou termine ton travail.";

const REASON: &str = "EX veut enregistrer des compétences (gardées pour toutes les sessions)";

/// Seuls les tours de Michael (et leurs corrections) peuvent montrer une carte.
pub fn allowed_origin(origin: Option<&str>) -> bool {
    matches!(origin, Some("user" | "verify"))
}

struct Item {
    /// Contenu lu, masqué : celui de la carte et celui qui s'enregistre.
    staged: Staged,
    status: Status,
}

/// Compétences lues et contrôlées par un appel, avec la carte à montrer.
pub struct Prepared {
    /// `skill:` + empreinte du contenu brut lu et de `always`, puis celle du
    /// contenu masqué.
    pub key: String,
    /// Paramètres de la carte d'accord.
    pub params: Value,
    items: Vec<Item>,
    always: Vec<String>,
    /// Tout est déjà enregistré à l'identique et déjà toujours actif.
    nothing: bool,
}

impl Prepared {
    /// Texte au modèle quand il n'y a rien à enregistrer (pas de carte).
    pub fn nothing_to_do(&self) -> Option<String> {
        if !self.nothing {
            return None;
        }
        let names: Vec<&str> = self.items.iter().map(|i| i.staged.name.as_str()).collect();
        let mut t = format!(
            "rien à enregistrer : {} déjà enregistrée(s) à l'identique",
            names.join(", ")
        );
        if !self.always.is_empty() {
            t.push_str(&format!(", {} déjà toujours active(s)", self.always.join(", ")));
        }
        t.push('.');
        Some(t)
    }
}

/// `names` : 1 à `MAX_NAMES` noms valides sans doublon ; `always` ⊂ `names`.
pub fn check_names(names: &[String], always: &[String]) -> Result<(), String> {
    if names.is_empty() || names.len() > MAX_NAMES {
        return Err(format!("names : de 1 à {MAX_NAMES} compétences par appel."));
    }
    for (i, n) in names.iter().enumerate() {
        if !valid_name(n) {
            return Err(format!(
                "Le nom `{n}` n'est pas valide : lettres minuscules, chiffres et tirets seulement."
            ));
        }
        if names[..i].contains(n) {
            return Err(format!("names : `{n}` est en double."));
        }
    }
    for (i, a) in always.iter().enumerate() {
        if !names.contains(a) {
            return Err(format!(
                "always : `{a}` n'est pas dans names ; une compétence toujours active doit être enregistrée dans le même appel."
            ));
        }
        if always[..i].contains(a) {
            return Err(format!("always : `{a}` est en double."));
        }
    }
    Ok(())
}

/// Version enregistrée (`None` si absente).
fn saved(root: &Path, name: &str) -> Result<Option<Files>, String> {
    let d = root.join(name);
    match std::fs::symlink_metadata(&d) {
        Ok(m) if m.is_dir() => store::read_tree(&d).map(Some).map_err(|e| {
            tracing::error!("compétence {name} : {e}");
            format!("La compétence enregistrée `{name}` est illisible ; Michael doit la corriger depuis la page Compétences.")
        }),
        Ok(_) => Err(format!("La compétence enregistrée `{name}` n'est pas un dossier.")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => {
            tracing::error!("compétence {name} : {e}");
            Err("erreur interne d'EngineX".into())
        }
    }
}

fn status_label(s: Status) -> &'static str {
    match s {
        Status::New => "nouvelle",
        Status::Modified => "modifiée",
        Status::Unchanged => "inchangée",
    }
}

/// Une ligne de la carte par compétence.
fn summary(it: &Item, always: bool) -> String {
    let s = &it.staged;
    let bytes: usize = s.files.0.values().map(String::len).sum();
    let mut l = format!(
        "{} : {}, {} fichier(s), {bytes} octets",
        s.name,
        status_label(it.status),
        s.files.0.len()
    );
    if !s.scripts.is_empty() {
        l.push_str(&format!(", scripts : {}", s.scripts.join(", ")));
    }
    if always {
        l.push_str(", toujours active");
    }
    l
}

/// Liste « toujours actives » telle qu'elle sera après l'accord : la liste
/// actuelle puis les nouvelles, poids des `SKILL.md` proposés pour celles de
/// l'appel, inclusion dans le plafond comme `always_entries`.
async fn projected_always(
    state: &AppState,
    active: &[String],
    asked: &[String],
    items: &[Item],
) -> (Vec<Value>, usize) {
    let off = disabled(state).await;
    let root = dir(state);
    let mut list = active.to_vec();
    for a in asked {
        if !list.contains(a) {
            list.push(a.clone());
        }
    }
    let (mut total, mut out) = (0, Vec::new());
    for name in list {
        if off.contains(&name) {
            continue;
        }
        let bytes = match items.iter().find(|i| i.staged.name == name) {
            Some(i) => i.staged.files.0.get("SKILL.md").map_or(0, String::len),
            None => match read_skill(&root, &name) {
                Some((content, _)) => content.len(),
                None => continue,
            },
        };
        let included = total + bytes <= ALWAYS_MAX;
        if included {
            total += bytes;
        }
        out.push(json!({"name": name, "bytes": bytes, "included": included}));
    }
    (out, total)
}

/// Lit et contrôle `work/.skills/<nom>/` pour chaque nom (`work` = dossier
/// `/workspace` de la session, côté hôte) ; prépare la carte et la clé.
pub async fn prepare(state: &AppState, work: &Path, names: &[String], asked: &[String]) -> Result<Prepared, String> {
    check_names(names, asked)?;
    // Lecture bloquante (appels système, jusqu'à MAX_ENTRIES entrées) : hors
    // des threads de tokio.
    let (work, list) = (work.to_path_buf(), names.to_vec());
    let raw = tokio::task::spawn_blocking(move || {
        list.iter()
            .map(|n| stage::read_staged(&work, n))
            .collect::<Result<Vec<_>, _>>()
    })
    .await
    .map_err(|e| {
        tracing::error!("skill_save : lecture interrompue : {e}");
        "erreur interne d'EngineX".to_string()
    })??;
    let raw_print = stage::fingerprint(&raw, asked);
    let masker = state.masker();
    let root = dir(state);
    let (mut items, mut reviews, mut lines) = (Vec::new(), Vec::new(), Vec::new());
    for s in raw {
        let files = Files(
            s.files
                .0
                .iter()
                .map(|(p, c)| (p.clone(), masker.mask(c).into_owned()))
                .collect(),
        );
        let masked = Staged { files, ..s };
        // L'enregistré est masqué : la comparaison se fait sur le masqué.
        let old = saved(&root, &masked.name)?;
        let status = stage::status(&masked, old.as_ref());
        reviews.push(stage::review(&masked, old.as_ref(), &masker));
        let it = Item { staged: masked, status };
        lines.push(summary(&it, asked.contains(&it.staged.name)));
        items.push(it);
    }
    // Empreinte du brut (ce qui a été lu) et du masqué (ce qui est montré et
    // enregistré) : un masque changé entre la carte et l'accord fait une
    // nouvelle carte.
    let shown: Vec<Staged> = items.iter().map(|i| i.staged.clone()).collect();
    let key = format!("{SKILL_KEY}{raw_print}-{}", stage::fingerprint(&shown, asked));
    let active = always(state).await;
    let nothing = items.iter().all(|i| i.status == Status::Unchanged) && asked.iter().all(|a| active.contains(a));
    let (entries, total) = projected_always(state, &active, asked, &items).await;
    let params = json!({
        "kind": "skills",
        "reason": REASON,
        "command": lines.join("\n"),
        "skills": reviews,
        "always": entries,
        "always_total": total,
        "always_max": ALWAYS_MAX,
    });
    Ok(Prepared {
        key,
        params,
        items,
        always: asked.to_vec(),
        nothing,
    })
}

/// Enregistre ce que `prepare` a lu (après l'accord de Michael sur sa clé) ;
/// rend le texte au modèle.
pub async fn commit(state: &AppState, session_id: &str, p: Prepared) -> Result<String, String> {
    let author = format!("session:{session_id}");
    let mut done: Vec<String> = Vec::new();
    for it in &p.items {
        if it.status == Status::Unchanged {
            continue;
        }
        let name = &it.staged.name;
        if let Err(e) = store::save(state, name, &it.staged.files, &author).await {
            tracing::error!("compétence {name} : {e}");
            let before = if done.is_empty() {
                String::new()
            } else {
                format!(" (déjà enregistré : {})", done.join(", "))
            };
            return Err(format!("enregistrement de `{name}` impossible : {e}{before}."));
        }
        let label = status_label(it.status);
        feed::emit(
            state,
            feed::Note::new("skills", "info", format!("Compétence « {name} » enregistrée"))
                .body(format!("{label}, proposée par EX (session {session_id})"))
                .link("#settings/skills"),
        );
        done.push(format!("{name} ({label})"));
    }
    if !p.always.is_empty() {
        set_always(state, &p.always).await.map_err(|e| {
            tracing::error!("compétences toujours actives : {e}");
            "fichiers enregistrés, mais la liste « toujours actives » n'a pas pu être modifiée".to_string()
        })?;
    }
    let mut msg = if done.is_empty() {
        "Fichiers inchangés.".to_string()
    } else {
        format!("Enregistré : {}.", done.join(", "))
    };
    if !p.always.is_empty() {
        msg.push_str(&format!(" Toujours actives : {}.", p.always.join(", ")));
        let out: Vec<String> = always_entries(state)
            .await
            .into_iter()
            .filter(|e| !e.included && p.always.contains(&e.name))
            .map(|e| e.name)
            .collect();
        if !out.is_empty() {
            msg.push_str(&format!(
                " Au-delà du plafond de 8 Kio, pas jointes aux consignes (disponibles normalement) : {}.",
                out.join(", ")
            ));
        }
    }
    let path = match p.items.as_slice() {
        [one] => format!("/workspace/.skills/{}/SKILL.md", one.staged.name),
        _ => "/workspace/.skills/<nom>/SKILL.md".into(),
    };
    msg.push_str(&format!(
        " Valable dès la prochaine session ; pour celle-ci, lis {path}."
    ));
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn origins() {
        assert!(allowed_origin(Some("user")));
        assert!(allowed_origin(Some("verify")));
        for o in [None, Some("cron"), Some("agent"), Some("memory"), Some("bench")] {
            assert!(!allowed_origin(o), "{o:?}");
        }
    }

    #[test]
    fn names_are_checked() {
        assert!(check_names(&v(&["a", "b-2"]), &v(&["b-2"])).is_ok());
        assert!(check_names(&v(&[]), &v(&[])).is_err());
        assert!(check_names(&v(&["a"; 11]), &v(&[])).is_err());
        assert!(check_names(&v(&["a", "a"]), &v(&[])).is_err());
        assert!(check_names(&v(&["A"]), &v(&[])).is_err());
        assert!(check_names(&v(&["../x"]), &v(&[])).is_err());
        assert!(check_names(&v(&["a"]), &v(&["b"])).is_err());
        assert!(check_names(&v(&["a"]), &v(&["a", "a"])).is_err());
    }
}
