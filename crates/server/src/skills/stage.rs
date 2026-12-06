//! Lecture et contrôle d'un dossier de compétence préparé par le modèle dans
//! sa sandbox (`/workspace/.skills/<nom>/`), différences avec la version
//! enregistrée, empreinte de l'accord. Fonctions pures sur le système de fichiers.

use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::Path};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{MAX_SKILL, store::Files};
use crate::mask::Masker;

pub const MAX_FILES: usize = 50;
pub const MAX_TOTAL: usize = 256 * 1024;
const SCRIPT_EXT: [&str; 8] = ["sh", "bash", "py", "js", "ts", "rb", "pl", "ps1"];

#[derive(Debug, Clone, Default)]
pub struct Staged {
    pub name: String,
    pub files: Files,
    pub ignored: Vec<String>,
    pub scripts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    New,
    Modified,
    Unchanged,
}

fn real_dir(p: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => Err(format!(
            "`{label}` est un lien : remplace-le par un vrai dossier contenant tes fichiers."
        )),
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(format!("`{label}` n'est pas un dossier.")),
        Err(_) => Err(format!(
            "`{label}` est introuvable : crée le dossier et mets-y SKILL.md."
        )),
    }
}

struct Walk {
    files: BTreeMap<String, String>,
    ignored: Vec<String>,
    scripts: Vec<String>,
    total: usize,
}

fn walk(dir: &Path, rel: &str, w: &mut Walk) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .and_then(|r| r.collect::<Result<Vec<_>, _>>())
        .map_err(|e| {
            format!(
                "Lecture de `{}` impossible : {e}.",
                if rel.is_empty() { "." } else { rel }
            )
        })?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if name.starts_with('.') {
            w.ignored.push(path);
            continue;
        }
        let meta = fs::symlink_metadata(e.path()).map_err(|e| format!("`{path}` illisible : {e}."))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(format!(
                "`{path}` est un lien : remplace-le par une vraie copie du fichier."
            ));
        }
        if ft.is_dir() {
            walk(&e.path(), &path, w)?;
            continue;
        }
        if !ft.is_file() {
            return Err(format!("`{path}` n'est pas un fichier ordinaire : supprime-le."));
        }
        if w.files.len() >= MAX_FILES {
            return Err(format!("Plus de {MAX_FILES} fichiers : regroupe ou supprime-en."));
        }
        if meta.len() as usize > MAX_SKILL {
            return Err(format!(
                "`{path}` dépasse {} Kio : raccourcis-le ou coupe-le en plusieurs fichiers.",
                MAX_SKILL / 1024
            ));
        }
        let bytes = fs::read(e.path()).map_err(|e| format!("`{path}` illisible : {e}."))?;
        let text = match String::from_utf8(bytes) {
            Ok(t) if !t.contains('\0') => t,
            _ => {
                return Err(format!(
                    "`{path}` est un fichier binaire : seuls les fichiers texte UTF-8 sont acceptés, supprime-le."
                ));
            }
        };
        w.total += text.len();
        if w.total > MAX_TOTAL {
            return Err(format!(
                "La compétence dépasse {} Kio au total : raccourcis ou supprime des fichiers.",
                MAX_TOTAL / 1024
            ));
        }
        if is_script(&path, &text, meta.permissions().mode()) {
            w.scripts.push(path.clone());
        }
        w.files.insert(path, text);
    }
    Ok(())
}

fn is_script(path: &str, text: &str, mode: u32) -> bool {
    let ext = path.rsplit_once('.').map(|(_, e)| e);
    mode & 0o111 != 0 || ext.is_some_and(|e| SCRIPT_EXT.contains(&e)) || text.starts_with("#!")
}

/// Lit `base/.skills/<name>/` (`base` = `/workspace` côté hôte) sans jamais
/// suivre un lien. Les messages d'erreur s'adressent au modèle.
pub fn read_staged(base: &Path, name: &str) -> Result<Staged, String> {
    if !super::valid_name(name) {
        return Err(format!(
            "Le nom `{name}` n'est pas valide : lettres minuscules, chiffres et tirets seulement."
        ));
    }
    let skills = base.join(".skills");
    real_dir(&skills, ".skills")?;
    let dir = skills.join(name);
    real_dir(&dir, &format!(".skills/{name}"))?;
    let mut w = Walk {
        files: BTreeMap::new(),
        ignored: vec![],
        scripts: vec![],
        total: 0,
    };
    walk(&dir, "", &mut w)?;
    let Some(md) = w.files.get("SKILL.md") else {
        return Err(
            "SKILL.md est absent : crée-le à la racine du dossier, avec un frontmatter `name` et `description`.".into(),
        );
    };
    match super::parse_frontmatter(md) {
        Some((n, _)) if n == name => {}
        Some((n, _)) => {
            return Err(format!(
                "Le `name` de SKILL.md (`{n}`) doit être `{name}`, comme le dossier."
            ));
        }
        None => {
            return Err("Le frontmatter de SKILL.md est absent ou incomplet : mets `---`, `name: …`, `description: …`, `---` en tête.".into());
        }
    }
    Ok(Staged {
        name: name.into(),
        files: Files(w.files),
        ignored: w.ignored,
        scripts: w.scripts,
    })
}

