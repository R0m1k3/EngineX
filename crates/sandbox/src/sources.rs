//! Les dossiers montés dans un conteneur : Docker doit monter ceux qu'EngineX
//! a ouverts.
//!
//! Une session qui travaille sur tout un topic peut remplacer le dossier d'une
//! autre (`<topic>/sessions/<nom>`) par un lien. Docker suivrait ce lien sur
//! l'hôte, et l'autre session recevrait n'importe quel dossier de la machine.
//! Chaque dossier est donc ouvert ici sans suivre de lien ; puis, comme il
//! peut être remplacé juste avant que Docker ne le monte, le conteneur compare
//! ce qu'il voit avant de lancer sa commande ([`checked`]).

use std::{
    fs::File,
    io,
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::Path,
};

use crate::{
    Bind,
    beneath::{open_beneath, open_root},
};

/// Code de sortie d'un conteneur dont un montage n'est pas le bon.
pub const WRONG_MOUNT: i32 = 97;

/// Dossiers ouverts, à garder jusqu'au démarrage du conteneur : sur un disque
/// FUSE (partages d'Unraid), un numéro d'inode ne tient que tant qu'il sert.
pub struct Sources {
    _open: Vec<File>,
    /// `périphérique:inode` de chaque dossier, dans l'ordre donné.
    pub ids: Vec<String>,
}

impl Sources {
    pub fn open<'a>(data_dir: &Path, paths: impl IntoIterator<Item = &'a Path>) -> anyhow::Result<Self> {
        let root = open_root(&std::fs::canonicalize(data_dir)?)?;
        let mut s = Self {
            _open: Vec::new(),
            ids: Vec::new(),
        };
        for p in paths {
            let dir = File::from(open(&root, data_dir, p)?);
            let m = dir.metadata()?;
            s.ids.push(format!("{}:{}", m.dev(), m.ino()));
            s._open.push(dir);
        }
        Ok(s)
    }
}

fn open(root: &OwnedFd, data_dir: &Path, p: &Path) -> anyhow::Result<OwnedFd> {
    let rel = p
        .strip_prefix(data_dir)
        .ok()
        .and_then(Path::to_str)
        .ok_or_else(|| anyhow::anyhow!("{} n'est pas sous {}", p.display(), data_dir.display()))?;
    open_beneath(root, rel, libc::O_PATH | libc::O_DIRECTORY).map_err(|e| match e.raw_os_error() {
        Some(libc::ELOOP) => anyhow::anyhow!("dossier {rel} refusé : un lien symbolique est sur son chemin"),
        _ => anyhow::anyhow!("dossier {rel} : {e}"),
    })
}

/// Les dossiers d'un conteneur d'aide, avec de quoi les comparer : un dossier
/// seul reçoit pour témoin un dossier vide, qu'aucune sandbox ne voit. (Ce
/// chemin est de ceux que le relais Docker laisse monter.)
pub fn with_witness(data_dir: &Path, binds: &[Bind]) -> io::Result<Vec<Bind>> {
    let mut all = binds.to_vec();
    if all.len() == 1 {
        let witness = data_dir.join("sessions/.temoin/run");
        std::fs::create_dir_all(&witness)?;
        all.push((witness, "WITNESS", false));
    }
    Ok(all)
}

/// `script` précédé du contrôle des montages, donnés en arguments
/// `périphérique:inode=point de montage`. Aucun ne correspond : le conteneur
/// voit les données par un autre chemin (`ENGINEX_HOST_DATA`), rien n'est
/// comparable et le script part.
pub fn checked(script: &str) -> String {
    format!(
        "(same= wrong=; for m; do \
         if [ \"$(stat -c %d:%i \"${{m#*=}}\")\" = \"${{m%%=*}}\" ]; then same=1; else wrong=\"${{m#*=}}\"; fi; done; \
         [ -z \"$same\" ] || [ -z \"$wrong\" ] || {{ echo \"$wrong n'est pas le dossier ouvert par EngineX : refusé\" >&2; \
         exit 1; }}) || exit {WRONG_MOUNT}; set --; {script}"
    )
}
