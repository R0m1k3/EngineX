//! Lecture et contrôle d'un dossier de compétence préparé par le modèle dans
//! sa sandbox (`/workspace/.skills/<nom>/`), différences avec la version
//! enregistrée, empreinte de l'accord. Fonctions pures sur le système de fichiers.

use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
        unix::fs::PermissionsExt,
    },
    path::Path,
};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{MAX_SKILL, store::Files};
use crate::mask::Masker;

pub const MAX_FILES: usize = 50;
pub const MAX_TOTAL: usize = 256 * 1024;
/// Niveaux de sous-dossiers au plus sous le dossier de la compétence.
pub const MAX_DEPTH: usize = 8;
/// Entrées visitées au plus (dossiers et entrées ignorées compris).
pub const MAX_ENTRIES: usize = 500;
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

// Tout passe par des descripteurs ouverts avec O_NOFOLLOW et relatifs à leur
// parent : la sandbox tourne pendant la lecture et peut remplacer une entrée
// par un lien entre un contrôle et un usage. La décision vient toujours du
// descripteur (fstat), jamais d'un chemin revérifié.

fn cstr(name: &str) -> io::Result<CString> {
    CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

/// Ouvre le dossier `base` lui-même (donné par l'hôte, pas par le modèle).
fn open_root(base: &Path) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    let p = cstr(&base.to_string_lossy())?;
    // SAFETY: `p` est une chaîne C valide ; le descripteur rendu est neuf et possédé.
    let fd = unsafe { libc::open(p.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `openat` d'un dossier relatif à `parent`, sans suivre de lien.
fn open_dir_at(parent: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    open_at(
        parent,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
    )
}

/// `openat` d'une entrée (fichier ou dossier) sans suivre de lien et sans bloquer
/// (un fifo s'ouvre, puis `fstat` le refuse).
fn open_file_at(parent: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    open_at(
        parent,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )
}

fn open_at(parent: &OwnedFd, name: &str, flags: i32) -> io::Result<OwnedFd> {
    let c = cstr(name)?;
    // SAFETY: `parent` est un descripteur ouvert, `c` une chaîne C valide ; le
    // descripteur rendu est neuf et possédé.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), c.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Noms des entrées d'un dossier ouvert (triés), lus depuis son descripteur ;
/// `None` au-delà de `max` noms (la lecture s'arrête là).
fn list_dir(dir: &OwnedFd, max: usize) -> io::Result<Option<Vec<String>>> {
    let dup = dir.try_clone()?;
    // SAFETY: `fdopendir` prend possession de `dup` ; `closedir` le ferme. Les
    // noms lus sont copiés avant le prochain `readdir`.
    let d = unsafe { libc::fdopendir(dup.into_raw_fd()) };
    if d.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut out = vec![];
    loop {
        let e = unsafe { libc::readdir(d) };
        if e.is_null() {
            break;
        }
        let name = unsafe { CStr::from_ptr((*e).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            if out.len() >= max {
                unsafe { libc::closedir(d) };
                return Ok(None);
            }
            out.push(name.to_string_lossy().into_owned());
        }
    }
    unsafe { libc::closedir(d) };
    out.sort();
    Ok(Some(out))
}

/// Caractère de contrôle ou de contrôle bidirectionnel (un nom qui s'affiche
/// autrement qu'il ne s'écrit).
fn hidden_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}')
}

fn is_link_error(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
}

fn open_dir_checked(parent: &OwnedFd, name: &str, label: &str) -> Result<OwnedFd, String> {
    open_dir_at(parent, name).map_err(|e| {
        if is_link_error(&e) {
            format!("`{label}` est un lien ou n'est pas un dossier : remplace-le par un vrai dossier contenant tes fichiers.")
        } else {
            format!("`{label}` est illisible ou introuvable ({e}) : crée le dossier et mets-y SKILL.md.")
        }
    })
}

struct Walk {
    files: BTreeMap<String, String>,
    ignored: Vec<String>,
    scripts: Vec<String>,
    total: usize,
    /// Entrées visitées, ignorées comprises.
    entries: usize,
}

fn too_many() -> String {
    format!("Plus de {MAX_ENTRIES} entrées (dossiers et fichiers ignorés compris) : supprime ce qui ne sert pas.")
}

fn walk(dir: &OwnedFd, rel: &str, depth: usize, w: &mut Walk) -> Result<(), String> {
    let shown = if rel.is_empty() { "." } else { rel };
    let names = list_dir(dir, MAX_ENTRIES - w.entries)
        .map_err(|e| format!("Lecture de `{shown}` impossible : {e}."))?
        .ok_or_else(too_many)?;
    for name in names {
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        w.entries += 1;
        if w.entries > MAX_ENTRIES {
            return Err(too_many());
        }
        if name.chars().any(hidden_char) {
            return Err(format!(
                "{path:?} contient un caractère de contrôle ou d'inversion du sens du texte : renomme-le."
            ));
        }
        if name.starts_with('.') {
            w.ignored.push(path);
            continue;
        }
        let fd = match open_file_at(dir, &name) {
            Ok(fd) => fd,
            Err(e) if is_link_error(&e) => {
                return Err(format!(
                    "`{path}` est un lien : remplace-le par une vraie copie du fichier."
                ));
            }
            Err(e) => {
                return Err(format!(
                    "`{path}` n'est pas un fichier ordinaire ou est illisible ({e}) : supprime-le."
                ));
            }
        };
        let mut file = File::from(fd);
        let meta = file.metadata().map_err(|e| format!("`{path}` illisible : {e}."))?;
        if meta.is_dir() {
            if depth + 1 > MAX_DEPTH {
                return Err(format!(
                    "`{path}` dépasse {MAX_DEPTH} niveaux de dossiers : aplatis l'arborescence."
                ));
            }
            walk(&OwnedFd::from(file), &path, depth + 1, w)?;
            continue;
        }
        if !meta.is_file() {
            return Err(format!("`{path}` n'est pas un fichier ordinaire : supprime-le."));
        }
        if w.files.len() >= MAX_FILES {
            return Err(format!("Plus de {MAX_FILES} fichiers : regroupe ou supprime-en."));
        }
        let too_big = || {
            format!(
                "`{path}` dépasse {} Kio : raccourcis-le ou coupe-le en plusieurs fichiers.",
                MAX_SKILL / 1024
            )
        };
        if meta.len() as usize > MAX_SKILL {
            return Err(too_big());
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_SKILL as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("`{path}` illisible : {e}."))?;
        if bytes.len() > MAX_SKILL {
            return Err(too_big());
        }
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
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    mode & 0o111 != 0 || ext.is_some_and(|e| SCRIPT_EXT.contains(&e.as_str())) || text.starts_with("#!")
}

/// Lit `base/.skills/<name>/` (`base` = `/workspace` côté hôte) sans jamais
/// suivre un lien. Les messages d'erreur s'adressent au modèle.
pub fn read_staged(base: &Path, name: &str) -> Result<Staged, String> {
    if !super::valid_name(name) {
        return Err(format!(
            "Le nom `{name}` n'est pas valide : lettres minuscules, chiffres et tirets seulement."
        ));
    }
    let root = open_root(base).map_err(|e| format!("Dossier de travail illisible : {e}."))?;
    let skills = open_dir_checked(&root, ".skills", ".skills")?;
    let dir = open_dir_checked(&skills, name, &format!(".skills/{name}"))?;
    let mut w = Walk {
        files: BTreeMap::new(),
        ignored: vec![],
        scripts: vec![],
        total: 0,
        entries: 0,
    };
    walk(&dir, "", 0, &mut w)?;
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
    use std::{fs, os::unix::fs::symlink};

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
    fn refuses_a_subdirectory_replaced_by_a_link_and_fifos() {
        let d = base();
        put(d.path(), "sub/a.md", b"x");
        let dehors = tempfile::tempdir().unwrap();
        fs::write(dehors.path().join("secret.md"), "secret").unwrap();
        let sub = d.path().join(".skills/demo/sub");
        fs::remove_dir_all(&sub).unwrap();
        symlink(dehors.path(), &sub).unwrap();
        let e = read_staged(d.path(), "demo").unwrap_err();
        assert!(e.contains("lien") && e.contains("sub"), "{e}");

        let d = base();
        let fifo = cstr(&d.path().join(".skills/demo/tube").to_string_lossy()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        let t = std::time::Instant::now();
        let e = read_staged(d.path(), "demo").unwrap_err();
        assert!(e.contains("tube") && e.contains("ordinaire"), "{e}");
        assert!(t.elapsed().as_millis() < 1000);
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
    fn bounds_depth_and_entries() {
        let d = base();
        put(d.path(), &format!("{}f.md", "a/".repeat(MAX_DEPTH)), b"x");
        assert!(read_staged(d.path(), "demo").is_ok());
        let d = base();
        put(d.path(), &format!("{}f.md", "a/".repeat(MAX_DEPTH + 1)), b"x");
        let e = read_staged(d.path(), "demo").unwrap_err();
        assert!(e.contains("niveaux"), "{e}");

        // SKILL.md + 499 entrées ignorées ou vides = 500 : accepté ; une de plus : refusé.
        let d = base();
        for i in 0..MAX_ENTRIES - 1 {
            if i % 2 == 0 {
                put(d.path(), &format!(".f{i}"), b"x");
            } else {
                fs::create_dir(d.path().join(format!(".skills/demo/v{i}"))).unwrap();
            }
        }
        assert!(read_staged(d.path(), "demo").is_ok());
        put(d.path(), ".encore", b"x");
        let e = read_staged(d.path(), "demo").unwrap_err();
        assert!(e.contains("500"), "{e}");
    }

    #[test]
    fn refuses_control_characters_in_names() {
        for bad in [
            "a\nb.md",
            "x\u{202e}dm.sh",
            "\u{2066}c.md",
            "d\u{200f}.md",
            ".cache\u{7}",
        ] {
            let d = base();
            put(d.path(), bad, b"x");
            let e = read_staged(d.path(), "demo").unwrap_err();
            assert!(e.contains("caractère"), "{bad:?} : {e}");
        }
        let d = base();
        put(d.path(), &format!("dossier\u{202a}/a.md"), b"x");
        assert!(read_staged(d.path(), "demo").unwrap_err().contains("caractère"));
    }

    #[test]
    fn script_extension_ignores_case() {
        let d = base();
        put(d.path(), "RUN.SH", b"echo hi\n");
        put(d.path(), "Outil.Py", b"print(1)\n");
        let s = read_staged(d.path(), "demo").unwrap();
        assert_eq!(s.scripts, ["Outil.Py", "RUN.SH"]);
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