pub fn status(staged: &Staged, saved: Option<&Files>) -> Status {
    match saved {
        None => Status::New,
        Some(s) if *s == staged.files => Status::Unchanged,
        Some(_) => Status::Modified,
    }
}

/// Carte d'accord : contenu et différences masqués par `masker`.
pub fn review(staged: &Staged, saved: Option<&Files>, masker: &Masker) -> Value {
    let empty = Files::default();
    let old = saved.unwrap_or(&empty);
    let mut paths: Vec<&String> = staged.files.0.keys().chain(old.0.keys()).collect();
    paths.sort();
    paths.dedup();
    let files: Vec<Value> = paths
        .into_iter()
        .map(|p| {
            let script = staged.scripts.contains(p);
            match (old.0.get(p), staged.files.0.get(p)) {
                (Some(o), None) => json!({"path": p, "change": "removed", "bytes": o.len(), "script": false}),
                (None, Some(n)) => {
                    json!({"path": p, "change": "new", "bytes": n.len(), "script": script, "text": masker.mask(n)})
                }
                (Some(o), Some(n)) if o == n => {
                    json!({"path": p, "change": "unchanged", "bytes": n.len(), "script": script})
                }
                (Some(o), Some(n)) => {
                    let diff = similar::TextDiff::from_lines(masker.mask(o).as_ref(), masker.mask(n).as_ref())
                        .unified_diff()
                        .context_radius(3)
                        .to_string();
                    json!({"path": p, "change": "modified", "bytes": n.len(), "script": script, "diff": diff})
                }
                (None, None) => unreachable!(),
            }
        })
        .collect();
    json!({
        "name": staged.name,
        "status": status(staged, saved),
        "files": files,
        "ignored": staged.ignored,
        "scripts": staged.scripts,
        "skill_md_bytes": staged.files.0.get("SKILL.md").map_or(0, String::len),
    })
}

