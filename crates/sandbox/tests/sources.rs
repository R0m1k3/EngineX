//! Ce que Docker monte est bien le dossier qu'EngineX a ouvert.

use std::{os::unix::fs::symlink, path::Path, process::Command};

use enginex_sandbox::sources::{Sources, checked, with_witness};

/// Une session qui voit tout le topic remplace le dossier d'une autre par un lien.
#[test]
fn a_folder_behind_a_link_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let topic = d.path().join("workspace/projects/p/topics/t");
    let own = topic.join("sessions/a");
    std::fs::create_dir_all(&own).unwrap();
    assert_eq!(Sources::open(d.path(), [own.as_path()]).unwrap().ids.len(), 1);

    std::fs::remove_dir(&own).unwrap();
    symlink("/", &own).unwrap();
    let refused = |p: &Path| Sources::open(d.path(), [p]).err().expect("lien accepté").to_string();
    assert!(refused(&own).contains("lien"), "{}", refused(&own));

    std::fs::rename(topic.join("sessions"), topic.join("x")).unwrap();
    std::fs::remove_file(topic.join("x/a")).unwrap();
    std::fs::create_dir(topic.join("x/a")).unwrap();
    symlink(topic.join("x"), topic.join("sessions")).unwrap();
    assert!(refused(&own).contains("lien"), "{}", refused(&own));

    refused(&d.path().join("absent"));
    refused(Path::new("/etc"));
}

/// Un dossier remplacé pendant le démarrage : le conteneur le voit avant de lancer quoi
/// que ce soit.
#[test]
fn the_container_compares_what_it_sees() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a"), d.path().join("b"));
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let open = Sources::open(d.path(), [a.as_path(), b.as_path()]).unwrap();
    // `mounts` : le dossier que le conteneur voit à la place de chacun.
    let run = |mounts: [&Path; 2]| {
        let args = open
            .ids
            .iter()
            .zip(mounts)
            .map(|(id, m)| format!("{id}={}", m.display()));
        let out = Command::new("sh")
            .args(["-c", &checked("echo \"lancé $#\""), "enginex"])
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (
            out.status.code().unwrap(),
            text,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    assert_eq!(
        run([&a, &b]).1,
        "lancé 0",
        "les bons dossiers, sans argument laissé au script"
    );
    let (code, text, err) = run([Path::new("/"), &b]);
    assert_eq!((code, text.as_str()), (97, ""), "{err}");
    assert!(err.contains("/ n'est pas le dossier"), "{err}");
    // Rien de comparable (autre chemin vers les mêmes données) : on ne bloque pas.
    assert_eq!(run([Path::new("/"), Path::new("/")]).1, "lancé 0");
}

/// Un dossier monté seul (page Git) : sans rien d'autre à comparer, un lien passerait pour un
/// autre chemin vers les mêmes données.
#[test]
fn a_lone_folder_comes_with_a_witness() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("workspace/projects/p/topics/t");
    std::fs::create_dir_all(&repo).unwrap();
    let binds = with_witness(d.path(), &[(repo.clone(), "REPO", true)]).unwrap();
    let [(first, ..), (witness, _, writable)] = &binds[..] else {
        panic!("{binds:?}")
    };
    assert_eq!((first, *writable), (&repo, false));
    // Vide, et hors du topic, que la sandbox écrit.
    assert_eq!(std::fs::read_dir(witness).unwrap().count(), 0);
    assert!(!witness.starts_with(d.path().join("workspace")));
    Sources::open(d.path(), binds.iter().map(|(p, ..)| p.as_path())).unwrap();
    // Deux dossiers se comparent déjà entre eux.
    assert_eq!(with_witness(d.path(), &binds).unwrap(), binds);
}
