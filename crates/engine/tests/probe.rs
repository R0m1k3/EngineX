//! Sondes du binaire : l'aide n'est lue qu'une fois par binaire, le relevé
//! GPU au plus une fois toutes les 2 s.

use std::{os::unix::fs::PermissionsExt, path::Path};

use enginex_engine::probe;

/// Script qui compte ses lancements dans `<dir>/count` puis écrit `out`.
fn counting(dir: &Path, name: &str, out: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    // Écrit sous un autre nom puis renommé : pas de « Text file busy ».
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(
        &tmp,
        format!(
            "#!/bin/sh\necho x >> {}/count-{name}\nprintf '%s\\n' '{out}'\n",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&tmp, &p).unwrap();
    p
}

fn count(dir: &Path, name: &str) -> usize {
    std::fs::read_to_string(dir.join(format!("count-{name}")))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

#[tokio::test]
async fn help_is_read_once_per_binary() {
    let dir = tempfile::tempdir().unwrap();
    let bin = counting(dir.path(), "llama-server", "--fit --fit-target");
    for _ in 0..10 {
        let h = probe::help(&bin).await.unwrap();
        assert!(probe::has_fit(&h));
    }
    assert_eq!(count(dir.path(), "llama-server"), 1);

    // Binaire remplacé (mise à jour du moteur) : l'aide est relue.
    let bin = counting(dir.path(), "llama-server", "--autre-chose-de-plus-long");
    let h = probe::help(&bin).await.unwrap();
    assert!(!probe::has_fit(&h));
    assert_eq!(count(dir.path(), "llama-server"), 2);
}

#[tokio::test]
async fn gpus_are_read_once_for_a_burst() {
    let dir = tempfile::tempdir().unwrap();
    let bin = counting(dir.path(), "nvidia-smi", "0, RTX 5060 Ti, 16311, 300, 40, 580.1");
    for _ in 0..10 {
        let g = probe::read_gpus_cached(&bin).await.unwrap();
        assert_eq!(g.len(), 1);
    }
    assert_eq!(count(dir.path(), "nvidia-smi"), 1);
}

#[tokio::test]
async fn busy_executable_is_probed_once_after_writer_closes() {
    let dir = tempfile::tempdir().unwrap();
    let bin = counting(dir.path(), "new-server", "--fit --fit-target");
    let writer = std::fs::OpenOptions::new().write(true).open(&bin).unwrap();
    let probe = probe::help(&bin);
    tokio::pin!(probe);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(35), &mut probe)
            .await
            .is_err()
    );
    assert_eq!(count(dir.path(), "new-server"), 0);
    drop(writer);
    assert!(probe::has_fit(&probe.await.unwrap()));
    assert_eq!(count(dir.path(), "new-server"), 1);
}