/// sha256 hex de `nom\0chemin\0contenu\0…` (compétences triées par nom) puis
/// des noms « toujours actives » triés.
pub fn fingerprint(staged: &[Staged], always: &[String]) -> String {
    let mut h = Sha256::new();
    let mut sorted: Vec<&Staged> = staged.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    for s in sorted {
        for (path, content) in &s.files.0 {
            for part in [&s.name, path, content] {
                h.update(part.as_bytes());
                h.update([0]);
            }
        }
    }
    let mut always: Vec<&String> = always.iter().collect();
    always.sort();
    for a in always {
        h.update(a.as_bytes());
        h.update([0]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const SKILL: &str = "---\nname: demo\ndescription: Une compétence\n---\nCorps\n";

    fn put(root: &Path, rel: &str, content: &[u8]) {
        let p = root.join(".skills/demo").join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    fn base() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "SKILL.md", SKILL.as_bytes());
        d
    }

    fn files(items: &[(&str, &str)]) -> Files {
        Files(items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    #[test]
    fn reads_a_valid_skill_and_flags_scripts() {
        let d = base();
        put(d.path(), "scripts/run.sh", b"#!/bin/sh\necho hi\n");
        put(d.path(), "notes.md", b"texte");
        put(d.path(), ".git/HEAD", b"ref");
        let s = read_staged(d.path(), "demo").unwrap();
        assert_eq!(s.scripts, ["scripts/run.sh"]);
        assert_eq!(s.ignored, [".git"]);
        assert_eq!(s.files.0.len(), 3);
    }

    #[test]
    fn refuses_links_everywhere() {
        let d = base();
        put(d.path(), "a.md", b"x");
        symlink("/etc/passwd", d.path().join(".skills/demo/lien.md")).unwrap();
        let e = read_staged(d.path(), "demo").unwrap_err();
        assert!(e.contains("lien") && e.contains("lien.md"), "{e}");

        let d = tempfile::tempdir().unwrap();
        let ailleurs = tempfile::tempdir().unwrap();
        fs::create_dir_all(ailleurs.path().join("demo")).unwrap();
        fs::write(ailleurs.path().join("demo/SKILL.md"), SKILL).unwrap();
        symlink(ailleurs.path(), d.path().join(".skills")).unwrap();
        assert!(read_staged(d.path(), "demo").unwrap_err().contains("lien"));

        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join(".skills")).unwrap();
        symlink(ailleurs.path().join("demo"), d.path().join(".skills/demo")).unwrap();
        assert!(read_staged(d.path(), "demo").unwrap_err().contains("lien"));
    }

    #[test]
    fn refuses_bad_frontmatter_and_name() {
        let d = base();
        put(d.path(), "SKILL.md", b"---\nname: autre\ndescription: d\n---\n");
        assert!(read_staged(d.path(), "demo").is_err());
        put(d.path(), "SKILL.md", b"pas de frontmatter");
        assert!(read_staged(d.path(), "demo").is_err());
        assert!(read_staged(d.path(), "Pas_Bon").is_err());
        let vide = tempfile::tempdir().unwrap();
        fs::create_dir_all(vide.path().join(".skills/demo")).unwrap();
        assert!(read_staged(vide.path(), "demo").unwrap_err().contains("SKILL.md"));
    }

    #[test]
    fn refuses_binary_and_sizes() {
        let d = base();
        put(d.path(), "b.bin", b"a\0b");
        assert!(read_staged(d.path(), "demo").unwrap_err().contains("binaire"));

        let d = base();
        put(d.path(), "gros.md", &vec![b'a'; 65 * 1024]);
        assert!(read_staged(d.path(), "demo").unwrap_err().contains("gros.md"));

        let d = base();
        for i in 0..50 {
            put(d.path(), &format!("f{i}.md"), b"x");
        }
        assert!(read_staged(d.path(), "demo").unwrap_err().contains("50"));

        let d = base();
        for i in 0..5 {
            put(d.path(), &format!("f{i}.md"), &vec![b'a'; 60 * 1024]);
        }
        assert!(read_staged(d.path(), "demo").unwrap_err().contains("256"));
    }

    #[test]
    fn review_lists_new_modified_removed() {
        let staged = Staged {
            name: "demo".into(),
            files: files(&[("SKILL.md", "un\ndeux\nnouveau\n"), ("b.md", "neuf")]),
            scripts: vec!["b.md".into()],
            ..Default::default()
        };
        let saved = files(&[("SKILL.md", "un\ndeux\ntrois\n"), ("a.md", "vieux")]);
        let r = review(&staged, Some(&saved), &Masker::default());
        assert_eq!(r["status"], "modified");
        assert_eq!(r["scripts"][0], "b.md");
        let f = r["files"].as_array().unwrap();
        let get = |p: &str| f.iter().find(|x| x["path"] == p).unwrap();
        assert_eq!(get("SKILL.md")["change"], "modified");
        assert!(get("SKILL.md")["diff"].as_str().unwrap().starts_with("@@"));
        assert!(get("SKILL.md").get("text").is_none());
        assert_eq!(get("a.md")["change"], "removed");
        assert!(get("a.md").get("text").is_none() && get("a.md").get("diff").is_none());
        assert_eq!(get("b.md")["change"], "new");
        assert_eq!(get("b.md")["text"], "neuf");
        assert_eq!(get("b.md")["script"], true);
        assert_eq!(status(&staged, None), Status::New);
        assert_eq!(status(&staged, Some(&staged.files)), Status::Unchanged);
    }

    #[test]
    fn fingerprint_changes_with_content_and_always() {
        let a = Staged {
            name: "a".into(),
            files: files(&[("SKILL.md", "x")]),
            ..Default::default()
        };
        let b = Staged {
            name: "b".into(),
            files: files(&[("SKILL.md", "y")]),
            ..Default::default()
        };
        let mut a2 = a.clone();
        a2.files = files(&[("SKILL.md", "z")]);
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let f1 = fingerprint(&[a.clone(), b.clone()], &n(&["p", "q"]));
        assert_eq!(f1, fingerprint(&[b.clone(), a.clone()], &n(&["q", "p"])));
        assert_ne!(f1, fingerprint(&[a2, b.clone()], &n(&["p", "q"])));
        assert_ne!(f1, fingerprint(&[a, b], &n(&["p"])));
    }
}
